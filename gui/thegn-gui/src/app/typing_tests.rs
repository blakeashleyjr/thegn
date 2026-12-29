//! Typing, the diff's focus model, git safety and request generations,
//! through the app's front door (`App::update`).
//!
//! The browser reports the Space bar as a named key and winit's web backend
//! may attach no text to it. Every text target below is driven with **all four
//! shapes** that can arrive (named or one-character key, with or without
//! text), built by the same translation the shell uses
//! ([`crate::keys::translate`] then [`crate::keys::resolve`]), and must hold
//! `a b` afterwards. A routing test of `edit_for_key` alone proved nothing: the
//! bug lived in what each target did with the key it was handed.

use thegn_proto::control_dto::{
    GitDiffFile, GitDiffReply, GitSyncOp, PlacementCandidate, PlacementDecisionTrace,
    PlacementInspectReply, PlacementPlan, SearchQueryReply, SearchReplaceReply, SearchResultRow,
};
use thegn_term::input::{Key, Mods};
use thegn_ui_core::center::Grow;
use winit::keyboard::{Key as WKey, KeyLocation, NamedKey};

use super::dialog::Purpose;
use super::*;
use crate::app::input::ImeTarget;
use crate::demo;
use crate::keys::{self, Host, KeyFact, KeyPolicy, ModState};
use crate::net::{DaemonFeatures, MutationError};
use crate::surfaces::Overlay;
use crate::surfaces::diff::DiffFocus;

fn app() -> App {
    let mut a = App::new(Theme::default(), true);
    a.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
    a.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        observer_readonly: true,
        sidebar_v1: true,
        git_index_v1: true,
        git_discard_v1: true,
        search_v1: true,
        ..Default::default()
    })));
    a.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
    a.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
    a.take_damage();
    a
}

#[test]
fn bindings_picker_filters_applies_with_keyboard_and_closes() {
    let mut a = app();
    let fx = act(&mut a, UiAction::SwitchBundle);
    let (worktree, req) = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::BindingsList { worktree, req } => Some((worktree.clone(), *req)),
            _ => None,
        })
        .expect("picker requests bindings");
    assert!(matches!(a.surfaces.overlay, Some(Overlay::Bindings(_))));
    a.update(UiEvent::Net(NetEvent::BindingsList {
        req,
        result: Ok(demo::bindings::snapshot(worktree.clone())),
    }));
    for c in "web".chars() {
        a.update(UiEvent::Key(letter(c)));
    }
    let Some(Overlay::Bindings(state)) = a.surfaces.overlay.as_ref() else {
        panic!("picker remains open")
    };
    assert_eq!(state.filter.text(), "web");
    assert_eq!(
        state.selected_choice().as_ref().map(|c| c.name.as_str()),
        Some("web-preview")
    );
    let fx = a.update(UiEvent::Key(chord(Key::Enter, Mods::NONE)));
    let (body, set_req) = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::BindingsSet { body, req } => Some((body.clone(), *req)),
            _ => None,
        })
        .expect("Enter applies the selected choice");
    assert_eq!(body.name.as_deref(), Some("web-preview"));
    let mut updated = demo::bindings::snapshot(worktree);
    updated.bundles.active = Some("web-preview".into());
    a.update(UiEvent::Net(NetEvent::BindingsSet {
        req: set_req,
        result: Ok(updated),
    }));
    assert!(
        a.surfaces
            .toasts
            .items()
            .iter()
            .any(|t| t.text.contains("updated"))
    );
    assert!(
        a.surfaces.overlay.is_none(),
        "the daemon's confirmation closes the picker"
    );
}

#[test]
fn a_click_on_a_picker_row_only_selects_and_enter_applies() {
    let mut a = app();
    let fx = act(&mut a, UiAction::SwitchBundle);
    let (worktree, req) = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::BindingsList { worktree, req } => Some((worktree.clone(), *req)),
            _ => None,
        })
        .expect("picker requests bindings");
    a.update(UiEvent::Net(NetEvent::BindingsList {
        req,
        result: Ok(demo::bindings::snapshot(worktree)),
    }));
    let mut fx = Vec::new();
    a.surface_click(crate::surfaces::SurfaceHit::Row(2), &mut fx);
    assert!(nets(&fx).is_empty(), "a click sends nothing: {fx:?}");
    let Some(Overlay::Bindings(state)) = a.surfaces.overlay.as_ref() else {
        panic!("picker remains open")
    };
    assert_eq!(state.selected, 2);
    let chosen = state.selected_choice().map(|c| c.name);
    let fx = a.update(UiEvent::Key(chord(Key::Enter, Mods::NONE)));
    let sent = nets(&fx).into_iter().find_map(|cmd| match cmd {
        NetCmd::BindingsSet { body, .. } => Some(body.name.clone()),
        _ => None,
    });
    assert_eq!(sent, Some(chosen), "Enter applies the clicked row");
}

#[test]
fn focus_panel_uses_the_full_width_details_zone_at_phone_width() {
    let mut a = panel_app();
    a.update(UiEvent::Resized {
        width: 400,
        height: 600,
    });
    act(&mut a, UiAction::FocusPanel);
    assert_eq!(a.focus, Focus::Panel);
    assert!(a.layout().sidebar.is_none());
    assert!(a.layout().panel.is_some());
    assert_eq!(a.ime_target(), ImeTarget::Nowhere);
}

#[test]
fn fullscreen_keeps_details_unavailable_even_at_phone_width() {
    let mut a = app();
    open_shell(&mut a, "shell-0009");
    a.update(UiEvent::Resized {
        width: 400,
        height: 600,
    });
    act(&mut a, UiAction::FocusSidebar);
    for _ in 0..2 {
        act(&mut a, UiAction::Zoom);
    }
    assert_eq!(a.session.zoom(), Grow::Fullscreen);
    assert_eq!(a.focus, Focus::Center);
    assert!(a.layout().sidebar.is_none() && a.layout().panel.is_none());
    act(&mut a, UiAction::FocusPanel);
    assert_eq!(a.focus, Focus::Center);
    assert!(a.layout().panel.is_none());
    assert!(
        a.notice.as_deref().is_some_and(|n| n.contains("no room")),
        "{:?}",
        a.notice
    );
}

#[test]
fn focus_panel_does_not_unhide_details_when_fullscreen_hides_it() {
    let mut a = panel_app();
    open_shell(&mut a, "shell-details-fullscreen");
    a.panel_visible = false;
    for _ in 0..2 {
        act(&mut a, UiAction::Zoom);
    }
    assert_eq!(a.session.zoom(), Grow::Fullscreen);

    act(&mut a, UiAction::FocusPanel);

    assert!(
        !a.panel_visible,
        "fullscreen focus preserves the saved preference"
    );
    assert!(a.layout().panel.is_none());
    assert_ne!(a.focus, Focus::Panel);

    act(&mut a, UiAction::Zoom);
    assert_ne!(a.session.zoom(), Grow::Fullscreen);
    assert!(!a.panel_visible, "leaving fullscreen keeps Details hidden");
    assert!(a.layout().panel.is_none());
}

#[test]
fn sidebar_filter_action_switches_the_narrow_view_before_taking_input() {
    let mut a = app();
    let pane = open_shell(&mut a, "shell-0011");
    a.sidebar_visible = false;
    a.update(UiEvent::Resized {
        width: 400,
        height: 600,
    });
    act(&mut a, UiAction::SidebarFilter);
    assert_eq!(a.focus, Focus::Sidebar);
    assert!(a.layout().sidebar.is_some());
    assert!(a.layout().panes.is_empty());
    let fx = feed(&mut a, &letter('x'));
    assert!(
        nets(&fx)
            .iter()
            .all(|cmd| !matches!(cmd, NetCmd::Input { pane: id, .. } if *id == pane))
    );
    assert_eq!(a.sb.filter.text(), "x");
}

#[test]
fn narrow_toggle_actions_show_the_zone_their_controls_name() {
    // Both zones hidden: the window is not "narrow" until a zone is asked for,
    // yet the first press must put that zone on screen, not flip a flag whose
    // effect nobody can see.
    let mut a = app();
    open_shell(&mut a, "shell-0013");
    a.sidebar_visible = false;
    a.panel_visible = false;
    a.update(UiEvent::Resized {
        width: 400,
        height: 600,
    });

    act(&mut a, UiAction::TogglePanel);
    assert_eq!(a.focus, Focus::Panel);
    assert!(a.layout().panel.is_some());
    act(&mut a, UiAction::TogglePanel);
    assert_eq!(a.focus, Focus::Center);
    assert!(a.layout().panes.iter().any(|p| p.id == a.tabs[0].focus));

    act(&mut a, UiAction::ToggleSidebar);
    assert_eq!(a.focus, Focus::Sidebar);
    assert!(a.layout().sidebar.is_some());
    act(&mut a, UiAction::ToggleSidebar);
    assert_eq!(a.focus, Focus::Center);
    assert!(a.layout().panes.iter().any(|p| p.id == a.tabs[0].focus));
}

#[test]
fn bindings_picker_keeps_route_errors_visible() {
    let mut a = app();
    let fx = act(&mut a, UiAction::SwitchIdentity);
    let req = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::BindingsList { req, .. } => Some(*req),
            _ => None,
        })
        .expect("picker requests bindings");
    a.update(UiEvent::Net(NetEvent::BindingsList {
        req,
        result: Err("offline".into()),
    }));
    let Some(Overlay::Bindings(state)) = a.surfaces.overlay.as_ref() else {
        panic!("picker remains open")
    };
    assert!(
        state
            .error
            .as_deref()
            .is_some_and(|error| error.contains("offline"))
    );
}

/// A shell this client opened (so it is interactive), focused, answered with
/// session `id`.
fn open_shell(a: &mut App, id: &str) -> PaneId {
    let fx = a.update(UiEvent::Action(UiAction::SplitRight));
    let pane = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::Open { pane, .. } => Some(*pane),
            _ => None,
        })
        .expect("splitting opens a shell");
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane,
        session: id.into(),
    }));
    pane
}

#[test]
fn quit_kill_opens_cancel_default_confirmation_and_keyboard_cancels_it() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    open_shell(&mut a, "shell-0001");
    let fx = a.update(UiEvent::Action(UiAction::QuitKill));
    assert!(
        nets(&fx).is_empty(),
        "opening the confirmation sends no kill"
    );
    assert!(
        a.dialog
            .as_ref()
            .is_some_and(|d| d.title == "Kill focused session?")
    );
    // Enter on the fresh dialog is Cancel: nothing is sent.
    let enter = a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Enter),
        text: None,
        mods: Mods::NONE,
    }));
    assert!(nets(&enter).is_empty(), "the default button is Cancel");
    assert!(a.dialog.is_none());
    assert!(nets(&a.update(UiEvent::Action(UiAction::QuitKill))).is_empty());
    a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Escape),
        text: None,
        mods: Mods::NONE,
    }));
    assert!(a.dialog.is_none(), "Escape closes the confirmation");
    a.update(UiEvent::Action(UiAction::QuitKill));
    a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Tab),
        text: None,
        mods: Mods::NONE,
    }));
    let confirmed = a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Enter),
        text: None,
        mods: Mods::NONE,
    }));
    let kills: Vec<&str> = nets(&confirmed)
        .into_iter()
        .filter_map(|cmd| match cmd {
            NetCmd::Kill { session } => Some(session.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        kills,
        ["shell-0001"],
        "only the focused session, not the observed one"
    );
    assert!(a.dialog.is_none(), "confirm closes the dialog");
}

#[test]
fn killing_an_observed_session_is_refused_and_so_is_the_palette_alias() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    for action in [UiAction::QuitKill, UiAction::KillSession] {
        let fx = a.update(UiEvent::Action(action));
        assert!(nets(&fx).is_empty());
        assert!(
            a.dialog.is_none(),
            "an observer's session is not ours to kill"
        );
    }
}

#[test]
fn the_kill_alias_confirms_too() {
    let mut a = app();
    open_shell(&mut a, "shell-0002");
    assert!(nets(&a.update(UiEvent::Action(UiAction::KillSession))).is_empty());
    assert!(a.dialog.is_some(), "no kill without the confirmation");
}

/// The one session-action request in `fx`, as `(id, session, worktree, args)`.
type Sent = (
    String,
    Option<String>,
    Option<String>,
    serde_json::Value,
    u64,
);

fn session_action(fx: &[Effect]) -> Option<Sent> {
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

#[test]
fn fork_and_open_in_ide_name_the_session_or_worktree_the_route_takes() {
    let mut a = app();
    open_shell(&mut a, "shell-0003");
    let (id, session, worktree, args, _) =
        session_action(&act(&mut a, UiAction::ForkSession)).expect("a request");
    assert_eq!(id, "fork-session");
    assert_eq!(
        session.as_deref(),
        Some("shell-0003"),
        "sessions.fork takes the session"
    );
    assert_eq!((worktree, args), (None, serde_json::json!({})));
    let wt = a.panel_worktree().expect("a selected worktree");
    let (id, session, worktree, _, _) =
        session_action(&act(&mut a, UiAction::OpenInIde)).expect("a request");
    assert_eq!(id, "open-in-ide");
    assert_eq!(session, None);
    assert_eq!(
        worktree.as_deref(),
        Some(wt.as_str()),
        "editor.open takes the worktree"
    );
}

#[test]
fn fork_uses_the_focused_session_id_when_another_session_runs_the_same_program() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    a.update(UiEvent::Action(UiAction::AttachSession("test-9d0c".into())));
    let (id, session, _, _, _) =
        session_action(&a.update(UiEvent::Action(UiAction::ForkSession))).expect("fork request");
    assert_eq!(id, "fork-session");
    assert_eq!(
        session.as_deref(),
        Some("test-9d0c"),
        "the request carries the focused session id, not a cargo label lookup"
    );
}

#[test]
fn fork_without_a_focused_session_asks_for_nothing() {
    let mut a = app();
    assert!(session_action(&act(&mut a, UiAction::ForkSession)).is_none());
}

#[test]
fn warm_pool_steps_are_signed_and_aimed_at_the_selected_worktree() {
    let mut a = app();
    let wt = a.panel_worktree().expect("a selected worktree");
    for (action, delta) in [
        (UiAction::WarmPoolIncrement, 1),
        (UiAction::WarmPoolDecrement, -1),
    ] {
        let (_, _, worktree, args, _) = session_action(&act(&mut a, action)).expect("a request");
        assert_eq!(worktree.as_deref(), Some(wt.as_str()));
        assert_eq!(args, serde_json::json!({ "delta": delta }));
    }
}

#[test]
fn pr_queue_actions_aim_at_the_selected_worktree_in_the_tuis_words() {
    let mut a = app();
    let wt = a.panel_worktree().expect("a selected worktree");
    assert_eq!(UiAction::PrQueueAdd.label(), "PR queue: watch this PR");
    assert_eq!(UiAction::PrQueueRefresh.label(), "PR queue: refresh now");
    assert_eq!(UiAction::OpenInfo.label(), "Info screen");
    for (action, id) in [
        (UiAction::PrQueueAdd, "pr-queue-add"),
        (UiAction::PrQueueRefresh, "pr-queue-refresh"),
    ] {
        assert_eq!(action.tui_id(), Some(id));
        let (got, session, worktree, args, _) =
            session_action(&act(&mut a, action)).expect("a request");
        assert_eq!(got, id);
        assert_eq!(session, None);
        assert_eq!(worktree.as_deref(), Some(wt.as_str()));
        assert_eq!(args, serde_json::json!({}));
    }
}

#[test]
fn open_info_reads_the_selected_worktree_and_shows_the_report_in_a_closeable_dialog() {
    let mut a = app();
    let wt = a.panel_worktree().expect("a selected worktree");
    let fx = act(&mut a, UiAction::OpenInfo);
    let (req, worktree) = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::ReadInfo { req, worktree } => Some((*req, worktree.clone())),
            _ => None,
        })
        .expect("an info read");
    assert_eq!(worktree, wt);
    assert!(a.dialog.is_none(), "nothing opens before the answer");
    a.update(UiEvent::Net(NetEvent::InfoRead {
        req,
        worktree,
        result: Ok(serde_json::json!({
            "schema": 1,
            "report": {"workspace": [{"key": "workspace.name", "label": "Name",
                "shown": {"state": "value", "value": "demo"}, "warn": false}]},
            "redacted": ["settings"]
        })),
    }));
    let dialog = a.dialog.as_ref().expect("the report opens");
    assert!(dialog.title.starts_with("Info: "), "{}", dialog.title);
    assert!(matches!(dialog.purpose, Purpose::InfoReport));
    assert!(dialog.lines.iter().any(|l| l == "  Name: demo"));
    assert!(
        dialog
            .lines
            .last()
            .is_some_and(|l| l.starts_with("1 fact withheld")),
        "{:?}",
        dialog.lines
    );
}

#[test]
fn a_superseded_or_failed_info_read_opens_no_dialog() {
    let mut a = app();
    let first = nets(&act(&mut a, UiAction::OpenInfo))
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::ReadInfo { req, worktree } => Some((*req, worktree.clone())),
            _ => None,
        })
        .expect("a read");
    let second = nets(&act(&mut a, UiAction::OpenInfo))
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::ReadInfo { req, worktree } => Some((*req, worktree.clone())),
            _ => None,
        })
        .expect("another read");
    a.update(UiEvent::Net(NetEvent::InfoRead {
        req: first.0,
        worktree: first.1,
        result: Ok(serde_json::json!({"report": {}})),
    }));
    assert!(a.dialog.is_none(), "the late answer is ignored");
    a.update(UiEvent::Net(NetEvent::InfoRead {
        req: second.0,
        worktree: second.1,
        result: Err("the daemon refused".into()),
    }));
    assert!(a.dialog.is_none(), "a refusal is a notice, not a dialog");
}

#[test]
fn placement_inspection_is_searchable_and_shows_plan_history_and_candidate_reasons() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::OpenPalette));
    let entry = a
        .palette
        .as_ref()
        .and_then(|palette| {
            palette.items.iter().position(|item| {
                item.action == UiAction::InspectPlacement && item.label.contains("Fleet")
            })
        })
        .expect("Hosts / Fleet placement action in the searchable palette");
    a.palette.as_mut().expect("palette open").selected = entry;

    let worktree = a.panel_worktree().expect("selected worktree");
    let fx = a.update(UiEvent::Key(chord(Key::Enter, Mods::NONE)));
    let (req, requested) = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::ReadPlacementInspect { req, worktree } => Some((*req, worktree.clone())),
            _ => None,
        })
        .expect("typed placement read");
    assert_eq!(requested, worktree);
    a.update(UiEvent::Net(NetEvent::PlacementInspectRead {
        req,
        worktree: requested.clone(),
        result: Ok(PlacementInspectReply {
            worktree: requested.clone(),
            plan: Some(PlacementPlan {
                decision: "packed".into(),
                chosen: "build-host-1".into(),
                candidates: vec![
                    PlacementCandidate {
                        host: "build-host-1".into(),
                        outcome: "eligible".into(),
                    },
                    PlacementCandidate {
                        host: "example-host".into(),
                        outcome: "unknown_spec".into(),
                    },
                ],
            }),
            last_decision: Some(PlacementDecisionTrace {
                ts: 1,
                worktree: requested.clone(),
                decision: "dedicated".into(),
                chosen: "example-host".into(),
                candidates: vec![PlacementCandidate {
                    host: "example-host".into(),
                    outcome: "eligible".into(),
                }],
            }),
        }),
    }));
    let dialog = a.dialog.as_ref().expect("inspection report");
    assert!(dialog.lines.iter().any(|line| line.contains("Fresh plan")));
    assert!(
        dialog
            .lines
            .iter()
            .any(|line| line.contains("Last recorded decision"))
    );
    assert!(
        dialog
            .lines
            .iter()
            .any(|line| line.contains("build-host-1: eligible"))
    );
    assert!(
        dialog
            .lines
            .iter()
            .any(|line| line.contains("example-host: excluded — unknown_spec"))
    );
}

#[test]
fn placement_inspection_reports_unavailable_and_empty_history_and_drops_stale_reply() {
    let mut a = app();
    let worktree = a.panel_worktree().expect("selected worktree");
    let fx = act(&mut a, UiAction::InspectPlacement);
    let (req, requested) = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::ReadPlacementInspect { req, worktree } => Some((*req, worktree.clone())),
            _ => None,
        })
        .expect("placement read");
    assert_eq!(requested, worktree);
    a.update(UiEvent::Net(NetEvent::PlacementInspectRead {
        req,
        worktree: requested,
        result: Ok(PlacementInspectReply {
            worktree,
            plan: None,
            last_decision: None,
        }),
    }));
    let dialog = a.dialog.as_ref().expect("unavailable report");
    assert!(
        dialog
            .lines
            .iter()
            .any(|line| line.contains("Fresh plan unavailable"))
    );
    assert!(
        dialog
            .lines
            .iter()
            .any(|line| line.contains("no decisions recorded"))
    );

    a.dialog = None;
    let old = a.panel_worktree().expect("selected worktree");
    let fx = act(&mut a, UiAction::InspectPlacement);
    let (req, requested) = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::ReadPlacementInspect { req, worktree } => Some((*req, worktree.clone())),
            _ => None,
        })
        .expect("second placement read");
    a.update(UiEvent::Action(UiAction::NextWorktree));
    assert_ne!(a.panel_worktree().as_deref(), Some(old.as_str()));
    a.update(UiEvent::Net(NetEvent::PlacementInspectRead {
        req,
        worktree: requested.clone(),
        result: Ok(PlacementInspectReply {
            worktree: requested,
            plan: None,
            last_decision: None,
        }),
    }));
    assert!(
        a.dialog.is_none(),
        "a reply for the old selection is discarded"
    );
}

#[test]
fn mark_all_read_is_global_and_clears_the_badge_only_when_the_daemon_confirms() {
    let mut a = app();
    a.notify(crate::surfaces::toast::Level::Warn, "build failed");
    assert_eq!(a.surfaces.inbox.unread(), 1);
    let (id, session, worktree, _, req) =
        session_action(&act(&mut a, UiAction::MarkAllRead)).expect("a request");
    assert_eq!(id, "mark-all-read");
    assert_eq!(
        (session, worktree),
        (None, None),
        "no worktree: a scoped clear would leave other repositories' rows unread"
    );
    assert_eq!(
        a.surfaces.inbox.unread(),
        1,
        "nothing clears before the answer"
    );
    a.update(UiEvent::Net(NetEvent::SessionActionResult {
        req,
        id: id.clone(),
        result: Err("daemon unavailable".into()),
    }));
    assert!(
        a.surfaces
            .inbox
            .newest_first()
            .any(|e| !e.read && e.text == "build failed"),
        "a refusal leaves the entry unread"
    );
    let (_, _, _, _, req) = session_action(&act(&mut a, UiAction::MarkAllRead)).expect("again");
    a.update(UiEvent::Net(NetEvent::SessionActionResult {
        req,
        id,
        result: Ok(serde_json::json!({"ok": true})),
    }));
    assert_eq!(a.surfaces.inbox.unread(), 0, "the confirmation clears it");
}

#[test]
fn an_answer_to_a_superseded_request_changes_nothing() {
    let mut a = app();
    a.notify(crate::surfaces::toast::Level::Warn, "build failed");
    let (_, _, _, _, first) =
        session_action(&act(&mut a, UiAction::MarkAllRead)).expect("a request");
    let _second = session_action(&act(&mut a, UiAction::MarkAllRead)).expect("a request");
    a.update(UiEvent::Net(NetEvent::SessionActionResult {
        req: first,
        id: "mark-all-read".into(),
        result: Ok(serde_json::json!({})),
    }));
    assert_eq!(a.surfaces.inbox.unread(), 1, "the late answer is ignored");
}

/// The demo app with the merry-stream panel loaded (2 staged, 2 other files, a
/// pull request, 3 CI runs) and the right panel showing.
fn panel_app() -> App {
    let mut a = app();
    let wt = a.panel_worktree().expect("a selected worktree");
    a.update(UiEvent::Net(NetEvent::panel(
        wt,
        demo::panel_for("/home/demo/code/thegn/merry-stream"),
    )));
    assert!(a.panel_visible, "the panel starts shown");
    a
}

#[test]
fn focus_panel_gives_the_panel_the_keyboard_and_starts_on_the_first_item() {
    let mut a = panel_app();
    assert_ne!(a.focus, Focus::Panel);
    act(&mut a, UiAction::FocusPanel);
    assert_eq!(a.focus, Focus::Panel);
    assert_eq!(
        a.panel_focus_item(),
        Some(crate::app::panel_focus::PanelItem::Diff)
    );
    assert_eq!(a.key_ctx(), crate::actions::Ctx::Panel);
}

#[test]
fn focus_panel_reveals_a_hidden_panel() {
    let mut a = panel_app();
    act(&mut a, UiAction::TogglePanel);
    assert!(!a.panel_visible);
    act(&mut a, UiAction::FocusPanel);
    assert!(a.panel_visible && a.focus == Focus::Panel);
}

#[test]
fn up_and_down_walk_the_panel_items_and_enter_does_what_a_click_does() {
    use crate::app::panel_focus::PanelItem;
    let mut a = panel_app();
    act(&mut a, UiAction::FocusPanel);
    feed(&mut a, &chord(Key::Down, Mods::NONE));
    assert_eq!(a.panel_focus_item(), Some(PanelItem::Sync(0)));
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert!(
        nets(&fx).iter().any(|c| matches!(
            c,
            NetCmd::GitSync {
                op: GitSyncOp::Fetch,
                ..
            }
        )),
        "Enter on Fetch fetches: {fx:?}"
    );
    // j/k are the same keys as Down/Up.
    feed(&mut a, &letter('k'));
    assert_eq!(a.panel_focus_item(), Some(PanelItem::Diff));
    // Five more: the three sync buttons, then "Unstage all" (something is
    // staged), then the first file.
    for _ in 0..5 {
        feed(&mut a, &letter('j'));
    }
    assert_eq!(a.panel_focus_item(), Some(PanelItem::File(0)));
    feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert_eq!(
        a.overlay().map(crate::surfaces::Overlay::kind),
        Some(crate::surfaces::geom::Kind::Diff),
        "Enter on a changed file opens the diff"
    );
}

#[test]
fn pull_request_and_ci_rows_open_their_surfaces() {
    use crate::app::panel_focus::PanelItem;
    let mut a = panel_app();
    act(&mut a, UiAction::FocusPanel);
    let items = a.panel_items();
    let pr = items
        .iter()
        .position(|i| *i == PanelItem::Pr)
        .expect("a PR row");
    for _ in 0..pr {
        feed(&mut a, &chord(Key::Down, Mods::NONE));
    }
    feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert_eq!(
        a.overlay().map(crate::surfaces::Overlay::kind),
        Some(crate::surfaces::geom::Kind::PullRequest)
    );
    feed(&mut a, &chord(Key::Escape, Mods::NONE));
    assert!(a.overlay().is_none());
    assert_eq!(
        a.focus,
        Focus::Panel,
        "closing the overlay returns to the panel"
    );
    feed(&mut a, &chord(Key::Down, Mods::NONE));
    assert_eq!(a.panel_focus_item(), Some(PanelItem::Run(0)));
    feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert_eq!(
        a.overlay().map(crate::surfaces::Overlay::kind),
        Some(crate::surfaces::geom::Kind::Checks)
    );
}

#[test]
fn page_keys_jump_sections_and_the_cursor_stops_at_the_ends() {
    use crate::app::panel_focus::PanelItem;
    let mut a = panel_app();
    act(&mut a, UiAction::FocusPanel);
    feed(&mut a, &chord(Key::PageDown, Mods::NONE));
    assert_eq!(a.panel_focus_item(), Some(PanelItem::Pr));
    feed(&mut a, &chord(Key::PageDown, Mods::NONE));
    assert_eq!(a.panel_focus_item(), Some(PanelItem::Run(0)));
    feed(&mut a, &chord(Key::End, Mods::NONE));
    feed(&mut a, &chord(Key::Down, Mods::NONE));
    assert!(
        matches!(a.panel_focus_item(), Some(PanelItem::Run(_))),
        "no wrap past the end"
    );
    feed(&mut a, &chord(Key::Home, Mods::NONE));
    feed(&mut a, &chord(Key::Up, Mods::NONE));
    assert_eq!(
        a.panel_focus_item(),
        Some(PanelItem::Diff),
        "no wrap past the start"
    );
}

#[test]
fn tab_and_f6_cycle_the_regions_sidebar_panes_panel() {
    let mut a = panel_app();
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    act(&mut a, UiAction::FocusSidebar);
    assert_eq!(a.focus, Focus::Sidebar);
    feed(&mut a, &chord(Key::Tab, Mods::NONE));
    assert_eq!(
        a.focus,
        Focus::Center,
        "Tab leaves the sidebar for the panes"
    );
    feed(&mut a, &chord(Key::F(6), Mods::NONE));
    assert_eq!(
        a.focus,
        Focus::Panel,
        "F6 goes on from the panes to the panel"
    );
    feed(&mut a, &chord(Key::Tab, Mods::NONE));
    assert_eq!(
        a.focus,
        Focus::Sidebar,
        "Tab wraps from the panel to the sidebar"
    );
    feed(&mut a, &chord(Key::Tab, Mods::SHIFT));
    assert_eq!(a.focus, Focus::Panel, "Shift+Tab goes back");
    feed(&mut a, &chord(Key::Tab, Mods::SHIFT));
    assert_eq!(a.focus, Focus::Center);
    feed(&mut a, &chord(Key::F(6), Mods::SHIFT));
    assert_eq!(a.focus, Focus::Sidebar, "Shift+F6 goes back from the panes");
}

#[test]
fn escape_returns_from_the_panel_to_the_panes() {
    let mut a = panel_app();
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    act(&mut a, UiAction::FocusPanel);
    feed(&mut a, &chord(Key::Escape, Mods::NONE));
    assert_eq!(a.focus, Focus::Center);
}

#[test]
fn hiding_the_panel_takes_the_keyboard_off_it() {
    let mut a = panel_app();
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    act(&mut a, UiAction::FocusPanel);
    act(&mut a, UiAction::TogglePanel);
    assert_ne!(
        a.focus,
        Focus::Panel,
        "keys must not go to a panel nobody can see"
    );
    assert_ne!(a.key_ctx(), crate::actions::Ctx::Panel);
}

#[test]
fn a_press_on_a_panel_item_moves_the_keyboard_to_it() {
    use crate::app::panel_focus::{PanelItem, hit_of};
    let mut a = panel_app();
    let fx = a.update(UiEvent::Action(UiAction::Refresh));
    drop(fx);
    a.focus = Focus::Sidebar;
    a.focus_panel_item(PanelItem::File(1));
    assert_eq!(a.focus, Focus::Panel);
    assert_eq!(a.panel_focus_hit(), Some(hit_of(PanelItem::File(1))));
}

/// The demo app with an interactive shell focused and two registers filled.
fn register_app() -> (App, PaneId) {
    let mut a = app();
    let pane = open_shell(&mut a, "shell-0007");
    let mut cfg = a.prefs().clone();
    cfg.registers.insert('a', "git status --short".into());
    cfg.registers.insert('b', "cargo test -p thegn-gui".into());
    a.set_prefs(cfg);
    (a, pane)
}

fn inputs(fx: &[Effect]) -> Vec<(PaneId, String)> {
    nets(fx)
        .into_iter()
        .filter_map(|c| match c {
            NetCmd::Input { pane, bytes } => Some((*pane, String::from_utf8_lossy(bytes).into())),
            NetCmd::Paste { pane, text } => Some((*pane, text.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn paste_register_picks_a_register_and_pastes_it_into_the_focused_pane_only() {
    let (mut a, pane) = register_app();
    // A second interactive pane, with sync on: the paste still goes to one.
    let other = open_shell(&mut a, "shell-0008");
    act(&mut a, UiAction::SyncPanes);
    let fx = act(&mut a, UiAction::PasteRegister);
    assert!(nets(&fx).is_empty(), "opening the picker sends nothing");
    let d = a.dialog.as_ref().expect("the picker");
    assert_eq!(d.title, "Paste from register");
    let labels: Vec<_> = d
        .pick
        .as_ref()
        .unwrap()
        .items
        .iter()
        .map(|i| i.label.clone())
        .collect();
    assert!(
        labels.iter().any(|l| l.starts_with("a  git status")),
        "{labels:?}"
    );
    assert!(
        labels.iter().any(|l| l.contains("System clipboard")),
        "{labels:?}"
    );
    for c in "cargo".chars() {
        feed(&mut a, &letter(c));
    }
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    let sent = inputs(&fx);
    assert_eq!(sent.len(), 1, "one pane: {sent:?}");
    assert_eq!(sent[0].0, other, "the focused pane, not {pane}");
    assert!(sent[0].1.contains("cargo test -p thegn-gui"), "{sent:?}");
    assert!(a.dialog.is_none());
    assert!(a.sync_panes, "pasting does not end sync");
}

#[test]
fn the_register_picker_pastes_nothing_until_enter_and_escape_cancels() {
    let (mut a, _) = register_app();
    act(&mut a, UiAction::PasteRegister);
    let fx = feed(&mut a, &chord(Key::Down, Mods::NONE));
    assert!(
        inputs(&fx).is_empty(),
        "moving the selection pastes nothing"
    );
    let fx = feed(&mut a, &chord(Key::Escape, Mods::NONE));
    assert!(inputs(&fx).is_empty() && a.dialog.is_none());
}

#[test]
fn the_clipboard_entry_is_the_ordinary_paste() {
    let (mut a, _) = register_app();
    act(&mut a, UiAction::PasteRegister);
    for c in "clipboard".chars() {
        feed(&mut a, &letter(c));
    }
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert!(
        fx.iter().any(|e| matches!(e, Effect::ReadClipboard)),
        "{fx:?}"
    );
}

#[test]
fn paste_register_needs_an_interactive_pane() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    act(&mut a, UiAction::PasteRegister);
    assert!(a.dialog.is_none(), "an observer takes no input");
    assert!(
        a.surfaces
            .toasts
            .items()
            .iter()
            .any(|t| t.text.contains("interactive")),
        "the refusal is said"
    );
}

#[test]
fn paste_register_requires_the_terminal_zone_at_open_and_delivery() {
    for (zone, action) in [
        ("Sidebar", UiAction::FocusSidebar),
        ("Details", UiAction::FocusPanel),
    ] {
        let (mut a, pane) = register_app();
        a.update(UiEvent::Resized {
            width: 400,
            height: 600,
        });
        act(&mut a, action);
        assert!(a.layout().panes.is_empty(), "{zone} hides the terminal");

        let fx = act(&mut a, UiAction::PasteRegister);
        assert!(a.dialog.is_none(), "the picker stays closed in {zone}");
        assert!(inputs(&fx).is_empty());

        let fx = act(&mut a, UiAction::Paste);
        assert!(
            fx.iter()
                .all(|effect| !matches!(effect, Effect::ReadClipboard)),
            "ordinary paste does not start a clipboard read from {zone}"
        );

        let mut fx = Vec::new();
        a.paste_register('a', &mut fx);
        assert!(
            inputs(&fx).is_empty(),
            "register bytes stay out of {pane:?}"
        );
        assert!(
            fx.iter()
                .all(|effect| !matches!(effect, Effect::ReadClipboard)),
            "clipboard reads are not started from {zone}"
        );

        let mut fx = Vec::new();
        a.paste_register(crate::registers::CLIPBOARD, &mut fx);
        assert!(
            fx.iter()
                .all(|effect| !matches!(effect, Effect::ReadClipboard)),
            "the register picker's clipboard choice is ignored from {zone}"
        );

        let fx = a.update(UiEvent::Paste("late clipboard result".into()));
        assert!(
            inputs(&fx).is_empty(),
            "late clipboard bytes stay out of {pane:?}"
        );
    }
}

#[test]
fn copying_to_a_register_keeps_it_persists_the_config_and_fills_the_default() {
    let (mut a, _) = register_app();
    let mut fx = Vec::new();
    a.yank_register('k', "kept\ntext", &mut fx);
    let saved = fx
        .iter()
        .find_map(|e| match e {
            Effect::PersistConfig { cfg: c, .. } => Some(c.clone()),
            _ => None,
        })
        .expect("the config is saved");
    assert_eq!(saved.registers[&'k'], "kept\ntext");
    assert_eq!(
        saved.registers[&'"'], "kept\ntext",
        "the default register follows"
    );
    assert_eq!(
        saved.registers[&'a'], "git status --short",
        "others are kept"
    );
    assert_eq!(a.prefs().registers, saved.registers);
}

#[test]
fn copying_to_a_register_with_nothing_selected_asks_for_a_selection() {
    let (mut a, _) = register_app();
    act(&mut a, UiAction::YankToRegister);
    assert!(a.dialog.is_none());
    assert!(
        a.surfaces
            .toasts
            .items()
            .iter()
            .any(|t| t.text.contains("select some text")),
        "said"
    );
}

#[test]
fn an_oversize_copy_is_refused_and_changes_nothing() {
    let (mut a, _) = register_app();
    let before = a.prefs().registers.clone();
    let mut fx = Vec::new();
    a.yank_register('z', &"x".repeat(crate::registers::MAX_BYTES + 1), &mut fx);
    assert!(fx.is_empty(), "nothing saved");
    assert_eq!(a.prefs().registers, before);
}

/// An app with no worktrees at all: nothing can be selected.
fn empty_app() -> App {
    let mut a = App::new(Theme::default(), true);
    a.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
    a.take_damage();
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

fn mutating(fx: &[Effect]) -> usize {
    nets(fx)
        .iter()
        .filter(|c| {
            matches!(
                c,
                NetCmd::GitStage { .. } | NetCmd::GitCommit { .. } | NetCmd::GitSync { .. }
            )
        })
        .count()
}

/// A left press on header/panel action button `n` (what a click delivers).
fn click_action(a: &mut App, n: u8) -> Vec<Effect> {
    let mut fx = Vec::new();
    a.surface_press(
        crate::hit::Hit::Surface(crate::surfaces::SurfaceHit::Action(n)),
        PointerButton::Left,
        &mut fx,
    );
    fx
}

/// Whether a toast (a notice the user was shown) says `needle`.
fn said(a: &App, needle: &str) -> bool {
    a.surfaces
        .toasts
        .items()
        .iter()
        .any(|t| t.text.contains(needle))
}

fn act(a: &mut App, action: UiAction) -> Vec<Effect> {
    a.update(UiEvent::Action(action))
}

fn feed(a: &mut App, k: &KeyInput) -> Vec<Effect> {
    a.update(UiEvent::Key(k.clone()))
}

fn letter(c: char) -> KeyInput {
    KeyInput {
        key: Some(Key::Char(c)),
        text: Some(c.to_string()),
        mods: Mods::NONE,
    }
}

fn chord(key: Key, mods: Mods) -> KeyInput {
    KeyInput {
        key: Some(key),
        text: None,
        mods,
    }
}

/// The Space bar in every shape a browser can deliver it, built the way the
/// shell builds a key: winit's logical key through `translate`, then `resolve`.
fn space_shapes() -> Vec<(&'static str, KeyInput)> {
    let policy = KeyPolicy {
        host: Host::Other,
        option_as_meta: false,
    };
    [
        ("named key, text", WKey::Named(NamedKey::Space), Some(" ")),
        ("named key, no text", WKey::Named(NamedKey::Space), None),
        ("character, text", WKey::Character(" ".into()), Some(" ")),
        ("character, no text", WKey::Character(" ".into()), None),
    ]
    .into_iter()
    .map(|(name, logical, text)| {
        let fact = KeyFact {
            key: keys::translate(&logical, KeyLocation::Standard),
            text: text.map(str::to_string),
            physical: Some(' '),
        };
        (name, keys::resolve(&fact, ModState::default(), policy))
    })
    .collect()
}

/// Type `a`, Space, `b`.
fn type_a_b(a: &mut App, space: &KeyInput) {
    feed(a, &letter('a'));
    feed(a, space);
    feed(a, &letter('b'));
}

/// Run `body` once per Space shape, on a fresh app.
fn each_shape(body: impl Fn(&mut App, &KeyInput, &str)) {
    for (name, space) in space_shapes() {
        let mut a = app();
        body(&mut a, &space, name);
    }
}

// ---- Space, in every text target ------------------------------------------------

#[test]
fn the_palette_query_holds_a_space_in_every_web_shape() {
    each_shape(|a, space, shape| {
        act(a, UiAction::OpenPalette);
        type_a_b(a, space);
        assert_eq!(a.palette.as_ref().unwrap().query, "a b", "{shape}");
    });
}

#[test]
fn the_pane_search_holds_a_space_in_every_web_shape() {
    each_shape(|a, space, shape| {
        act(a, UiAction::NewSession);
        act(a, UiAction::SearchPane);
        type_a_b(a, space);
        assert_eq!(a.search().unwrap().input.text(), "a b", "{shape}");
    });
}

#[test]
fn the_checks_log_search_holds_a_space_in_every_web_shape() {
    each_shape(|a, space, shape| {
        act(a, UiAction::OpenCi);
        type_a_b(a, space);
        let Some(Overlay::Checks(s)) = a.surfaces.overlay.as_ref() else {
            panic!("checks overlay ({shape})")
        };
        assert_eq!(s.search.text(), "a b", "{shape}");
    });
}

#[test]
fn the_commit_editor_holds_a_space_in_every_web_shape() {
    each_shape(|a, space, shape| {
        act(a, UiAction::ShowDiff);
        type_a_b(a, space);
        let Some(Overlay::Diff(s)) = a.surfaces.overlay.as_ref() else {
            panic!("diff overlay ({shape})")
        };
        assert_eq!(s.message.text(), "a b", "{shape}");
    });
}

#[test]
fn a_dialog_text_field_holds_a_space_in_every_web_shape() {
    each_shape(|a, space, shape| {
        act(a, UiAction::NewWorktree);
        type_a_b(a, space);
        let d = a.dialog.as_ref().expect("the new-worktree dialog");
        assert_eq!(d.text_of("Branch"), Some("a b"), "{shape}");
    });
}

#[test]
fn the_sidebar_filter_holds_a_space_in_every_web_shape() {
    each_shape(|a, space, shape| {
        act(a, UiAction::FocusSidebar);
        feed(a, &letter('/'));
        assert!(a.sb.filter_editing, "{shape}: the filter is open");
        type_a_b(a, space);
        assert_eq!(a.sb.filter.text(), "a b", "{shape}");
    });
}

#[test]
fn the_help_and_keymap_searches_hold_a_space_in_every_web_shape() {
    each_shape(|a, space, shape| {
        act(a, UiAction::OpenHelp);
        type_a_b(a, space);
        let Some(Overlay::Help(h)) = a.surfaces.overlay.as_ref() else {
            panic!("help ({shape})")
        };
        assert_eq!(h.query(), "a b", "{shape}");
        act(a, UiAction::OpenKeymap);
        type_a_b(a, space);
        let Some(Overlay::Keymap(k)) = a.surfaces.overlay.as_ref() else {
            panic!("keymap ({shape})")
        };
        assert_eq!(k.input.text(), "a b", "{shape}");
    });
}

#[test]
fn every_global_search_field_holds_a_space_in_every_web_shape() {
    each_shape(|a, space, shape| {
        act(a, UiAction::SearchReplaceOpen);
        for field in 0..4 {
            type_a_b(a, space);
            let Some(Overlay::Search(s)) = a.surfaces.overlay.as_ref() else {
                panic!("search ({shape})")
            };
            let held = [&s.query, &s.replacement, &s.include, &s.exclude][field].text();
            assert_eq!(held, "a b", "{shape}: field {field}");
            feed(a, &chord(Key::Tab, Mods::NONE));
        }
    });
}

#[test]
fn the_launch_filter_holds_a_space_in_every_web_shape() {
    each_shape(|a, space, shape| {
        a.update(UiEvent::Net(NetEvent::LaunchFeature(true)));
        act(a, UiAction::LaunchMenu);
        type_a_b(a, space);
        let Some(Overlay::Launch(s)) = a.surfaces.overlay.as_ref() else {
            panic!("launch ({shape})")
        };
        assert_eq!(s.filter.text(), "a b", "{shape}");
    });
}

#[test]
fn the_theme_builder_hex_and_name_fields_hold_a_space_in_every_web_shape() {
    each_shape(|a, space, shape| {
        act(a, UiAction::ThemeBuilderOpen);
        type_a_b(a, space);
        {
            let Some(Overlay::ThemeBuilder(b)) = a.surfaces.overlay.as_ref() else {
                panic!("theme builder ({shape})")
            };
            assert_eq!(b.hex.text(), "a b", "{shape}: the hex field");
            assert!(!b.hex_valid());
        }
        feed(a, &chord(Key::Tab, Mods::NONE));
        type_a_b(a, space);
        let Some(Overlay::ThemeBuilder(b)) = a.surfaces.overlay.as_ref() else {
            panic!("theme builder ({shape})")
        };
        assert_eq!(b.name.text(), "a b", "{shape}: the name field");
        assert!(
            b.name_problem().is_some(),
            "{shape}: a space cannot be in a name"
        );
    });
}

#[test]
fn settings_have_no_text_field_and_space_activates_the_focused_row_instead() {
    each_shape(|a, space, shape| {
        act(a, UiAction::OpenSettings);
        feed(a, space);
        assert!(
            matches!(a.surfaces.overlay, Some(Overlay::Settings(_))),
            "{shape}: Space does not close or type into settings"
        );
        assert!(a.palette.is_none() && a.dialog.is_none(), "{shape}");
    });
}

#[test]
fn a_chord_with_space_is_never_typed_into_a_field() {
    let mut a = app();
    act(&mut a, UiAction::OpenPalette);
    feed(&mut a, &letter('a'));
    // Ctrl+Space is a chord (a NUL to a program), not a space in a query.
    feed(&mut a, &chord(Key::Char(' '), Mods::CTRL));
    assert_eq!(a.palette.as_ref().unwrap().query, "a");
}

// ---- the diff's focus model --------------------------------------------------------

fn reply(files: &[&str]) -> GitDiffReply {
    GitDiffReply {
        worktree: String::new(),
        diff_id: String::new(),
        base: "main".into(),
        target: "a1b2c3d".into(),
        total_files: files.len(),
        files: files
            .iter()
            .map(|p| GitDiffFile {
                path: (*p).into(),
                old_path: None,
                is_submodule: false,
                additions: 1,
                deletions: 0,
                hunks: 1,
                blob: format!("blob-{p}"),
            })
            .collect(),
        next_offset: None,
        file: None,
    }
}

/// The diff overlay open on two files, the first one's hunks pending.
fn diff_app() -> App {
    let mut a = app();
    // What the panel showed as staged, with its index tree: the commit guard
    // refuses to commit an index it was never shown.
    let wt = a.panel_worktree().expect("demo selection");
    a.update(UiEvent::Net(NetEvent::panel(
        wt,
        demo::panel_for("/home/demo/code/thegn/merry-stream"),
    )));
    let fx = act(&mut a, UiAction::ShowDiff);
    let req = fx
        .iter()
        .find_map(|e| match e {
            Effect::Net(
                NetCmd::GitDiffList { req, .. } | NetCmd::GitDiffListAgainst { req, .. },
            ) => Some(*req),
            _ => None,
        })
        .expect("a list request");
    a.update(UiEvent::Net(NetEvent::GitDiffList {
        req,
        result: Ok(reply(&["a.rs", "b.rs"])),
    }));
    a
}

fn diff(a: &App) -> &crate::surfaces::diff::DiffState {
    match a.surfaces.overlay.as_ref() {
        Some(Overlay::Diff(s)) => s,
        other => panic!("not the diff overlay: {other:?}"),
    }
}

#[test]
fn the_editor_owns_every_key_but_escape_and_the_focus_switch() {
    let mut a = diff_app();
    assert_eq!(
        diff(&a).focus,
        DiffFocus::Editor,
        "the editor has the keyboard on open"
    );
    let (selected, mode, hunk) = {
        let s = diff(&a);
        (s.selected, s.mode, s.hunk_selected)
    };
    // None of these may reach the diff, the git actions or the keymap.
    for (name, k) in [
        ("Tab", chord(Key::Tab, Mods::NONE)),
        ("Shift+Tab", chord(Key::Tab, Mods::SHIFT)),
        ("Down", chord(Key::Down, Mods::NONE)),
        ("Up", chord(Key::Up, Mods::NONE)),
        ("PageDown", chord(Key::PageDown, Mods::NONE)),
        ("PageUp", chord(Key::PageUp, Mods::NONE)),
        ("Ctrl+U", chord(Key::Char('u'), Mods::CTRL)),
        ("Ctrl+P", chord(Key::Char('p'), Mods::CTRL)),
        (
            "Ctrl+Shift+P",
            chord(Key::Char('P'), Mods::CTRL | Mods::SHIFT),
        ),
        (
            "Ctrl+Shift+H",
            chord(Key::Char('H'), Mods::CTRL | Mods::SHIFT),
        ),
        ("Ctrl+,", chord(Key::Char(','), Mods::CTRL)),
    ] {
        let fx = feed(&mut a, &k);
        assert!(nets(&fx).is_empty(), "{name} sent {:?}", nets(&fx));
        assert!(
            a.dialog.is_none() && a.palette.is_none(),
            "{name} opened something"
        );
        let s = diff(&a);
        assert_eq!(
            (s.selected, s.mode, s.hunk_selected, s.focus),
            (selected, mode, hunk, DiffFocus::Editor),
            "{name} acted on the diff"
        );
    }
    // Letters, spaces and punctuation are the editor's.
    for c in "feat: try the editor".chars() {
        feed(&mut a, &letter(c));
    }
    assert_eq!(diff(&a).message.text(), "feat: try the editor");
}

#[test]
fn enter_adds_a_line_in_the_editor_and_the_caret_keys_move_within_it() {
    let mut a = diff_app();
    for c in "ab".chars() {
        feed(&mut a, &letter(c));
    }
    feed(&mut a, &chord(Key::Enter, Mods::NONE));
    feed(&mut a, &letter('c'));
    assert_eq!(diff(&a).message.text(), "ab\nc");
    let fx = feed(&mut a, &chord(Key::Left, Mods::NONE));
    assert!(nets(&fx).is_empty());
    feed(&mut a, &letter('X'));
    assert_eq!(
        diff(&a).message.text(),
        "ab\nXc",
        "Left moved the caret, it did not move the diff"
    );
    assert_eq!(diff(&a).selected, 0);
}

#[test]
fn ctrl_enter_commits_once_per_press_and_a_held_key_is_latched() {
    let mut a = diff_app();
    for c in "fix: it".chars() {
        feed(&mut a, &letter(c));
    }
    let first = feed(&mut a, &chord(Key::Enter, Mods::CTRL));
    assert_eq!(mutating(&first), 1, "the first press commits");
    let repeats: usize = (0..5)
        .map(|_| mutating(&feed(&mut a, &chord(Key::Enter, Mods::CTRL))))
        .sum();
    assert_eq!(repeats, 0, "a held key's repeats send nothing");
    // The commit's answer frees the editor and clears the message.
    a.update(UiEvent::Net(NetEvent::GitResult {
        req: 0,
        operation: "commit".into(),
        result: Ok("c0ffee".into()),
    }));
    assert_eq!(diff(&a).message.text(), "", "success clears the message");
}

#[test]
fn escape_leaves_the_surface_from_either_focus() {
    let mut a = diff_app();
    feed(&mut a, &chord(Key::Escape, Mods::NONE));
    assert!(a.surfaces.overlay.is_none(), "from the editor");
    let mut a = diff_app();
    feed(&mut a, &chord(Key::Char('g'), Mods::CTRL));
    assert_eq!(diff(&a).focus, DiffFocus::Diff);
    feed(&mut a, &chord(Key::Escape, Mods::NONE));
    assert!(a.surfaces.overlay.is_none(), "from the diff");
}

#[test]
fn the_diff_focus_navigates_and_never_types_into_the_editor() {
    let mut a = diff_app();
    feed(&mut a, &chord(Key::Char('g'), Mods::CTRL));
    assert_eq!(diff(&a).focus, DiffFocus::Diff);
    // Typing does nothing here.
    for c in "hello world".chars() {
        feed(&mut a, &letter(c));
    }
    feed(&mut a, &chord(Key::Char(' '), Mods::NONE));
    assert_eq!(
        diff(&a).message.text(),
        "",
        "the editor does not hear the diff's keys"
    );
    // Down steps to the next file and asks for its hunks; Tab flips the view.
    let fx = feed(&mut a, &chord(Key::Down, Mods::NONE));
    assert_eq!(diff(&a).selected, 1);
    assert!(
        nets(&fx)
            .iter()
            .any(|c| matches!(c, NetCmd::GitDiffFile { path, .. } | NetCmd::GitDiffFileAgainst { path, .. } if path == "b.rs"))
    );
    feed(&mut a, &chord(Key::Tab, Mods::NONE));
    assert_eq!(diff(&a).mode, crate::surfaces::diff::DiffMode::SideBySide);
    // Ctrl+G hands the keyboard back.
    feed(&mut a, &chord(Key::Char('g'), Mods::CTRL));
    assert_eq!(diff(&a).focus, DiffFocus::Editor);
    feed(&mut a, &letter('x'));
    assert_eq!(diff(&a).message.text(), "x");
}

#[test]
fn ctrl_u_and_ctrl_p_in_the_diff_never_pull_or_push_from_either_focus() {
    for list_focus in [false, true] {
        let mut a = diff_app();
        if list_focus {
            feed(&mut a, &chord(Key::Char('g'), Mods::CTRL));
        }
        for k in [
            chord(Key::Char('u'), Mods::CTRL),
            chord(Key::Char('p'), Mods::CTRL),
        ] {
            let fx = feed(&mut a, &k);
            assert_eq!(mutating(&fx), 0, "list_focus={list_focus}");
            assert!(a.dialog.is_none(), "list_focus={list_focus}");
        }
    }
}

// ---- mutating git actions ------------------------------------------------------------

/// The one confirmation every push and pull must open: Cancel is the focused
/// button, and the box names the worktree, branch and remote.
fn assert_confirmation(a: &App, op: GitSyncOp, entry: &str) {
    let d = a
        .dialog
        .as_ref()
        .unwrap_or_else(|| panic!("{entry}: no confirmation"));
    let Purpose::GitSync {
        worktree,
        branch,
        remote,
        op: got,
    } = &d.purpose
    else {
        panic!("{entry}: not a sync confirmation: {:?}", d.purpose)
    };
    assert_eq!(*got, op, "{entry}");
    assert_eq!(d.buttons[0].label, "Cancel", "{entry}");
    assert_eq!(
        d.focus,
        super::dialog::Focus::Button(0),
        "{entry}: Cancel is the default"
    );
    let text = d.lines.join("\n");
    for named in [worktree, branch, remote] {
        assert!(!named.is_empty(), "{entry}");
        assert!(
            text.contains(named.as_str()),
            "{entry}: {named} is on the box: {text}"
        );
    }
}

#[test]
fn push_and_pull_open_the_confirmation_from_every_entry_point_and_send_nothing() {
    for (op, action, leader, id) in [
        (GitSyncOp::Pull, UiAction::GitPull, 'L', "git-pull"),
        (GitSyncOp::Push, UiAction::GitPush, 'P', "git-push"),
    ] {
        // The actions id (what the control API and the keymap file name).
        let mut a = app();
        let fx = act(&mut a, UiAction::from_id(id).expect("the id exists"));
        assert_eq!(mutating(&fx), 0, "{id}");
        assert_confirmation(&a, op, id);

        // The palette: the entry exists, and Enter on it only opens the box.
        let mut a = app();
        act(&mut a, UiAction::OpenPalette);
        for c in action.label().to_lowercase().chars() {
            feed(&mut a, &letter(c));
        }
        let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
        assert_eq!(mutating(&fx), 0, "palette {id}");
        assert_confirmation(&a, op, "palette");

        // The chord: the leader, then Shift+letter.
        let mut a = app();
        feed(&mut a, &chord(Key::Char(' '), Mods::CTRL | Mods::SHIFT));
        let fx = feed(
            &mut a,
            &KeyInput {
                key: Some(Key::Char(leader)),
                text: Some(leader.to_string()),
                mods: Mods::SHIFT,
            },
        );
        assert_eq!(mutating(&fx), 0, "chord {id}");
        assert_confirmation(&a, op, "leader chord");

        // The panel button.
        let mut a = app();
        let hit = if op == GitSyncOp::Pull { 11 } else { 12 };
        let fx = click_action(&mut a, hit);
        assert_eq!(mutating(&fx), 0, "panel {id}");
        assert_confirmation(&a, op, "panel button");

        // The diff surface's own buttons.
        let mut a = diff_app();
        let hit = if op == GitSyncOp::Pull { 5 } else { 6 };
        let fx = click_action(&mut a, hit);
        assert_eq!(mutating(&fx), 0, "diff surface {id}");
        assert_confirmation(&a, op, "diff surface button");
    }
}

#[test]
fn enter_on_the_confirmation_cancels_and_only_the_named_button_sends() {
    let mut a = app();
    act(&mut a, UiAction::GitPush);
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert_eq!(
        mutating(&fx),
        0,
        "Enter on the default (Cancel) sends nothing"
    );
    assert!(a.dialog.is_none(), "and closes the box");
    // Tab to the Push button, Enter: now it goes, exactly once.
    act(&mut a, UiAction::GitPush);
    feed(&mut a, &chord(Key::Tab, Mods::NONE));
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert_eq!(mutating(&fx), 1);
    assert!(matches!(
        nets(&fx)[..],
        [NetCmd::GitSync {
            op: GitSyncOp::Push,
            ..
        }]
    ));
}

#[test]
fn no_mutating_call_is_sent_with_no_selected_worktree() {
    let mut a = empty_app();
    assert_eq!(a.panel_worktree(), None);
    for action in [
        UiAction::GitPush,
        UiAction::GitPull,
        UiAction::GitFetch,
        UiAction::ShowDiff,
    ] {
        let fx = act(&mut a, action.clone());
        assert!(nets(&fx).is_empty(), "{action:?} sent {:?}", nets(&fx));
        assert!(a.dialog.is_none(), "{action:?} opened a confirmation");
        assert!(a.surfaces.overlay.is_none(), "{action:?} opened a surface");
    }
    // The panel buttons and the palette reach the same refusal.
    for hit in [8, 10, 11, 12] {
        let fx = click_action(&mut a, hit);
        assert!(nets(&fx).is_empty(), "panel button {hit}");
        assert!(a.dialog.is_none(), "panel button {hit}");
    }
    act(&mut a, UiAction::OpenPalette);
    for c in "push".chars() {
        feed(&mut a, &letter(c));
    }
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert!(nets(&fx).is_empty() && a.dialog.is_none());
    assert!(said(&a, "select a worktree"), "the refusal says what to do");
}

#[test]
fn a_second_click_while_one_is_in_flight_sends_nothing() {
    let mut a = app();
    let first = act(&mut a, UiAction::GitFetch);
    assert_eq!(mutating(&first), 1);
    for action in [UiAction::GitFetch, UiAction::GitPull, UiAction::GitPush] {
        let fx = act(&mut a, action.clone());
        assert_eq!(mutating(&fx), 0, "{action:?} while fetch runs");
        assert!(
            a.dialog.is_none(),
            "{action:?} must not even ask while one runs"
        );
    }
    let fx = click_action(&mut a, 10);
    assert_eq!(mutating(&fx), 0, "the panel's Fetch button");
    // Its answer frees the controls.
    let req = req_of(&first, |c| match c {
        NetCmd::GitSync { req, .. } => Some(*req),
        _ => None,
    })
    .unwrap();
    a.update(UiEvent::Net(NetEvent::GitResult {
        req,
        operation: "fetch".into(),
        result: Ok("fetched".into()),
    }));
    assert_eq!(mutating(&act(&mut a, UiAction::GitFetch)), 1);
}

#[test]
fn a_confirmation_pressed_after_another_operation_started_sends_nothing() {
    let mut a = app();
    act(&mut a, UiAction::GitPull);
    assert!(a.dialog.is_some());
    // A fetch starts while the box is open (the panel button stays live).
    assert_eq!(mutating(&act(&mut a, UiAction::GitFetch)), 1);
    feed(&mut a, &chord(Key::Tab, Mods::NONE));
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert_eq!(mutating(&fx), 0, "the pull waits for the fetch");
}

// ---- the palette --------------------------------------------------------------------

fn top_hits(query: &str) -> Vec<UiAction> {
    let mut a = app();
    act(&mut a, UiAction::OpenPalette);
    for c in query.chars() {
        feed(&mut a, &letter(c));
    }
    a.palette
        .as_ref()
        .unwrap()
        .items
        .iter()
        .map(|i| i.action.clone())
        .collect()
}

#[test]
fn a_prefix_shared_with_a_read_only_action_never_ranks_pull_or_push_first() {
    for q in [
        "p",
        "pu",
        "pul",
        "pull",
        "pus",
        "push",
        "pull req",
        "pull request",
    ] {
        let hits = top_hits(q);
        let first = hits
            .first()
            .unwrap_or_else(|| panic!("{q:?} matches nothing"));
        let read_only_match = hits
            .iter()
            .any(|a| !matches!(a, UiAction::GitPull | UiAction::GitPush));
        if read_only_match {
            assert!(
                !matches!(first, UiAction::GitPull | UiAction::GitPush),
                "{q:?} puts {first:?} first"
            );
        }
    }
}

#[test]
fn natural_queries_rank_their_surface_first() {
    for (query, want) in [
        ("thegn diff", UiAction::ShowDiff),
        ("thegn ci runs", UiAction::OpenCi),
        ("thegn search", UiAction::SearchReplaceOpen),
        ("thegn setup", UiAction::SetupWizard),
        ("diff", UiAction::ShowDiff),
        ("show diff", UiAction::ShowDiff),
        ("pull request", UiAction::OpenPr),
        ("pull req", UiAction::OpenPr),
        ("checks", UiAction::OpenCi),
        ("queue", UiAction::OpenMergeQueue),
        ("usage", UiAction::OpenUsage),
        ("monitor", UiAction::OpenMonitor),
        ("calendar", UiAction::OpenCalendar),
        ("pipeline board", UiAction::OpenPipelineBoard),
        ("shares", UiAction::OpenShares),
        ("settings", UiAction::OpenSettings),
        ("help", UiAction::OpenHelp),
        ("key bindings", UiAction::OpenKeymap),
    ] {
        let hits = top_hits(query);
        assert_eq!(
            hits.first(),
            Some(&want),
            "{query:?} -> {:?}",
            &hits[..hits.len().min(4)]
        );
    }
}

#[test]
fn enter_on_pull_req_opens_the_pull_request_not_the_queues() {
    let mut a = app();
    act(&mut a, UiAction::OpenPalette);
    for c in "pull req".chars() {
        feed(&mut a, &letter(c));
    }
    feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert!(
        matches!(a.surfaces.overlay, Some(Overlay::PullRequest(_))),
        "{:?}",
        a.surfaces.overlay.as_ref().map(Overlay::kind)
    );
}

// ---- request generations ------------------------------------------------------------------

fn req_of(fx: &[Effect], pick: impl Fn(&NetCmd) -> Option<u64>) -> Option<u64> {
    nets(fx).into_iter().find_map(pick)
}

#[test]
fn a_slow_reply_for_a_file_no_longer_selected_does_not_overwrite_the_current_one() {
    let mut a = diff_app();
    feed(&mut a, &chord(Key::Char('g'), Mods::CTRL));
    // Select b.rs, then a.rs again: two requests, the first is now stale.
    let to_b = feed(&mut a, &chord(Key::Down, Mods::NONE));
    let to_a = feed(&mut a, &chord(Key::Up, Mods::NONE));
    let pick = |c: &NetCmd| match c {
        NetCmd::GitDiffFile { req, .. } | NetCmd::GitDiffFileAgainst { req, .. } => Some(*req),
        _ => None,
    };
    let (old, new) = (req_of(&to_b, pick).unwrap(), req_of(&to_a, pick).unwrap());
    assert_ne!(old, new);
    let body = |path: &str| thegn_proto::control_dto::GitDiffFileBody {
        path: path.into(),
        blob: String::new(),
        total_hunks: 0,
        next_offset: None,
        hunks: Vec::new(),
    };
    a.update(UiEvent::Net(NetEvent::GitDiffFile {
        req: old,
        result: Ok(body("b.rs")),
    }));
    assert!(
        matches!(diff(&a).file, crate::surfaces::diff::FileLoad::Loading),
        "the stale reply for b.rs is dropped"
    );
    a.update(UiEvent::Net(NetEvent::GitDiffFile {
        req: new,
        result: Ok(body("a.rs")),
    }));
    assert!(matches!(
        &diff(&a).file,
        crate::surfaces::diff::FileLoad::Ready(b) if b.path == "a.rs"
    ));
}

#[test]
fn a_superseded_file_list_is_dropped() {
    let mut a = app();
    let first = act(&mut a, UiAction::ShowDiff);
    let old = req_of(&first, |c| match c {
        NetCmd::GitDiffList { req, .. } | NetCmd::GitDiffListAgainst { req, .. } => Some(*req),
        _ => None,
    })
    .unwrap();
    // The surface is opened again (another worktree, a refresh): a new request.
    let second = act(&mut a, UiAction::ShowDiff);
    let new = req_of(&second, |c| match c {
        NetCmd::GitDiffList { req, .. } | NetCmd::GitDiffListAgainst { req, .. } => Some(*req),
        _ => None,
    })
    .unwrap();
    a.update(UiEvent::Net(NetEvent::GitDiffList {
        req: old,
        result: Ok(reply(&["old.rs"])),
    }));
    assert!(diff(&a).files.is_empty(), "the old list is not shown");
    a.update(UiEvent::Net(NetEvent::GitDiffList {
        req: new,
        result: Ok(reply(&["new.rs"])),
    }));
    assert_eq!(diff(&a).files[0].path, "new.rs");
}

#[test]
fn a_review_reply_for_a_surface_that_was_replaced_is_dropped() {
    let mut a = app();
    let first = act(&mut a, UiAction::OpenPr);
    let old = req_of(&first, |c| match c {
        NetCmd::ReviewFetch { req, .. } => Some(*req),
        _ => None,
    })
    .unwrap();
    act(&mut a, UiAction::OpenCi);
    a.update(UiEvent::Net(NetEvent::ReviewData {
        req: old,
        surface: crate::net::ReviewSurface::PullRequest,
        result: Ok(serde_json::json!({"pr": {"prs": []}})),
    }));
    let Some(Overlay::Checks(s)) = a.surfaces.overlay.as_ref() else {
        panic!("checks")
    };
    assert!(
        s.unavailable.is_none(),
        "nothing from the replaced request landed"
    );
}

#[test]
fn a_failed_pull_request_read_does_not_keep_the_previous_worktrees_pull_request() {
    let mut a = app();
    let fx = act(&mut a, UiAction::OpenPr);
    let req = req_of(&fx, |c| match c {
        NetCmd::ReviewFetch { req, .. } => Some(*req),
        _ => None,
    })
    .unwrap();
    let pr = demo::review::snapshot().pull_request.expect("demo PR");
    a.update(UiEvent::Net(NetEvent::ReviewData {
        req,
        surface: crate::net::ReviewSurface::PullRequest,
        result: Ok(serde_json::json!({"pr": pr})),
    }));
    let Some(Overlay::PullRequest(s)) = a.surfaces.overlay.as_ref() else {
        panic!("pr")
    };
    assert!(s.pull_request.is_some());
    a.update(UiEvent::Net(NetEvent::ReviewData {
        req,
        surface: crate::net::ReviewSurface::PullRequest,
        result: Err("gh: not logged in".into()),
    }));
    let Some(Overlay::PullRequest(s)) = a.surfaces.overlay.as_ref() else {
        panic!("pr")
    };
    assert!(
        s.pull_request.is_none(),
        "no stale 'Open in browser' link survives an error"
    );
    assert!(s.unavailable.is_some());
}

#[test]
fn an_old_mutations_answer_is_reported_but_does_not_free_the_controls() {
    let mut a = app();
    let fx = act(&mut a, UiAction::GitFetch);
    let current = req_of(&fx, |c| match c {
        NetCmd::GitSync { req, .. } => Some(*req),
        _ => None,
    })
    .unwrap();
    a.update(UiEvent::Net(NetEvent::GitResult {
        req: current + 100,
        operation: "fetch".into(),
        result: Err("an older, abandoned call".into()),
    }));
    assert!(
        a.surfaces.git_busy.is_some(),
        "the one in flight still holds the controls"
    );
    a.update(UiEvent::Net(NetEvent::GitResult {
        req: current,
        operation: "fetch".into(),
        result: Ok("fetched".into()),
    }));
    assert!(a.surfaces.git_busy.is_none());
}

// ---- stale data -------------------------------------------------------------------------

fn git_panel(worktree: &str, files: &[(&str, &str)]) -> crate::net::PanelData {
    use crate::net::{GitFile, PanelData, PanelErr, PanelErrKind};
    PanelData {
        index_tree: Some("index-tree-test".into()),
        git: Ok(files
            .iter()
            .map(|(code, path)| GitFile {
                code: (*code).into(),
                path: (*path).into(),
                blob: format!("blob-{path}"),
            })
            .collect()),
        pr: Err(PanelErr {
            kind: PanelErrKind::None,
            detail: worktree.into(),
        }),
        ci: Ok(Vec::new()),
    }
}

fn feed_panel(
    a: &mut App,
    stale: Option<bool>,
    since: Option<u64>,
    rev: u64,
    files: &[(&str, &str)],
) {
    let wt = a.panel_worktree().expect("a selected worktree");
    a.update(UiEvent::Net(NetEvent::View {
        topic: crate::net::Topic::Panel {
            worktree: wt.clone(),
            section: crate::net::PanelSection::Whole,
        },
        epoch: 1,
        rev,
        stale,
        stale_since_ms: since,
        body: crate::net::ViewBody::Panel(crate::net::PanelPart::Whole(git_panel(&wt, files))),
    }));
}

#[test]
fn a_stale_panel_is_shown_marked_and_blocks_git_writes_until_a_live_frame_arrives() {
    let mut a = app();
    a.set_fixed_wall_ms(Some(1_000_000));
    let wt = a.panel_worktree().unwrap();
    feed_panel(
        &mut a,
        Some(true),
        Some(1_000_000 - 7 * 60_000),
        1,
        &[("M ", "a.rs")],
    );
    assert_eq!(
        a.panel_stale(&wt).map(|s| s.since_ms),
        Some(Some(1_000_000 - 420_000))
    );
    assert!(
        matches!(a.panel.get(&wt), Some(PanelState::Ready(_))),
        "stale data is shown, not hidden"
    );
    for action in [UiAction::GitPush, UiAction::GitPull] {
        let fx = act(&mut a, action.clone());
        assert!(nets(&fx).is_empty() && a.dialog.is_none(), "{action:?}");
        assert!(said(&a, "stale"), "{action:?}: the refusal says why");
    }
    assert_eq!(
        mutating(&act(&mut a, UiAction::GitFetch)),
        1,
        "a fetch reads"
    );
    // The live frame lifts it.
    a.update(UiEvent::Net(NetEvent::GitResult {
        req: 0,
        operation: "fetch".into(),
        result: Ok("fetched".into()),
    }));
    feed_panel(&mut a, Some(false), None, 2, &[("M ", "a.rs")]);
    assert!(a.panel_stale(&wt).is_none());
    act(&mut a, UiAction::GitPush);
    assert!(a.dialog.is_some(), "live again: the confirmation opens");
}

#[test]
fn losing_the_connection_marks_what_is_held_stale_and_a_live_frame_clears_it() {
    let mut a = app();
    let wt = a.panel_worktree().unwrap();
    feed_panel(&mut a, Some(false), None, 1, &[]);
    assert!(a.panel_stale(&wt).is_none());
    a.update(UiEvent::Net(NetEvent::Conn(
        crate::net::ConnState::Reconnecting("connection reset".into()),
    )));
    assert!(
        a.panel_stale(&wt).is_some(),
        "held across the outage, so marked"
    );
    assert!(a.git_stale(&wt).is_some());
    feed_panel(&mut a, None, None, 2, &[]);
    assert!(
        a.panel_stale(&wt).is_none(),
        "the next live frame lifts the mark"
    );
}

#[test]
fn a_commit_needs_a_staged_set_the_panel_showed_and_refuses_an_empty_one() {
    let mut a = app();
    feed_panel(
        &mut a,
        Some(false),
        None,
        1,
        &[
            ("M ", "a.rs"),
            (" M", "b.rs"),
            ("??", "c.rs"),
            ("A ", "d.rs"),
        ],
    );
    let wt = a.panel_worktree().unwrap();
    assert_eq!(
        a.staged_for(&wt),
        Some(vec!["a.rs".to_string(), "d.rs".to_string()])
    );
    act(&mut a, UiAction::ShowDiff);
    for c in "fix: x".chars() {
        feed(&mut a, &letter(c));
    }
    let fx = feed(&mut a, &chord(Key::Enter, Mods::CTRL));
    assert_eq!(mutating(&fx), 1, "a non-empty staged set commits");
    assert!(nets(&fx).iter().any(|cmd| matches!(cmd, NetCmd::GitCommit { expected_index_tree: Some(tree), .. } if tree == "index-tree-test")), "the commit is guarded by the panel's index tree");

    // Nothing staged: refused, with the reason.
    let mut b = app();
    feed_panel(&mut b, Some(false), None, 1, &[(" M", "b.rs")]);
    act(&mut b, UiAction::ShowDiff);
    for c in "fix: y".chars() {
        feed(&mut b, &letter(c));
    }
    let fx = feed(&mut b, &chord(Key::Enter, Mods::CTRL));
    assert_eq!(mutating(&fx), 0);
    assert!(said(&b, "nothing is staged"), "the refusal says why");

    let mut unknown = app();
    act(&mut unknown, UiAction::ShowDiff);
    for c in "fix: z".chars() {
        feed(&mut unknown, &letter(c));
    }
    let fx = feed(&mut unknown, &chord(Key::Enter, Mods::CTRL));
    assert_eq!(mutating(&fx), 0, "an unknown index is never committed");
    assert!(said(&unknown, "staged set unavailable"));
}

#[test]
fn a_window_too_small_for_the_editor_gives_the_keyboard_to_the_diff() {
    let mut a = diff_app();
    // The browser test's awkward small window: 360 x 247 logical.
    a.update(UiEvent::ScaleFactor(2.65));
    a.update(UiEvent::Resized {
        width: 955,
        height: 654,
    });
    let g = a.surface_geom().expect("the diff box");
    assert!(
        crate::surfaces::geom::diff_areas(g.body, a.scale)
            .editor
            .is_empty(),
        "premise: no room for the editor at this size"
    );
    assert_eq!(
        diff(&a).focus,
        DiffFocus::Editor,
        "the state still says editor"
    );
    assert!(
        !a.diff_editor_focused(),
        "but nothing is there to type into"
    );
    let fx = feed(&mut a, &chord(Key::Down, Mods::NONE));
    assert_eq!(diff(&a).selected, 1, "Down walks the files");
    assert!(
        nets(&fx)
            .iter()
            .any(|c| matches!(c, NetCmd::GitDiffFile { path, .. } | NetCmd::GitDiffFileAgainst { path, .. } if path == "b.rs"))
    );
    feed(&mut a, &letter('x'));
    assert_eq!(
        diff(&a).message.text(),
        "",
        "typing does not vanish into a hidden editor"
    );
}

#[test]
fn global_search_discards_a_reply_after_the_query_changes() {
    let mut a = app();
    act(&mut a, UiAction::SearchFiles);
    for c in "main".chars() {
        feed(&mut a, &letter(c));
    }
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    let (old_generation, request) = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::SearchQuery { body, generation } => Some((*generation, body.clone())),
            _ => None,
        })
        .expect("Enter sends one global search request");
    assert_eq!(request.query, "main");
    assert!(!request.all_worktrees);
    assert!(request.worktree.is_some());
    assert_eq!(request.limit, 100);
    feed(&mut a, &letter('s'));
    let new_generation = match a.surfaces.overlay.as_ref() {
        Some(Overlay::Search(state)) => state.generation,
        _ => panic!("search stays open"),
    };
    assert!(new_generation > old_generation);
    a.update(UiEvent::Net(NetEvent::SearchQueryResult {
        generation: old_generation,
        result: Ok(SearchQueryReply {
            results: vec![SearchResultRow {
                path: "old.rs".into(),
                line: 1,
                column: 1,
                preview: "main".into(),
                replacement: None,
                worktree: "/demo/alpha".into(),
            }],
            offset: 0,
            truncated: false,
        }),
    }));
    let Some(Overlay::Search(state)) = a.surfaces.overlay.as_ref() else {
        panic!("search remains open")
    };
    assert!(
        state.results.is_empty(),
        "old query cannot repaint newer input"
    );
}

#[test]
fn launch_menu_filters_opens_session_and_closes_in_demo_mode() {
    let mut a = app();
    act(&mut a, UiAction::FocusSidebar);
    a.update(UiEvent::Net(NetEvent::LaunchFeature(true)));
    let fx = act(&mut a, UiAction::LaunchMenu);
    let generation = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::LaunchCatalog { generation } => Some(*generation),
            _ => None,
        })
        .expect("picker asks for catalog");
    a.update(UiEvent::Net(NetEvent::LaunchCatalogResult {
        generation,
        result: Ok(thegn_proto::control_dto::LaunchCatalogReply {
            entries: vec![
                thegn_proto::control_dto::LaunchCatalogEntry {
                    id: "agent:claude".into(),
                    label: "Claude".into(),
                    kind: "agent".into(),
                    description: "Interactive coding agent".into(),
                    launchable: true,
                },
                thegn_proto::control_dto::LaunchCatalogEntry {
                    id: "shell".into(),
                    label: "Shell".into(),
                    kind: "shell".into(),
                    description: "Interactive command line".into(),
                    launchable: true,
                },
            ],
        }),
    }));
    for c in "claude".chars() {
        feed(&mut a, &letter(c));
    }
    assert_eq!(
        match a.surfaces.overlay.as_ref() {
            Some(Overlay::Launch(s)) => s.filtered().len(),
            _ => 0,
        },
        1
    );
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    let (open_generation, body) = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::LaunchOpen { body, generation } => Some((*generation, body.clone())),
            _ => None,
        })
        .expect("Enter opens the filtered catalog id");
    assert_eq!(body.id, "agent:claude");
    assert!(body.worktree.starts_with('/'));
    let session = |id: &str| thegn_proto::control_dto::SessionInfo {
        id: id.into(),
        worktree: Some(body.worktree.clone()),
        program: "claude".into(),
        rows: 24,
        cols: 80,
        ..Default::default()
    };
    let launched = vec![session("demo-launched"), session("demo-launched-2")];
    let mut roster = demo::sessions();
    roster.extend(launched.iter().map(crate::live::session_from_wire));
    a.update(UiEvent::Net(NetEvent::sessions(roster)));
    let fx = a.update(UiEvent::Net(NetEvent::LaunchOpenResult {
        generation: open_generation,
        result: Ok(thegn_proto::control_dto::LaunchOpenReply {
            sessions: launched.clone(),
            split: false,
        }),
    }));
    assert!(
        a.surfaces.overlay.is_none(),
        "successful launch closes the picker"
    );
    assert_eq!(
        a.tabs.len(),
        2,
        "a tab reply creates one tab per returned session"
    );
    let mut attached: Vec<_> = nets(&fx)
        .iter()
        .filter_map(|cmd| match cmd {
            NetCmd::Attach {
                pane,
                session,
                interactive,
                ..
            } => Some((*pane, session.clone(), *interactive)),
            _ => None,
        })
        .collect();
    attached.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        attached.iter().map(|a| a.1.as_str()).collect::<Vec<_>>(),
        ["demo-launched", "demo-launched-2"]
    );
    assert!(
        attached.iter().all(|a| a.2),
        "new reply sessions attach interactively"
    );
    for (pane, session, _) in attached {
        assert_eq!(
            a.session_model()
                .pane(pane)
                .and_then(|(_, tab)| tab.panes.get(&pane))
                .and_then(|slot| slot.session.as_deref()),
            Some(session.as_str()),
            "reply id belongs to its own pane"
        );
        let info = launched.iter().find(|info| info.id == session).unwrap();
        assert_eq!(
            a.panes[&pane].label,
            crate::model::session_label(&crate::live::session_from_wire(info))
        );
    }
}

#[test]
fn launch_reply_for_an_observed_id_does_not_make_its_pane_interactive() {
    let mut a = app();
    let existing = "top-a1b2";
    act(&mut a, UiAction::AttachSession(existing.into()));
    let pane_before = a.tabs[a.active].focus;
    assert!(!a.panes[&pane_before].interactive);
    act(&mut a, UiAction::FocusSidebar);
    a.update(UiEvent::Net(NetEvent::LaunchFeature(true)));
    let fx = act(&mut a, UiAction::LaunchMenu);
    let generation = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::LaunchCatalog { generation } => Some(*generation),
            _ => None,
        })
        .unwrap();
    a.update(UiEvent::Net(NetEvent::LaunchCatalogResult {
        generation,
        result: Ok(thegn_proto::control_dto::LaunchCatalogReply {
            entries: vec![thegn_proto::control_dto::LaunchCatalogEntry {
                id: "tool:lazygit".into(),
                label: "Lazygit".into(),
                kind: "tool".into(),
                description: "Git terminal interface".into(),
                launchable: true,
            }],
        }),
    }));
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    let generation = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::LaunchOpen { generation, .. } => Some(*generation),
            _ => None,
        })
        .unwrap();
    let observed = demo::sessions()
        .into_iter()
        .find(|s| s.id == existing)
        .unwrap();
    let observed = thegn_proto::control_dto::SessionInfo {
        id: observed.id,
        worktree: observed.worktree,
        program: observed.program,
        cwd: observed.cwd,
        rows: observed.rows,
        cols: observed.cols,
        ..Default::default()
    };
    let fx = a.update(UiEvent::Net(NetEvent::LaunchOpenResult {
        generation,
        result: Ok(thegn_proto::control_dto::LaunchOpenReply {
            sessions: vec![observed],
            split: false,
        }),
    }));
    assert!(
        !a.panes[&pane_before].interactive,
        "launch must not change an observed pane's mode"
    );
    assert!(
        !nets(&fx)
            .iter()
            .any(|cmd| matches!(cmd, NetCmd::Attach { session, .. } if session == existing)),
        "an id a pane already shows is never attached again (the model refuses it), let alone interactively: {fx:?}"
    );
    assert_eq!(a.tabs.len(), 1, "no second tab for the same session");
    assert_eq!(
        a.tabs[a.active].focus, pane_before,
        "the pane that already shows it is brought forward"
    );
    assert!(!a.panes[&pane_before].interactive);
}

#[test]
fn launching_lazygit_beside_an_observed_btop_makes_a_new_lazygit_tab_and_leaves_btop_alone() {
    // The browser-found bug: "Lazygit" attached the existing btop session
    // interactively. A launch yields a NEW session, labelled for what was asked
    // for, in its own tab; the observed one is untouched.
    let mut a = app();
    let btop = "top-a1b2";
    act(&mut a, UiAction::AttachSession(btop.into()));
    let btop_pane = a.tabs[a.active].focus;
    assert!(!a.panes[&btop_pane].interactive, "btop is observed");
    act(&mut a, UiAction::FocusSidebar);
    a.update(UiEvent::Net(NetEvent::LaunchFeature(true)));
    let fx = act(&mut a, UiAction::LaunchMenu);
    let generation = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::LaunchCatalog { generation } => Some(*generation),
            _ => None,
        })
        .unwrap();
    a.update(UiEvent::Net(NetEvent::LaunchCatalogResult {
        generation,
        result: Ok(thegn_proto::control_dto::LaunchCatalogReply {
            entries: vec![thegn_proto::control_dto::LaunchCatalogEntry {
                id: "tool:lazygit".into(),
                label: "Lazygit".into(),
                kind: "tool".into(),
                description: "Git terminal interface".into(),
                launchable: true,
            }],
        }),
    }));
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    let (generation, requested) = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::LaunchOpen { generation, body } => Some((*generation, body.id.clone())),
            _ => None,
        })
        .expect("Enter asks the daemon to launch the entry");
    assert_eq!(requested, "tool:lazygit");
    // The daemon's reply names a session the roster has not listed yet.
    let launched = thegn_proto::control_dto::SessionInfo {
        id: "launch-lazygit-0001".into(),
        worktree: a.panel_worktree(),
        program: "lazygit".into(),
        rows: 40,
        cols: 100,
        ..Default::default()
    };
    let fx = a.update(UiEvent::Net(NetEvent::LaunchOpenResult {
        generation,
        result: Ok(thegn_proto::control_dto::LaunchOpenReply {
            sessions: vec![launched.clone()],
            split: false,
        }),
    }));
    assert_eq!(a.tabs.len(), 2, "its own tab");
    let new_pane = a.tabs[a.active].focus;
    assert_ne!(new_pane, btop_pane);
    assert_eq!(
        a.panes[&new_pane].session.as_deref(),
        Some("launch-lazygit-0001")
    );
    assert!(
        a.panes[&new_pane].interactive,
        "the session the user launched is theirs to type into"
    );
    assert_eq!(
        a.panes[&new_pane].label,
        crate::model::session_label(&crate::live::session_from_wire(&launched)),
        "labelled for what was launched"
    );
    assert!(
        a.panes[&new_pane].label.starts_with("lazygit"),
        "{:?}",
        a.panes[&new_pane].label
    );
    assert_eq!(
        a.panes[&btop_pane].session.as_deref(),
        Some(btop),
        "btop keeps its own session"
    );
    assert!(!a.panes[&btop_pane].interactive, "and stays an observer");
    let attaches: Vec<(String, bool)> = nets(&fx)
        .iter()
        .filter_map(|c| match c {
            NetCmd::Attach {
                session,
                interactive,
                ..
            } => Some((session.clone(), *interactive)),
            _ => None,
        })
        .collect();
    assert_eq!(
        attaches,
        [("launch-lazygit-0001".to_string(), true)],
        "exactly one attach, of the new id"
    );
}

#[test]
fn launch_split_reply_places_sessions_in_one_split_tab() {
    let mut a = app();
    act(&mut a, UiAction::FocusSidebar);
    a.update(UiEvent::Net(NetEvent::LaunchFeature(true)));
    let fx = act(&mut a, UiAction::LaunchMenu);
    let generation = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::LaunchCatalog { generation } => Some(*generation),
            _ => None,
        })
        .unwrap();
    a.update(UiEvent::Net(NetEvent::LaunchCatalogResult {
        generation,
        result: Ok(thegn_proto::control_dto::LaunchCatalogReply {
            entries: vec![thegn_proto::control_dto::LaunchCatalogEntry {
                id: "preset:review".into(),
                label: "Review".into(),
                kind: "preset".into(),
                description: "two panes".into(),
                launchable: true,
            }],
        }),
    }));
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    let generation = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::LaunchOpen { generation, .. } => Some(*generation),
            _ => None,
        })
        .unwrap();
    let session = |id: &str| thegn_proto::control_dto::SessionInfo {
        id: id.into(),
        worktree: Some("/demo/worktree".into()),
        program: "demo".into(),
        ..Default::default()
    };
    let fx = a.update(UiEvent::Net(NetEvent::LaunchOpenResult {
        generation,
        result: Ok(thegn_proto::control_dto::LaunchOpenReply {
            sessions: vec![session("split-a"), session("split-b")],
            split: true,
        }),
    }));
    assert_eq!(a.tabs.len(), 1);
    assert_eq!(
        a.tabs[0].tree.pane_ids().len(),
        2,
        "split reply uses one tab with both sessions"
    );
    let panes = a.tabs[0].tree.pane_ids();
    assert_ne!(
        panes[0], panes[1],
        "each returned session gets a unique pane id"
    );
    let mut pane_sessions: Vec<_> = panes
        .iter()
        .map(|pane| {
            a.session_model()
                .pane(*pane)
                .and_then(|(_, tab)| tab.panes.get(pane))
                .and_then(|slot| slot.session.clone())
                .unwrap()
        })
        .collect();
    pane_sessions.sort();
    assert_eq!(pane_sessions, ["split-a", "split-b"]);
    let mut attached: Vec<_> = nets(&fx)
        .iter()
        .filter_map(|cmd| match cmd {
            NetCmd::Attach { pane, session, .. } => Some((*pane, session.clone())),
            _ => None,
        })
        .collect();
    attached.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(attached.len(), 2);
    assert_ne!(
        attached[0].0, attached[1].0,
        "no pane id reuse in the attach effects"
    );
    assert_eq!(
        attached
            .iter()
            .map(|(_, session)| session.as_str())
            .collect::<Vec<_>>(),
        ["split-a", "split-b"]
    );
    for (pane, session) in attached {
        assert_eq!(
            a.session_model()
                .pane(pane)
                .and_then(|(_, tab)| tab.panes.get(&pane))
                .and_then(|slot| slot.session.as_deref()),
            Some(session.as_str())
        );
    }
}

#[test]
fn launch_refusals_keep_the_picker_open_and_explain_scope_and_topic() {
    let mut a = app();
    act(&mut a, UiAction::FocusSidebar);
    a.update(UiEvent::Net(NetEvent::LaunchFeature(true)));
    let fx = act(&mut a, UiAction::LaunchMenu);
    let generation = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::LaunchCatalog { generation } => Some(*generation),
            _ => None,
        })
        .unwrap();
    a.update(UiEvent::Net(NetEvent::LaunchCatalogResult {
        generation,
        result: Err(MutationError {
            code: Some("forbidden_topic".into()),
            message: "launch denied".into(),
        }),
    }));
    assert!(match a.surfaces.overlay.as_ref() {
        Some(Overlay::Launch(s)) => s
            .error
            .as_deref()
            .is_some_and(|e| e.contains("--allow-topic launch")),
        _ => false,
    });

    let fx = act(&mut a, UiAction::LaunchMenu);
    let generation = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::LaunchCatalog { generation } => Some(*generation),
            _ => None,
        })
        .unwrap();
    a.update(UiEvent::Net(NetEvent::LaunchCatalogResult {
        generation,
        result: Ok(thegn_proto::control_dto::LaunchCatalogReply {
            entries: vec![thegn_proto::control_dto::LaunchCatalogEntry {
                id: "tool:nope".into(),
                label: "Unavailable".into(),
                kind: "tool".into(),
                description: "Disabled by daemon".into(),
                launchable: false,
            }],
        }),
    }));
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert!(
        !nets(&fx)
            .iter()
            .any(|cmd| matches!(cmd, NetCmd::LaunchOpen { .. })),
        "daemon-disabled entries never issue exec requests"
    );
    if let Some(Overlay::Launch(s)) = &mut a.surfaces.overlay {
        s.entries[0].launchable = true;
    }
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    let generation = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::LaunchOpen { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("enabled selection launches");
    a.update(UiEvent::Net(NetEvent::LaunchOpenResult {
        generation,
        result: Err(MutationError {
            code: Some("no_scope".into()),
            message: "missing required scope: exec".into(),
        }),
    }));
    assert!(match a.surfaces.overlay.as_ref() {
        Some(Overlay::Launch(s)) => s.error.as_deref().is_some_and(|e| e.contains("exec scope")),
        _ => false,
    });
}

#[test]
fn launch_feature_absence_is_reported_without_a_catalog_request() {
    let mut a = app();
    let fx = act(&mut a, UiAction::LaunchMenu);
    assert!(
        !nets(&fx)
            .iter()
            .any(|cmd| matches!(cmd, NetCmd::LaunchCatalog { .. }))
    );
    assert!(
        matches!(a.surfaces.overlay.as_ref(), Some(Overlay::Launch(state)) if state.error.as_deref() == Some("not available on this daemon"))
    );
}

#[test]
fn replacement_requires_preview_then_explicit_apply_confirmation() {
    let mut a = app();
    act(&mut a, UiAction::SearchReplaceOpen);
    for c in "main".chars() {
        feed(&mut a, &letter(c));
    }
    feed(&mut a, &chord(Key::Tab, Mods::NONE));
    for c in "start".chars() {
        feed(&mut a, &letter(c));
    }
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    let generation = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::SearchReplace { body, generation } if body.plan_id.is_none() => {
                Some(*generation)
            }
            _ => None,
        })
        .expect("first Enter requests a preview");
    a.update(UiEvent::Net(NetEvent::SearchReplaceResult {
        generation,
        result: Ok(SearchReplaceReply {
            plan_id: "guarded-plan".into(),
            replacements: vec![SearchResultRow {
                path: "src/main.rs".into(),
                line: 1,
                column: 1,
                preview: "main".into(),
                replacement: Some("start".into()),
                worktree: "/demo/alpha".into(),
            }],
            applied: 0,
            files: Vec::new(),
        }),
    }));
    feed(&mut a, &chord(Key::Enter, Mods::NONE));
    let Some(Overlay::Search(state)) = a.surfaces.overlay.as_ref() else {
        panic!("confirmation remains open")
    };
    assert_eq!(state.mode, crate::surfaces::search::Mode::Confirm);
    assert!(!state.confirm_apply, "Cancel is the default");
    // The Enter that asked is still held: it answers nothing, either way.
    let confirming = |a: &App| match a.surfaces.overlay.as_ref() {
        Some(Overlay::Search(s)) => s.mode == crate::surfaces::search::Mode::Confirm,
        _ => false,
    };
    let fx = a.update(UiEvent::KeyRepeat(chord(Key::Enter, Mods::NONE)));
    assert!(nets(&fx).is_empty() && confirming(&a), "{fx:?}");
    // Nor does a held Escape withdraw it; a fresh one does.
    a.update(UiEvent::KeyRepeat(chord(Key::Escape, Mods::NONE)));
    assert!(confirming(&a));
    feed(&mut a, &chord(Key::Escape, Mods::NONE));
    assert!(!confirming(&a));
    feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert!(confirming(&a));
    feed(&mut a, &chord(Key::Right, Mods::NONE));
    let fx = a.update(UiEvent::KeyRepeat(chord(Key::Enter, Mods::NONE)));
    assert!(nets(&fx).is_empty() && confirming(&a), "{fx:?}");
    let fx = feed(&mut a, &chord(Key::Enter, Mods::NONE));
    assert!(nets(&fx).iter().any(|cmd| matches!(cmd, NetCmd::SearchReplace { body, .. } if body.plan_id.as_deref() == Some("guarded-plan"))));
}

mod index_tests;
