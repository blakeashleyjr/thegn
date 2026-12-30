//! The surfaces through the app's front door: opening and closing, who owns
//! the keyboard, a setting applied live and saved, notices and connection
//! changes becoming toasts, and the widget topics reaching the status bar.

use std::time::Duration;

use thegn_term::input::{Key, Mods};

use super::*;
use crate::app::UiEvent;
use crate::demo;
use crate::net::facts::{Health, MetricTarget, MetricsFacts};
use crate::net::{DaemonFeatures, NetEvent, Topic, ViewBody};
use crate::surfaces::toast::Level;

fn app() -> App {
    let mut a = App::new(Theme::default(), true);
    a.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
    a.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
    a.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
    a.take_damage();
    a
}

fn act(a: &mut App, action: UiAction) -> Vec<Effect> {
    a.update(UiEvent::Action(action))
}

fn key(a: &mut App, k: Key, mods: Mods) -> Vec<Effect> {
    let text = match k {
        Key::Char(c) if mods == Mods::NONE => Some(c.to_string()),
        _ => None,
    };
    a.update(UiEvent::Key(KeyInput {
        key: Some(k),
        text,
        mods,
    }))
}

fn held(a: &mut App, k: Key) -> Vec<Effect> {
    a.update(UiEvent::KeyRepeat(KeyInput {
        key: Some(k),
        text: None,
        mods: Mods::NONE,
    }))
}

fn nets(fx: &[Effect]) -> Vec<&NetCmd> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Net(c) => Some(c),
            _ => None,
        })
        .collect()
}

fn kind(a: &App) -> Option<Kind> {
    a.overlay().map(Overlay::kind)
}

fn persisted(fx: &[Effect]) -> Vec<&crate::shell::ClientConfig> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::PersistConfig { cfg, .. } | Effect::PersistSetupProgress(cfg) => Some(&**cfg),
            _ => None,
        })
        .collect()
}

fn inputs(fx: &[Effect]) -> usize {
    fx.iter()
        .filter(|e| matches!(e, Effect::Net(NetCmd::Input { .. })))
        .count()
}

#[test]
fn native_connections_display_the_exact_verified_account_and_result() {
    let mut a = app();
    let fx = act(&mut a, UiAction::SwitchAccount);
    let (worktree, req) = nets(&fx)
        .iter()
        .find_map(|cmd| match cmd {
            NetCmd::BindingsList { worktree, req } => Some((worktree.clone(), *req)),
            _ => None,
        })
        .expect("opening Connections requests account bindings");
    let mut reply = demo::bindings::snapshot(worktree);
    reply.verification = Some(thegn_proto::control_dto::AccountVerification {
        provider: "linear".into(),
        account: "work-linear".into(),
        client: "linear".into(),
        checked_at_ms: 1_700_000_000_000,
        status: thegn_proto::control_dto::AccountVerificationStatus::PermissionDenied,
    });
    a.update(UiEvent::Net(NetEvent::BindingsList {
        req,
        result: Ok(reply),
    }));
    let Some(Overlay::Bindings(state)) = a.overlay() else {
        panic!("Connections overlay remains open after its reply")
    };
    let detail = state.verification_detail(1_700_000_001_000).unwrap().0;
    assert!(
        detail.contains("linear account work-linear via linear"),
        "{detail}"
    );
    assert!(detail.contains("permission denied"), "{detail}");
}

fn connection_acts(fx: &[Effect]) -> Vec<crate::net::ConnectionActionReq> {
    nets(fx)
        .into_iter()
        .filter_map(|cmd| match cmd {
            NetCmd::ConnectionAct { body, .. } => Some(body.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_held_enter_does_not_confirm_an_access_control() {
    let mut a = app();
    let fx = act(&mut a, UiAction::SwitchAccount);
    let (worktree, req) = nets(&fx)
        .iter()
        .find_map(|cmd| match cmd {
            NetCmd::BindingsList { worktree, req } => Some((worktree.clone(), *req)),
            _ => None,
        })
        .expect("opening Connections requests account bindings");
    a.update(UiEvent::Net(NetEvent::BindingsList {
        req,
        result: Ok(demo::bindings::snapshot(worktree)),
    }));
    key(&mut a, Key::Tab, Mods::NONE);
    let asking = |a: &App| matches!(a.overlay(), Some(Overlay::Bindings(s)) if s.confirm.is_some());

    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert!(connection_acts(&fx).is_empty(), "{fx:?}");
    assert!(asking(&a));

    // Still held: the question neither applies nor goes away.
    for _ in 0..3 {
        let fx = held(&mut a, Key::Enter);
        assert!(connection_acts(&fx).is_empty(), "{fx:?}");
        assert!(asking(&a));
    }

    // A held Escape does not withdraw it either; a fresh one does.
    held(&mut a, Key::Escape);
    assert!(asking(&a));
    key(&mut a, Key::Escape, Mods::NONE);
    assert!(matches!(a.overlay(), Some(Overlay::Bindings(_))));
    assert!(!asking(&a));

    // Asked again, then pressed again: applied once.
    key(&mut a, Key::Enter, Mods::NONE);
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert_eq!(connection_acts(&fx).len(), 1, "{fx:?}");
}

#[test]
fn a_held_enter_does_not_press_a_dialog_button() {
    let mut a = app();
    act(&mut a, UiAction::GitPush);
    key(&mut a, Key::Right, Mods::NONE);
    let dialog = a.dialog.as_ref().expect("confirmation dialog");
    assert_eq!(dialog.focus, super::super::dialog::Focus::Button(1));

    let fx = held(&mut a, Key::Enter);
    assert!(nets(&fx).is_empty(), "{fx:?}");
    assert!(a.dialog.is_some(), "the question is still open");

    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert!(!nets(&fx).is_empty(), "a fresh press answers it");
}

#[test]
fn a_held_escape_does_not_cancel_a_dialog() {
    let mut a = app();
    act(&mut a, UiAction::GitPush);
    assert!(a.dialog.is_some());

    held(&mut a, Key::Escape);
    assert!(a.dialog.is_some(), "the question is still open");

    let fx = key(&mut a, Key::Escape, Mods::NONE);
    assert!(a.dialog.is_none(), "a fresh press cancels it");
    assert!(nets(&fx).is_empty(), "{fx:?}");
}

#[test]
fn an_account_access_control_shows_identity_and_scope_before_it_is_sent() {
    use thegn_proto::control_dto::ConnectionAction;
    let mut a = app();
    let fx = act(&mut a, UiAction::SwitchAccount);
    let (worktree, req) = nets(&fx)
        .iter()
        .find_map(|cmd| match cmd {
            NetCmd::BindingsList { worktree, req } => Some((worktree.clone(), *req)),
            _ => None,
        })
        .expect("opening Connections requests account bindings");
    a.update(UiEvent::Net(NetEvent::BindingsList {
        req,
        result: Ok(demo::bindings::snapshot(worktree.clone())),
    }));
    key(&mut a, Key::Tab, Mods::NONE);
    let overlay = |a: &App| match a.overlay() {
        Some(Overlay::Bindings(state)) => (**state).clone(),
        _ => panic!("the picker stays open"),
    };
    let state = overlay(&a);
    assert_eq!(
        state.mode,
        Some(crate::surfaces::bindings::PickerMode::Connections)
    );
    let chosen = state
        .selected_choice()
        .and_then(|c| c.connection)
        .expect("the selection starts on a usable control");
    assert_eq!(chosen.action, ConnectionAction::Disconnect);
    assert_eq!(
        (chosen.provider.as_str(), chosen.account.as_str()),
        ("claude", "work")
    );

    // The first Enter sends nothing: it shows who and what.
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert!(connection_acts(&fx).is_empty(), "{fx:?}");
    let shown = overlay(&a).confirmation_detail().unwrap();
    assert!(shown.contains("claude / work via claude"), "{shown}");
    assert!(shown.contains("credential home [agent:login]"), "{shown}");

    // Esc withdraws the confirmation and keeps the controls open.
    key(&mut a, Key::Escape, Mods::NONE);
    let state = overlay(&a);
    assert_eq!(state.confirm, None);
    assert_eq!(
        state.mode,
        Some(crate::surfaces::bindings::PickerMode::Connections)
    );
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert!(connection_acts(&fx).is_empty(), "a new first Enter: {fx:?}");

    // The second Enter sends exactly the target that was shown.
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert_eq!(
        connection_acts(&fx).as_slice(),
        std::slice::from_ref(&chosen)
    );
    let act_req = nets(&fx)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::ConnectionAct { req, .. } => Some(*req),
            _ => None,
        })
        .unwrap();
    assert!(overlay(&a).busy);

    // A refusal is explained in place; the listing is not guessed at.
    a.update(UiEvent::Net(NetEvent::ConnectionAct {
        req: act_req,
        result: Err("configured owner denied the action".into()),
    }));
    let state = overlay(&a);
    assert!(!state.busy);
    assert!(
        state
            .error
            .as_deref()
            .is_some_and(|e| e.contains("denied the action")),
        "{:?}",
        state.error
    );

    // An unsupported control cannot be chosen, and says why.
    let unsupported = state
        .choices()
        .into_iter()
        .find(|c| c.disabled_reason.is_some())
        .unwrap();
    assert!(unsupported.detail().0.starts_with("Not available: "));
}

#[test]
fn each_surface_opens_from_its_action_toggles_closed_and_only_one_is_open() {
    let mut a = app();
    for (action, want) in [
        (UiAction::OpenHelp, Kind::Help),
        (UiAction::OpenSettings, Kind::Settings),
        (UiAction::OpenKeymap, Kind::Keymap),
        (UiAction::OpenInbox, Kind::Inbox),
        (UiAction::OpenUsage, Kind::Usage),
        (UiAction::OpenMonitor, Kind::Monitor),
        (UiAction::OpenPipelineBoard, Kind::Pipeline),
        (UiAction::OpenShares, Kind::Shares),
        (UiAction::OpenPluginGallery, Kind::Gallery),
        (UiAction::OpenCalendar, Kind::Calendar),
        (UiAction::SetupWizard, Kind::SetupWizard),
    ] {
        act(&mut a, action.clone());
        assert_eq!(kind(&a), Some(want), "{action:?}");
        assert!(
            a.overlays().layers,
            "an open surface is a boxed layer: the next frame is full"
        );
        act(&mut a, action);
        assert_eq!(kind(&a), None, "the same action closes it");
    }
    // Opening another replaces the one on screen.
    act(&mut a, UiAction::OpenHelp);
    act(&mut a, UiAction::OpenKeymap);
    assert_eq!(kind(&a), Some(Kind::Keymap));
    key(&mut a, Key::Escape, Mods::NONE);
    assert_eq!(kind(&a), None, "Esc closes an overlay with no query");
}

#[test]
fn daemon_config_replaces_and_removes_bindings_through_focused_input() {
    let mut a = app();
    assert_eq!(a.focus, Focus::Sidebar, "ordinary chrome focus");
    assert!(a.sidebar_visible);
    key(&mut a, Key::Char('B'), Mods::CTRL | Mods::SHIFT);
    assert!(
        !a.sidebar_visible,
        "the shipped binding dispatches before override"
    );
    let config = |rev, chord: Option<&str>| {
        UiEvent::Net(NetEvent::View {
            topic: Topic::Config,
            epoch: 1,
            rev,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Config(crate::net::ConfigData {
                keybinds: chord
                    .map(|chord| {
                        std::collections::BTreeMap::from([(
                            "toggle-sidebar".to_owned(),
                            chord.to_owned(),
                        )])
                    })
                    .unwrap_or_default(),
                keybind_layers: chord
                    .map(|chord| {
                        vec![std::collections::BTreeMap::from([(
                            "toggle-sidebar".to_owned(),
                            chord.to_owned(),
                        )])]
                    })
                    .unwrap_or_default(),
                worktree_keybind_layers: Default::default(),
                theme: None,
            }),
        })
    };
    let panel_before = a.panel_visible;
    a.set_prefs(crate::shell::ClientConfig {
        keybinds: vec![
            ("toggle-sidebar".into(), "Ctrl Alt l".into()),
            ("toggle-panel".into(), "Ctrl Alt F9".into()),
        ],
        ..Default::default()
    });
    a.update(config(1, Some("Ctrl Alt F9")));
    key(&mut a, Key::F(9), Mods::CTRL | Mods::ALT);
    assert!(
        a.sidebar_visible,
        "daemon binding dispatches with ordinary chrome focus"
    );
    assert_eq!(
        a.panel_visible, panel_before,
        "daemon chord displaces the conflicting local action"
    );
    a.update(config(2, Some("Ctrl Alt F10")));
    key(&mut a, Key::F(9), Mods::CTRL | Mods::ALT);
    assert!(a.sidebar_visible, "the previous daemon chord is retired");
    assert_ne!(
        a.panel_visible, panel_before,
        "the displaced local chord is restored"
    );
    key(&mut a, Key::F(10), Mods::CTRL | Mods::ALT);
    assert!(
        !a.sidebar_visible,
        "the second daemon chord dispatches ToggleSidebar"
    );

    a.update(config(3, None));
    key(&mut a, Key::F(10), Mods::CTRL | Mods::ALT);
    assert!(!a.sidebar_visible, "the removed daemon chord is retired");
    key(&mut a, Key::Char('l'), Mods::CTRL | Mods::ALT);
    assert!(
        a.sidebar_visible,
        "removal restores the local preference fallback"
    );
    key(&mut a, Key::Char('b'), Mods::CTRL | Mods::SHIFT);
    assert!(
        a.sidebar_visible,
        "the shipped chord remains replaced by the local fallback"
    );
}

/// A daemon config body whose theme is a preset with its accent overridden.
fn daemon_theme(rev: u64, theme: Option<(&str, &str)>) -> UiEvent {
    UiEvent::Net(NetEvent::View {
        topic: Topic::Config,
        epoch: 1,
        rev,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Config(crate::net::ConfigData {
            theme: theme.map(|(name, accent)| {
                let mut palette = thegn_proto::theme::preset(name).unwrap();
                thegn_proto::theme::extend_palette(&mut palette);
                palette.accent = accent.into();
                crate::net::DaemonTheme {
                    name: name.into(),
                    palette: Box::new(palette),
                }
            }),
            ..Default::default()
        }),
    })
}

#[test]
fn a_daemon_theme_edit_restyles_the_running_app_without_a_saved_setting() {
    let mut a = app();
    let fx = a.update(daemon_theme(1, Some(("nord", "1;2;3"))));
    let accent = thegn_gfx::Rgba::rgb8(1, 2, 3);
    assert_eq!((a.theme.name.as_str(), a.theme.accent), ("nord", accent));
    assert_eq!(a.theme.bg0, Theme::preset("nord").unwrap().bg0);
    assert!(persisted(&fx).is_empty());
    assert!(a.prefs().theme.is_none());

    // The overrides survive high contrast being switched on and off.
    a.apply_change(Change::HighContrast(true), &mut Vec::new());
    a.apply_change(Change::HighContrast(false), &mut Vec::new());
    assert_eq!(a.theme.accent, accent);

    // A theme cycled to for this run survives a body with the same theme.
    act(&mut a, UiAction::SetTheme("dracula".into()));
    a.update(daemon_theme(2, Some(("nord", "1;2;3"))));
    assert_eq!(a.theme.name, "dracula");
    // A new edit wins, and a daemon with no theme gives the default back.
    a.update(daemon_theme(3, Some(("nord", "4;5;6"))));
    assert_eq!(a.theme.accent, thegn_gfx::Rgba::rgb8(4, 5, 6));
    a.update(daemon_theme(4, None));
    assert_eq!(a.theme, Theme::default());
}

#[test]
fn a_theme_this_seat_chose_outranks_the_daemons() {
    let mut a = app();
    a.update(daemon_theme(1, Some(("nord", "1;2;3"))));
    // Choosing the daemon's preset by name means the built-in one.
    a.apply_change(Change::Theme("nord".into()), &mut Vec::new());
    assert_eq!(a.theme, Theme::preset("nord").unwrap());
    a.update(daemon_theme(2, Some(("dracula", "1;2;3"))));
    assert_eq!(a.theme, Theme::preset("nord").unwrap());

    let mut pinned = app();
    pinned.theme_pinned = true;
    let before = pinned.theme.clone();
    pinned.update(daemon_theme(1, Some(("nord", "1;2;3"))));
    assert_eq!(pinned.theme, before);
}

#[test]
fn a_daemon_theme_arriving_under_a_preview_shows_when_the_preview_ends() {
    let mut a = app();
    act(&mut a, UiAction::OpenSettings);
    key(&mut a, Key::Down, Mods::NONE);
    let preview = a.theme.name.clone();
    assert_ne!(preview, "prism");
    a.update(daemon_theme(1, Some(("nord", "1;2;3"))));
    assert_eq!(a.theme.name, preview, "the preview stays on screen");
    a.close_overlay();
    assert_eq!(a.theme.accent, thegn_gfx::Rgba::rgb8(1, 2, 3));

    act(&mut a, UiAction::ThemeBuilderOpen);
    a.update(daemon_theme(2, Some(("dracula", "4;5;6"))));
    a.close_overlay();
    assert_eq!(
        (a.theme.name.as_str(), a.theme.accent),
        ("dracula", thegn_gfx::Rgba::rgb8(4, 5, 6))
    );

    // The daemon switches to the very theme being previewed: its overrides
    // show at once and stay when the settings close.
    act(&mut a, UiAction::OpenSettings);
    key(&mut a, Key::Up, Mods::NONE);
    assert_eq!(a.theme, Theme::preset("nord").unwrap());
    a.update(daemon_theme(3, Some(("nord", "7;8;9"))));
    assert_eq!(a.theme.accent, thegn_gfx::Rgba::rgb8(7, 8, 9));
    a.close_overlay();
    assert_eq!(
        (a.theme.name.as_str(), a.theme.accent),
        ("nord", thegn_gfx::Rgba::rgb8(7, 8, 9))
    );
}

#[test]
fn daemon_layers_keep_global_precedence_for_equivalent_chords() {
    let mut a = app();
    a.set_prefs(crate::shell::ClientConfig::default());
    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Config,
        epoch: 1,
        rev: 1,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Config(crate::net::ConfigData {
            keybinds: std::collections::BTreeMap::from([
                ("toggle-panel".into(), "Ctrl Alt F9".into()),
                ("toggle-sidebar".into(), "Control Alt F9".into()),
            ]),
            keybind_layers: vec![
                std::collections::BTreeMap::from([("toggle-panel".into(), "Ctrl Alt F9".into())]),
                std::collections::BTreeMap::from([(
                    "toggle-sidebar".into(),
                    "Control Alt F9".into(),
                )]),
            ],
            worktree_keybind_layers: Default::default(),
            theme: None,
        }),
    }));
    let panel_before = a.panel_visible;
    key(&mut a, Key::F(9), Mods::CTRL | Mods::ALT);
    assert!(
        !a.sidebar_visible,
        "the higher-precedence global binding wins"
    );
    assert_eq!(
        a.panel_visible, panel_before,
        "the profile action is displaced"
    );
}

#[test]
fn focused_worktree_switches_workspace_keybind_layers() {
    let mut a = app();
    a.set_prefs(crate::shell::ClientConfig::default());
    let first = a.worktrees[0].clone();
    let second = a.worktrees[1].clone();
    a.explicit_wt = Some(first.path.clone());
    let per_worktree = std::collections::BTreeMap::from([
        (
            first.id,
            vec![std::collections::BTreeMap::from([(
                "toggle-sidebar".into(),
                "Ctrl Alt F9".into(),
            )])],
        ),
        (
            second.id,
            vec![std::collections::BTreeMap::from([(
                "toggle-sidebar".into(),
                "Ctrl Alt F10".into(),
            )])],
        ),
    ]);
    let update = |rev| {
        UiEvent::Net(NetEvent::View {
            topic: Topic::Config,
            epoch: 1,
            rev,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Config(crate::net::ConfigData {
                keybinds: Default::default(),
                keybind_layers: Vec::new(),
                worktree_keybind_layers: per_worktree.clone(),
                theme: None,
            }),
        })
    };
    a.update(update(1));
    key(&mut a, Key::F(9), Mods::CTRL | Mods::ALT);
    assert!(
        !a.sidebar_visible,
        "the focused worktree binding dispatches"
    );

    a.explicit_wt = Some(second.path);
    a.update(UiEvent::Focused(true));
    key(&mut a, Key::F(9), Mods::CTRL | Mods::ALT);
    assert!(
        !a.sidebar_visible,
        "the previous worktree binding is retired"
    );
    key(&mut a, Key::F(10), Mods::CTRL | Mods::ALT);
    assert!(
        a.sidebar_visible,
        "the newly focused worktree binding dispatches"
    );
}

#[test]
fn selected_workspace_config_refresh_is_generation_ordered_for_native_keys() {
    let mut a = app();
    a.set_prefs(crate::shell::ClientConfig::default());
    let first = a.worktrees[0].clone();
    let second = a.worktrees[1].clone();
    // The explicit sidebar selection scopes this config to the first workspace.
    a.explicit_wt = Some(first.path.clone());
    let opened = act(&mut a, UiAction::NewSession);
    let pane = nets(&opened)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::Open { pane, .. } => Some(*pane),
            _ => None,
        })
        .expect("the native app opened an interactive pane");
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane,
        session: "vim-or-emacs".into(),
    }));

    let bind = |chord: &str| {
        std::collections::BTreeMap::from([("toggle-sidebar".to_owned(), chord.to_owned())])
    };
    let inherited = bind("Ctrl Alt F9");
    let event = |rev, first_workspace_chord: &str| {
        UiEvent::Net(NetEvent::View {
            topic: Topic::Config,
            epoch: 7,
            rev,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Config(crate::net::ConfigData {
                // This shared inherited binding is the lower-precedence value.
                keybinds: inherited.clone(),
                keybind_layers: vec![inherited.clone()],
                // Per-worktree stacks are the complete inherited + explicit projection.
                worktree_keybind_layers: std::collections::BTreeMap::from([
                    (
                        first.id.clone(),
                        vec![inherited.clone(), bind(first_workspace_chord)],
                    ),
                    (
                        second.id.clone(),
                        vec![inherited.clone(), bind("Ctrl Alt F11")],
                    ),
                ]),
                theme: None,
            }),
        })
    };

    a.update(event(10, "Ctrl Alt F10"));
    key(&mut a, Key::F(9), Mods::CTRL | Mods::ALT);
    assert!(
        a.sidebar_visible,
        "the selected workspace override displaces its inherited binding"
    );
    key(&mut a, Key::F(10), Mods::CTRL | Mods::ALT);
    assert!(
        !a.sidebar_visible,
        "ordinary decoded input dispatches the selected workspace action"
    );

    // A delayed event from the prior workspace-config generation must not
    // replace the newer keymap held by the config topic.
    a.update(event(9, "Ctrl Alt F12"));
    key(&mut a, Key::F(12), Mods::CTRL | Mods::ALT);
    assert!(
        !a.sidebar_visible,
        "the stale workspace binding is rejected"
    );
    key(&mut a, Key::F(10), Mods::CTRL | Mods::ALT);
    assert!(
        a.sidebar_visible,
        "the latest workspace binding remains active"
    );

    // Clearing the daemon config retires its chord and restores the shipped
    // normal GUI keymap. Vim/Emacs-specific maps are outside this projection.
    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Config,
        epoch: 7,
        rev: 11,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Config(crate::net::ConfigData::default()),
    }));
    key(&mut a, Key::F(10), Mods::CTRL | Mods::ALT);
    assert!(a.sidebar_visible, "the cleared workspace chord is retired");
    key(&mut a, Key::Char('B'), Mods::CTRL | Mods::SHIFT);
    assert!(
        !a.sidebar_visible,
        "clearing restores the shipped Ctrl+Shift+B action"
    );
    let editor_input = key(&mut a, Key::Char('j'), Mods::NONE);
    assert!(
        matches!(nets(&editor_input).as_slice(), [NetCmd::Input { bytes, .. }] if bytes == b"j"),
        "an unbound Vim/Emacs character still reaches the interactive program"
    );
}

#[test]
fn removing_daemon_binding_restores_the_shipped_focused_binding() {
    let mut a = app();
    a.set_prefs(crate::shell::ClientConfig::default());
    key(&mut a, Key::Char('B'), Mods::CTRL | Mods::SHIFT);
    assert!(
        !a.sidebar_visible,
        "the shipped chord works before override"
    );
    let config = |rev, bind: Option<&str>| {
        UiEvent::Net(NetEvent::View {
            topic: Topic::Config,
            epoch: 1,
            rev,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Config(crate::net::ConfigData {
                keybinds: bind
                    .map(|s| {
                        std::collections::BTreeMap::from([("toggle-sidebar".into(), s.into())])
                    })
                    .unwrap_or_default(),
                keybind_layers: bind
                    .map(|s| {
                        vec![std::collections::BTreeMap::from([(
                            "toggle-sidebar".into(),
                            s.into(),
                        )])]
                    })
                    .unwrap_or_default(),
                worktree_keybind_layers: Default::default(),
                theme: None,
            }),
        })
    };
    a.update(config(1, Some("Ctrl Alt F9")));
    key(&mut a, Key::Char('B'), Mods::CTRL | Mods::SHIFT);
    assert!(!a.sidebar_visible, "the shipped chord is retired");
    key(&mut a, Key::F(9), Mods::CTRL | Mods::ALT);
    assert!(a.sidebar_visible, "the daemon chord dispatches");
    a.update(config(2, None));
    key(&mut a, Key::F(9), Mods::CTRL | Mods::ALT);
    assert!(a.sidebar_visible, "the removed daemon chord is inactive");
    key(&mut a, Key::Char('B'), Mods::CTRL | Mods::SHIFT);
    assert!(!a.sidebar_visible, "removal restores the shipped binding");
}

#[test]
fn daemon_config_refreshes_the_open_keymap_labels() {
    let mut a = app();
    act(&mut a, UiAction::OpenKeymap);
    let update = |rev, chord: &str| {
        UiEvent::Net(NetEvent::View {
            topic: Topic::Config,
            epoch: 1,
            rev,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Config(crate::net::ConfigData {
                keybinds: std::collections::BTreeMap::from([(
                    "toggle-sidebar".into(),
                    chord.into(),
                )]),
                keybind_layers: vec![std::collections::BTreeMap::from([(
                    "toggle-sidebar".into(),
                    chord.into(),
                )])],
                worktree_keybind_layers: Default::default(),
                theme: None,
            }),
        })
    };
    a.update(update(1, "Ctrl Alt F9"));
    assert!(
        matches!(a.overlay(), Some(Overlay::Keymap(s)) if s.rows.iter().any(|r| r.id.as_deref() == Some("toggle-sidebar") && r.keys.contains("Ctrl+Alt+F9")))
    );
    a.update(update(2, "Ctrl Alt F10"));
    assert!(
        matches!(a.overlay(), Some(Overlay::Keymap(s)) if s.rows.iter().any(|r| r.id.as_deref() == Some("toggle-sidebar") && r.keys.contains("Ctrl+Alt+F10")))
    );
}

#[test]
fn removing_daemon_binding_restores_the_gui_preference_fallback() {
    let mut a = app();
    a.set_prefs(crate::shell::ClientConfig {
        keybinds: vec![("toggle-sidebar".into(), "Ctrl Alt l".into())],
        ..Default::default()
    });
    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Config,
        epoch: 1,
        rev: 1,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Config(crate::net::ConfigData {
            keybinds: std::collections::BTreeMap::from([(
                "toggle-sidebar".to_owned(),
                "Ctrl Alt s".to_owned(),
            )]),
            keybind_layers: vec![std::collections::BTreeMap::from([(
                "toggle-sidebar".to_owned(),
                "Ctrl Alt s".to_owned(),
            )])],
            worktree_keybind_layers: Default::default(),
            theme: None,
        }),
    }));
    key(&mut a, Key::Char('l'), Mods::CTRL | Mods::ALT);
    assert!(a.sidebar_visible, "daemon value replaces local fallback");
    key(&mut a, Key::Char('s'), Mods::CTRL | Mods::ALT);
    assert!(!a.sidebar_visible);

    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Config,
        epoch: 1,
        rev: 2,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Config(crate::net::ConfigData::default()),
    }));
    key(&mut a, Key::Char('s'), Mods::CTRL | Mods::ALT);
    assert!(!a.sidebar_visible, "removed daemon chord is retired");
    key(&mut a, Key::Char('l'), Mods::CTRL | Mods::ALT);
    assert!(a.sidebar_visible, "GUI preference fallback is restored");
}

#[test]
fn config_keymap_refresh_clears_a_canceled_sequence_hint() {
    let mut a = app();
    key(&mut a, Key::Char(' '), Mods::CTRL | Mods::SHIFT);
    assert!(a.pending_keys().is_some());
    assert!(
        a.notice
            .as_deref()
            .is_some_and(|notice| notice.contains("Esc cancels"))
    );

    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Config,
        epoch: 1,
        rev: 1,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Config(crate::net::ConfigData {
            keybinds: std::collections::BTreeMap::from([(
                "palette".to_owned(),
                "Ctrl Alt F9".to_owned(),
            )]),
            keybind_layers: vec![std::collections::BTreeMap::from([(
                "palette".to_owned(),
                "Ctrl Alt F9".to_owned(),
            )])],
            worktree_keybind_layers: Default::default(),
            theme: None,
        }),
    }));
    assert!(a.pending_keys().is_none());
    assert!(a.notice.is_none(), "the canceled sequence hint is removed");
    key(&mut a, Key::F(9), Mods::CTRL | Mods::ALT);
    assert!(a.palette.is_some(), "the updated chord opens the palette");
}

#[test]
fn setup_wizard_steps_cancel_and_resume_persisting_its_step() {
    let mut a = app();
    act(&mut a, UiAction::OpenPalette);
    assert!(a.palette.as_ref().is_some_and(|p| {
        p.items
            .iter()
            .any(|item| item.action == UiAction::SetupWizard)
    }));
    act(&mut a, UiAction::ClosePalette);
    act(&mut a, UiAction::SetupWizard);
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Welcome)
    );
    key(&mut a, Key::Right, Mods::NONE);
    key(&mut a, Key::Right, Mods::NONE);
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Forge)
    );

    key(&mut a, Key::Escape, Mods::NONE);
    assert_eq!(kind(&a), None);
    act(&mut a, UiAction::SetupWizard);
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Forge)
    );

    key(&mut a, Key::Left, Mods::NONE);
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Paths)
    );
    assert_eq!(
        persisted(&key(&mut a, Key::Right, Mods::NONE))[0].setup_step,
        2
    );
}

#[test]
fn setup_cancel_then_palette_reopen_resumes_with_continue_focused() {
    let mut a = app();
    act(&mut a, UiAction::SetupWizard);
    key(&mut a, Key::Right, Mods::NONE);
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Paths)
    );
    a.surface_click(SurfaceHit::Action(12), &mut Vec::new());
    assert_eq!(kind(&a), None);

    act(&mut a, UiAction::OpenPalette);
    for ch in "Setup wizard".chars() {
        key(&mut a, Key::Char(ch), Mods::NONE);
    }
    let palette = a.palette.as_ref().unwrap();
    assert_eq!(
        palette.items[palette.selected].action,
        UiAction::SetupWizard
    );
    key(&mut a, Key::Enter, Mods::NONE);
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Paths && state.focused_action() == 11)
    );
    key(&mut a, Key::Enter, Mods::NONE);
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Forge)
    );
}

#[test]
fn setup_first_run_cancel_resume_finish_and_manual_reopen_persist_in_client_config() {
    let mut existing = app();
    existing.start_setup(false);
    assert_eq!(
        kind(&existing),
        None,
        "an existing profile is not auto-opened"
    );

    let mut fresh = app();
    fresh.start_setup(true);
    assert_eq!(kind(&fresh), Some(Kind::SetupWizard));
    key(&mut fresh, Key::Right, Mods::NONE);
    let saved = persisted(&key(&mut fresh, Key::Right, Mods::NONE))[0].clone();
    assert_eq!(saved.setup_step, 2);
    assert!(saved.setup_started);
    key(&mut fresh, Key::Escape, Mods::NONE);

    let mut resumed = app();
    resumed.set_prefs(saved.clone());
    resumed.start_setup(false);
    assert_eq!(
        kind(&resumed),
        None,
        "relaunch after cancel waits for manual opening"
    );
    act(&mut resumed, UiAction::SetupWizard);
    assert!(
        matches!(resumed.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Forge)
    );
    for _ in 0..5 {
        key(&mut resumed, Key::Right, Mods::NONE);
    }
    assert!(
        matches!(resumed.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Tour)
    );
    let finished = persisted(&key(&mut resumed, Key::Enter, Mods::NONE))[0].clone();
    assert!(finished.setup_complete);
    assert_eq!(kind(&resumed), None);

    let mut relaunched = app();
    relaunched.set_prefs(finished);
    relaunched.start_setup(true);
    assert_eq!(
        kind(&relaunched),
        None,
        "completion suppresses first-run reopening"
    );
    act(&mut relaunched, UiAction::OpenPalette);
    for ch in "Setup wizard".chars() {
        key(&mut relaunched, Key::Char(ch), Mods::NONE);
    }
    let palette = relaunched.palette.as_ref().unwrap();
    assert_eq!(
        palette.items[palette.selected].action,
        UiAction::SetupWizard
    );
    key(&mut relaunched, Key::Enter, Mods::NONE);
    assert!(
        matches!(relaunched.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Welcome && state.focused_action() == 11),
        "palette restarts completed walkthrough at Welcome"
    );
    let rerun_checkpoint = persisted(&key(&mut relaunched, Key::Right, Mods::NONE))[0].clone();
    key(&mut relaunched, Key::Escape, Mods::NONE);
    act(&mut relaunched, UiAction::SetupWizard);
    assert!(
        matches!(relaunched.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Paths)
    );
    key(&mut relaunched, Key::Escape, Mods::NONE);
    let mut after_rerun_cancel = app();
    after_rerun_cancel.set_prefs(rerun_checkpoint);
    after_rerun_cancel.start_setup(true);
    assert_eq!(
        kind(&after_rerun_cancel),
        None,
        "past completion still suppresses auto-open"
    );
    act(&mut after_rerun_cancel, UiAction::SetupWizard);
    assert!(
        matches!(after_rerun_cancel.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Paths)
    );
}

#[test]
fn setup_cancel_at_tour_resumes_manual_rerun_after_palette_reopen_and_relaunch() {
    let mut completed = app();
    completed.start_setup(true);
    for _ in 0..7 {
        key(&mut completed, Key::Right, Mods::NONE);
    }
    let first_finish = persisted(&key(&mut completed, Key::Enter, Mods::NONE))[0].clone();
    assert!(first_finish.setup_complete && first_finish.setup_run_complete);

    let mut rerun = app();
    rerun.set_prefs(first_finish);
    rerun.start_setup(false);
    act(&mut rerun, UiAction::OpenPalette);
    for ch in "Setup wizard".chars() {
        key(&mut rerun, Key::Char(ch), Mods::NONE);
    }
    key(&mut rerun, Key::Enter, Mods::NONE);
    assert!(
        matches!(rerun.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Welcome)
    );
    for _ in 0..6 {
        key(&mut rerun, Key::Right, Mods::NONE);
    }
    let checkpoint = persisted(&key(&mut rerun, Key::Right, Mods::NONE))[0].clone();
    assert!(
        matches!(rerun.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Tour)
    );
    assert_eq!(checkpoint.setup_step, 7);
    assert!(checkpoint.setup_complete);
    assert!(!checkpoint.setup_run_complete);
    key(&mut rerun, Key::Escape, Mods::NONE);
    assert_eq!(kind(&rerun), None, "cancel closes the Tour overlay");
    let canceled = rerun.prefs().clone();
    assert_eq!(canceled.setup_step, 7);
    assert!(canceled.setup_complete);
    assert!(!canceled.setup_run_complete);

    act(&mut rerun, UiAction::OpenPalette);
    for ch in "Setup wizard".chars() {
        key(&mut rerun, Key::Char(ch), Mods::NONE);
    }
    key(&mut rerun, Key::Enter, Mods::NONE);
    assert!(
        matches!(rerun.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Tour)
    );
    key(&mut rerun, Key::Escape, Mods::NONE);

    let mut relaunched = app();
    relaunched.set_prefs(canceled);
    relaunched.start_setup(true);
    assert_eq!(
        kind(&relaunched),
        None,
        "the first-run suppression marker remains set"
    );
    act(&mut relaunched, UiAction::OpenPalette);
    for ch in "Setup wizard".chars() {
        key(&mut relaunched, Key::Char(ch), Mods::NONE);
    }
    key(&mut relaunched, Key::Enter, Mods::NONE);
    assert!(
        matches!(relaunched.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Tour)
    );
    let finished_effects = key(&mut relaunched, Key::Enter, Mods::NONE);
    let finished = persisted(&finished_effects)[0];
    assert!(finished.setup_complete && finished.setup_run_complete);
}

#[test]
fn setup_checkpoint_progress_matches_after_back_cancel_and_relaunch() {
    let mut a = app();
    a.start_setup(false);
    act(&mut a, UiAction::SetupWizard);
    key(&mut a, Key::Right, Mods::NONE);
    key(&mut a, Key::Right, Mods::NONE);
    key(&mut a, Key::Left, Mods::NONE);
    assert!(matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.current == 1));
    key(&mut a, Key::Escape, Mods::NONE);
    let checkpoint = a.prefs().clone();
    assert_eq!(checkpoint.setup_step, 1);

    let mut relaunched = app();
    relaunched.set_prefs(checkpoint);
    relaunched.start_setup(false);
    act(&mut relaunched, UiAction::SetupWizard);
    assert!(
        matches!(relaunched.overlay(), Some(Overlay::SetupWizard(state)) if state.current == 1)
    );
}

#[test]
fn settings_persistence_effect_marks_deliberately_edited_override() {
    let mut a = app();
    a.osc52_write = true;
    let mut fx = Vec::new();
    a.apply_change(
        crate::surfaces::settings::Change::Osc52Write(false),
        &mut fx,
    );
    assert!(matches!(
        fx.as_slice(),
        [Effect::PersistConfig {
            edited: Some(crate::shell::ConfigSetting::Osc52Write),
            ..
        }]
    ));
}

#[test]
fn setup_checkpoint_restores_before_the_first_event_in_both_shells() {
    let cfg = crate::shell::ClientConfig {
        setup_step: 2,
        setup_started: true,
        app_first: true,
        ..crate::shell::ClientConfig::default()
    };
    let mut restored = app();
    restored.set_prefs(cfg);
    restored.start_setup(false);
    assert_eq!(
        kind(&restored),
        None,
        "restoration never auto-opens on a browser shell"
    );
    act(&mut restored, UiAction::SetupWizard);
    assert!(
        matches!(restored.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Forge && state.visited.count_ones() == 2)
    );
    key(&mut restored, Key::Escape, Mods::NONE);
    assert_eq!(
        restored.prefs().setup_step,
        2,
        "the first App event cannot erase the restored checkpoint"
    );
    assert!(
        restored.prefs().app_first,
        "restoring progress keeps unrelated preferences intact"
    );
}

#[test]
fn setup_controls_advance_by_keyboard_and_pointer_and_return_from_settings() {
    let mut a = app();
    act(&mut a, UiAction::SetupWizard);
    key(&mut a, Key::Enter, Mods::NONE);
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Paths)
    );
    a.surface_click(SurfaceHit::Action(11), &mut Vec::new());
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Forge)
    );
    for _ in 0..3 {
        key(&mut a, Key::Right, Mods::NONE);
    }
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Sandbox)
    );
    key(&mut a, Key::Right, Mods::NONE);
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Appearance)
    );
    a.surface_click(SurfaceHit::Action(13), &mut Vec::new());
    assert_eq!(kind(&a), Some(Kind::Settings));
    key(&mut a, Key::Escape, Mods::NONE);
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Appearance)
    );
}

#[test]
fn setup_tab_moves_control_focus_without_changing_the_step() {
    let mut a = app();
    act(&mut a, UiAction::SetupWizard);
    key(&mut a, Key::Tab, Mods::NONE);
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Welcome && state.focused_action() == 12)
    );
    key(&mut a, Key::Tab, Mods::SHIFT);
    assert!(
        matches!(a.overlay(), Some(Overlay::SetupWizard(state)) if state.step() == crate::surfaces::setup::Step::Welcome && state.focused_action() == 11)
    );
}

#[test]
fn pipeline_overlay_is_feature_gated_subscribed_and_ticks_only_for_active_rows() {
    let mut a = app();
    a.apply_change(
        crate::surfaces::settings::Change::ReducedMotion(true),
        &mut Vec::new(),
    );
    assert!(nets(&act(&mut a, UiAction::OpenPipelineBoard)).is_empty());
    assert_eq!(a.next_deadline(), None);
    key(&mut a, Key::Escape, Mods::NONE);
    a.daemon_features.pipeline_v1 = true;
    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Pipeline,
        epoch: 1,
        rev: 1,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Pipeline(thegn_proto::view::PipelineView {
            rows: vec![thegn_proto::view::PipelineRowView {
                status: "running".into(),
                dispatched_at_ms: 1_799_999_000_000,
                worktree_path: "/home/demo/code/thegn/merry-stream".into(),
                ..Default::default()
            }],
            truncated: false,
        }),
    }));
    let opened = act(&mut a, UiAction::OpenPipelineBoard);
    assert!(
        nets(&opened)
            .iter()
            .any(|cmd| matches!(cmd, NetCmd::Subscribe(Topic::Pipeline)))
    );
    assert!(a.next_deadline().is_some());
    let closed = key(&mut a, Key::Escape, Mods::NONE);
    assert!(
        nets(&closed)
            .iter()
            .any(|cmd| matches!(cmd, NetCmd::Unsubscribe(Topic::Pipeline)))
    );
    assert_eq!(a.next_deadline(), None);
}

#[test]
fn shares_overlay_copies_urls_and_opens_only_vetted_web_links() {
    let mut a = app();
    a.apply_change(
        crate::surfaces::settings::Change::ReducedMotion(true),
        &mut Vec::new(),
    );
    a.daemon_features.shares_v1 = true;
    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Shares,
        epoch: 1,
        rev: 1,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Shares(thegn_proto::view::SharesView {
            items: vec![thegn_proto::view::ShareViewItem {
                kind: "share".into(),
                target: "port 3000".into(),
                url: Some("https://preview.example.test".into()),
                worktree: "/home/demo/code/thegn/merry-stream".into(),
                ..Default::default()
            }],
            truncated: false,
        }),
    }));
    let opened = act(&mut a, UiAction::OpenShares);
    assert!(
        nets(&opened)
            .iter()
            .any(|cmd| matches!(cmd, NetCmd::Subscribe(Topic::Shares)))
    );
    assert!(
        key(&mut a, Key::Enter, Mods::NONE)
            .iter()
            .any(|e| matches!(e, Effect::WriteClipboard(s) if s == "https://preview.example.test"))
    );
    assert!(
        key(&mut a, Key::Char('o'), Mods::NONE)
            .iter()
            .any(|e| matches!(e, Effect::OpenUrl(s) if s == "https://preview.example.test"))
    );
}

#[test]
fn a_share_url_that_fails_the_link_gate_is_never_opened_but_still_copies_with_a_warning() {
    let hostile = [
        (
            "a scheme that is not web",
            "javascript:alert(1)",
            "only http and https",
        ),
        ("a file scheme", "file:///etc/passwd", "only http and https"),
        ("userinfo", "https://good.example@evil.example/", "user@"),
        (
            "a control character",
            "https://a.example/\u{1b}[31m",
            "control",
        ),
        (
            "a bidi override",
            "https://a.example/\u{202E}gpj.exe",
            "direction-changing",
        ),
    ];
    for (what, url, reason) in hostile {
        let mut a = app();
        a.apply_change(
            crate::surfaces::settings::Change::ReducedMotion(true),
            &mut Vec::new(),
        );
        a.daemon_features.shares_v1 = true;
        a.update(UiEvent::Net(NetEvent::View {
            topic: Topic::Shares,
            epoch: 1,
            rev: 1,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Shares(thegn_proto::view::SharesView {
                items: vec![thegn_proto::view::ShareViewItem {
                    kind: "share".into(),
                    target: "port 3000".into(),
                    url: Some(url.into()),
                    worktree: "/home/demo/code/thegn/merry-stream".into(),
                    ..Default::default()
                }],
                truncated: false,
            }),
        }));
        act(&mut a, UiAction::OpenShares);
        let opened = key(&mut a, Key::Char('o'), Mods::NONE);
        assert!(
            !opened.iter().any(|e| matches!(e, Effect::OpenUrl(_))),
            "{what}: must not open"
        );
        let refusal = a
            .surfaces
            .toasts
            .items()
            .last()
            .expect("the refusal is shown");
        assert_eq!(refusal.level, Level::Warn, "{what}");
        assert!(
            refusal.text.starts_with("link not opened"),
            "{what}: {}",
            refusal.text
        );
        let copied = key(&mut a, Key::Enter, Mods::NONE);
        assert!(
            copied
                .iter()
                .any(|e| matches!(e, Effect::WriteClipboard(s) if s == url)),
            "{what}: copy still works"
        );
        assert!(
            !copied.iter().any(|e| matches!(e, Effect::OpenUrl(_))),
            "{what}"
        );
        let warning = a
            .surfaces
            .toasts
            .items()
            .last()
            .expect("a warning is visible");
        assert_eq!(warning.level, Level::Warn, "{what}");
        assert!(
            warning.text.contains("copied") && warning.text.contains(reason),
            "{what}: {}",
            warning.text
        );
    }
}

#[test]
fn calendar_subscribes_one_month_pages_topics_and_unsubscribes_on_close() {
    let mut a = app();
    a.apply_change(
        crate::surfaces::settings::Change::ReducedMotion(true),
        &mut Vec::new(),
    );
    a.daemon_features.views_v1 = true;
    a.daemon_features.calendar_v1 = true;
    a.set_fixed_wall_ms(Some(1_772_323_200_000));
    let opened = act(&mut a, UiAction::OpenCalendar);
    let (year, month) = match a.overlay() {
        Some(Overlay::Calendar(state)) => (state.year, state.month),
        _ => panic!("calendar opens"),
    };
    assert!(nets(&opened).iter().any(|cmd| matches!(cmd, NetCmd::Subscribe(Topic::Calendar { year: y, month: m }) if *y == year && *m == month)));
    assert!(
        a.next_deadline().is_some(),
        "minute clock runs only while open"
    );
    let moved = key(&mut a, Key::Char(']'), Mods::NONE);
    assert!(nets(&moved).iter().any(|cmd| matches!(cmd, NetCmd::Unsubscribe(Topic::Calendar { year: y, month: m }) if *y == year && *m == month)));
    assert!(
        nets(&moved)
            .iter()
            .any(|cmd| matches!(cmd, NetCmd::Subscribe(Topic::Calendar { .. })))
    );
    let closed = key(&mut a, Key::Escape, Mods::NONE);
    assert!(
        nets(&closed)
            .iter()
            .any(|cmd| matches!(cmd, NetCmd::Unsubscribe(Topic::Calendar { .. })))
    );
    assert_eq!(
        a.next_deadline(),
        None,
        "closing removes the calendar clock deadline"
    );
}

#[test]
fn calendar_gates_old_daemons_and_displays_a_month_specific_refusal() {
    let mut a = app();
    a.apply_change(
        crate::surfaces::settings::Change::ReducedMotion(true),
        &mut Vec::new(),
    );
    let old_daemon = act(&mut a, UiAction::OpenCalendar);
    assert!(nets(&old_daemon).is_empty());
    assert!(matches!(a.overlay(), Some(Overlay::Calendar(state)) if !state.available));
    key(&mut a, Key::Escape, Mods::NONE);
    a.daemon_features.views_v1 = true;
    a.daemon_features.calendar_v1 = true;
    act(&mut a, UiAction::OpenCalendar);
    let (year, month) = match a.overlay() {
        Some(Overlay::Calendar(state)) => (state.year, state.month),
        _ => unreachable!(),
    };
    a.update(UiEvent::Net(NetEvent::Notice(format!(
        "refused (forbidden_topic:calendar:{year:04}-{month:02}): denied"
    ))));
    assert!(
        matches!(a.overlay(), Some(Overlay::Calendar(state)) if state.refusal.as_deref().is_some_and(|s| s.contains("--allow-topic calendar:")))
    );
}

#[test]
fn usage_overlay_opens_shows_topic_data_takes_keys_and_closes() {
    let mut a = app();
    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Usage,
        epoch: 4,
        rev: 2,
        stale: Some(false),
        stale_since_ms: None,
        body: ViewBody::Usage(demo::widgets::usage()),
    }));
    key(&mut a, Key::Char(' '), Mods::CTRL | Mods::SHIFT);
    key(&mut a, Key::Char('u'), Mods::SHIFT);
    assert_eq!(kind(&a), Some(Kind::Usage));
    assert!(a.usage_snapshot().data.is_some());
    a.update(UiEvent::Net(NetEvent::Notice(
        "refused (forbidden_topic:usage): denied".into(),
    )));
    assert!(matches!(
        a.overlay(),
        Some(Overlay::Usage(state)) if state.refusal.as_deref().is_some_and(|m| m.contains("not allowed to read the usage topic"))
    ));
    a.update(UiEvent::Net(NetEvent::Notice(
        "daemon still reconnecting".into(),
    )));
    assert!(matches!(a.overlay(), Some(Overlay::Usage(state)) if state.refusal.is_some()));
    key(&mut a, Key::Down, Mods::NONE);
    assert_eq!(
        kind(&a),
        Some(Kind::Usage),
        "the read-only overlay owns keys"
    );
    key(&mut a, Key::Escape, Mods::NONE);
    assert_eq!(kind(&a), None);
}

#[test]
fn the_palette_closes_when_a_surface_opens_and_a_pairing_question_stays_on_top() {
    let mut a = app();
    act(&mut a, UiAction::OpenPalette);
    act(&mut a, UiAction::OpenSettings);
    assert!(a.palette.is_none() && kind(&a) == Some(Kind::Settings));
    act(&mut a, UiAction::OpenSettings);
    a.update(UiEvent::Net(NetEvent::PairConfirm {
        origin: "http://203.0.113.7:8080".into(),
        warnings: Vec::new(),
    }));
    assert!(a.pair.is_some());
    act(&mut a, UiAction::OpenHelp);
    assert_eq!(
        kind(&a),
        None,
        "the pairing confirmation is not buried under help"
    );
}

#[test]
fn the_chord_that_opens_a_surface_closes_it_and_an_open_surface_owns_the_keyboard() {
    let mut a = app();
    act(&mut a, UiAction::NewSession);
    assert!(a.typing());
    // The leader and ? open help from a typing pane.
    key(&mut a, Key::Char(' '), Mods::CTRL | Mods::SHIFT);
    let fx = key(&mut a, Key::Char('?'), Mods::SHIFT);
    assert_eq!(kind(&a), Some(Kind::Help));
    assert!(!a.typing(), "keys no longer go to the program");
    // What is typed goes to the search, never to the pane.
    let fx2 = key(&mut a, Key::Char('s'), Mods::NONE);
    assert_eq!(inputs(&fx) + inputs(&fx2), 0);
    let Some(Overlay::Help(h)) = a.overlay() else {
        panic!("help")
    };
    assert_eq!(h.query(), "s");
    // The same chord closes it.
    key(&mut a, Key::F(1), Mods::NONE);
    assert_eq!(kind(&a), None);
    assert!(a.typing());
}

#[test]
fn help_opens_at_the_page_for_where_the_focus_is() {
    let mut a = app();
    act(&mut a, UiAction::FocusSidebar);
    act(&mut a, UiAction::OpenHelp);
    let Some(Overlay::Help(h)) = a.overlay() else {
        panic!("help")
    };
    assert_eq!(h.cat[h.page].id, "sidebar");
    act(&mut a, UiAction::OpenHelp);
    act(&mut a, UiAction::NewSession);
    act(&mut a, UiAction::OpenHelp);
    let Some(Overlay::Help(h)) = a.overlay() else {
        panic!("help")
    };
    assert_eq!(h.cat[h.page].id, "terminal-and-panes");
}

#[test]
fn a_setting_is_applied_live_and_saved_with_the_effects_the_shell_carries_out() {
    let mut a = app();
    let mut fx = Vec::new();
    a.apply_change(Change::AppFirst(true), &mut fx);
    assert!(a.bindings().app_first);
    assert_eq!(persisted(&fx).len(), 1);
    assert!(
        persisted(&fx)[0].app_first,
        "what is saved is what is in force"
    );

    let mut fx = Vec::new();
    a.apply_change(Change::Latency(thegn_gfx::LatencyMode::LowLatency), &mut fx);
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::SetLatency(thegn_gfx::LatencyMode::LowLatency)))
    );
    assert_eq!(a.prefs_values().latency, thegn_gfx::LatencyMode::LowLatency);

    let mut fx = Vec::new();
    a.apply_change(Change::FontPx(18.0), &mut fx);
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::SetFontPx(px) if *px == 18.0))
    );
    assert_eq!(persisted(&fx)[0].font_px, Some(18.0));

    let mut fx = Vec::new();
    a.apply_change(Change::OptionAsMeta(true), &mut fx);
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::SetOptionAsMeta(true)))
    );

    let mut fx = Vec::new();
    for c in [
        Change::CopyOnSelect(true),
        Change::Osc52Write(true),
        Change::CursorBlink(false),
        Change::ReducedMotion(true),
    ] {
        a.apply_change(c, &mut fx);
    }
    assert!(a.copy_on_select && a.osc52_write && !a.cursor_blink && a.reduced_motion());
    let saved = persisted(&fx).last().map(|c| (*c).clone()).expect("saved");
    assert!(
        saved.copy_on_select && saved.osc52_write && saved.steady_cursor && saved.reduced_motion
    );

    let mut fx = Vec::new();
    a.apply_change(Change::Theme("nord".into()), &mut fx);
    assert_eq!(a.theme.name, "nord");
    assert_eq!(persisted(&fx)[0].theme.as_deref(), Some("nord"));

    let mut fx = Vec::new();
    a.apply_change(Change::HighContrast(true), &mut fx);
    assert!(a.prefs_values().high_contrast);
    assert!(persisted(&fx)[0].high_contrast);
    let surfaces = [a.theme.bg0, a.theme.bg1, a.theme.panel, a.theme.panel2];
    assert!(crate::ui::tokens::worst_contrast(a.theme.text, &surfaces) >= 7.0 - 0.01);
    let mut fx = Vec::new();
    a.apply_change(Change::Theme("dracula".into()), &mut fx);
    assert!(
        a.prefs_values().high_contrast,
        "theme changes keep high contrast enabled"
    );
    assert!(
        crate::ui::tokens::worst_contrast(
            a.theme.text,
            &[a.theme.bg0, a.theme.bg1, a.theme.panel, a.theme.panel2]
        ) >= 7.0 - 0.01
    );
}

#[test]
fn the_app_keys_toggle_is_a_palette_action_and_says_what_it_did() {
    let mut a = app();
    let fx = act(&mut a, UiAction::ToggleAppKeys);
    assert!(a.bindings().app_first);
    assert_eq!(persisted(&fx).len(), 1);
    assert!(
        a.surfaces
            .toasts
            .items()
            .iter()
            .any(|t| t.text.contains("App keys first"))
    );
    act(&mut a, UiAction::ToggleAppKeys);
    assert!(!a.bindings().app_first);
}

#[test]
fn a_theme_picked_with_the_arrows_is_a_preview_that_esc_takes_back() {
    let mut a = app();
    let before = a.theme.name.clone();
    act(&mut a, UiAction::OpenSettings);
    let fx = key(&mut a, Key::Down, Mods::NONE);
    assert_ne!(
        a.theme.name, before,
        "the interface wears the preview at once"
    );
    assert!(persisted(&fx).is_empty(), "a preview is not saved");
    key(&mut a, Key::Escape, Mods::NONE);
    assert_eq!(a.theme.name, before, "Esc puts the old theme back");
    assert_eq!(kind(&a), Some(Kind::Settings), "and stays open");
    // Enter keeps one and saves it.
    key(&mut a, Key::Down, Mods::NONE);
    let kept = a.theme.name.clone();
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert_eq!(persisted(&fx)[0].theme.as_deref(), Some(kept.as_str()));
    // Closing with a preview showing (the next arrow) also restores.
    key(&mut a, Key::Down, Mods::NONE);
    act(&mut a, UiAction::OpenSettings);
    assert_eq!(a.theme.name, kept, "closing never leaves a preview behind");
}

#[test]
fn the_settings_tabs_reach_every_setting_from_the_keyboard() {
    let mut a = app();
    act(&mut a, UiAction::OpenSettings);
    key(&mut a, Key::Tab, Mods::NONE); // Display
    let fx = key(&mut a, Key::Right, Mods::NONE); // font size up
    assert_eq!(persisted(&fx)[0].font_px, Some(15.0));
    key(&mut a, Key::Tab, Mods::NONE); // Terminal
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert!(
        persisted(&fx)[0].steady_cursor,
        "the first terminal row is the blinking cursor"
    );
    key(&mut a, Key::Tab, Mods::NONE); // Keyboard
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert!(persisted(&fx)[0].app_first && a.bindings().app_first);
}

#[test]
fn a_notice_becomes_one_toast_and_one_inbox_entry_with_a_level_from_its_wording() {
    let mut a = app();
    a.update(UiEvent::Notice("kill refused: observer pane".into()));
    assert_eq!(a.surfaces.toasts.items().len(), 1);
    assert_eq!(a.surfaces.toasts.items()[0].level, Level::Warn);
    assert_eq!(a.surfaces.inbox.len(), 1);
    assert!(a.overlays().layers, "a toast is a layer over the panes");
    // The same notice again while it is still the notice does not stack.
    a.update(UiEvent::Notice("kill refused: observer pane".into()));
    assert_eq!(a.surfaces.toasts.items().len(), 1);
    // A different one does.
    a.update(UiEvent::Notice("copy: failed".into()));
    assert_eq!(a.surfaces.toasts.items().len(), 2);
    assert_eq!(a.surfaces.toasts.items()[1].level, Level::Error);
}

#[test]
fn a_pending_key_sequences_hint_is_not_a_toast() {
    let mut a = app();
    // The leader starts a sequence: the bar says so, nothing is toasted.
    key(&mut a, Key::Char(' '), Mods::CTRL | Mods::SHIFT);
    assert!(a.pending_keys().is_some());
    assert!(a.notice.is_some());
    assert!(a.surfaces.toasts.is_empty() && a.surfaces.inbox.is_empty());
}

#[test]
fn recorder_failures_are_not_suppressed_by_a_pending_key_sequence() {
    let mut a = app();
    key(&mut a, Key::Char(' '), Mods::CTRL | Mods::SHIFT);
    assert!(a.pending_keys().is_some());
    a.update(UiEvent::RecorderNotice(
        "GUI recording failed: injected write error".into(),
    ));
    assert_eq!(a.surfaces.toasts.items().len(), 1);
    assert_eq!(a.surfaces.inbox.len(), 1);
    assert!(
        a.surfaces.toasts.items()[0]
            .text
            .contains("injected write error")
    );
}

#[test]
fn web_space_and_printable_punctuation_reach_the_commit_editor() {
    let mut a = app();
    act(&mut a, UiAction::ShowDiff);
    for c in "feat: try the editor!".chars() {
        let text = if c == ' ' { None } else { Some(c.to_string()) };
        a.update(UiEvent::Key(KeyInput {
            key: Some(Key::Char(c)),
            text,
            mods: Mods::NONE,
        }));
    }
    let Some(Overlay::Diff(state)) = a.surfaces.overlay.as_ref() else {
        panic!("diff overlay remains open");
    };
    assert_eq!(state.message.text(), "feat: try the editor!");
}

#[test]
fn commit_editor_owns_overlay_keys_until_explicit_focus_switch() {
    let mut a = app();
    act(&mut a, UiAction::ShowDiff);
    key(&mut a, Key::Char('x'), Mods::NONE);
    key(&mut a, Key::Tab, Mods::NONE);
    key(&mut a, Key::Down, Mods::NONE);
    let Some(Overlay::Diff(state)) = a.surfaces.overlay.as_ref() else {
        panic!("diff overlay remains open");
    };
    assert_eq!(state.message.text(), "x");
    assert_eq!(state.mode, crate::surfaces::diff::DiffMode::Unified);
    assert_eq!(state.selected, 0);
    key(&mut a, Key::Char('g'), Mods::CTRL);
    key(&mut a, Key::Tab, Mods::NONE);
    let Some(Overlay::Diff(state)) = a.surfaces.overlay.as_ref() else {
        panic!("diff overlay remains open");
    };
    assert_eq!(state.focus, crate::surfaces::diff::DiffFocus::Diff);
    assert_eq!(state.mode, crate::surfaces::diff::DiffMode::SideBySide);
}

#[test]
fn staging_a_renamed_file_includes_both_literal_path_names() {
    let mut a = app();
    act(&mut a, UiAction::ShowDiff);
    let Some(Overlay::Diff(state)) = a.surfaces.overlay.as_mut() else {
        panic!("diff overlay opens");
    };
    state.files = vec![thegn_proto::control_dto::GitDiffFile {
        path: "new [name].rs".into(),
        old_path: Some("old [name].rs".into()),
        is_submodule: false,
        additions: 1,
        deletions: 1,
        hunks: 1,
        blob: "b".into(),
    }];
    let mut effects = Vec::new();
    a.surface_click(crate::surfaces::SurfaceHit::Action(0), &mut effects);
    assert!(effects.iter().any(|effect| matches!(effect,
        Effect::Net(NetCmd::GitStage { paths, staged: true, .. })
            if paths == &["new [name].rs", "old [name].rs"]
    )));
}

#[test]
fn push_and_pull_require_a_cancel_default_confirmation_for_the_selected_worktree() {
    for (action, verb) in [(UiAction::GitPush, "Push"), (UiAction::GitPull, "Pull")] {
        let mut a = app();
        let worktree = a.panel_worktree().expect("demo has a selected worktree");
        act(&mut a, action);
        let dialog = a.dialog.as_ref().expect("confirmation dialog");
        assert_eq!(dialog.buttons[0].label, "Cancel");
        assert_eq!(dialog.focus, super::super::dialog::Focus::Button(0));
        assert!(dialog.lines.iter().any(|line| line.contains(&worktree)));
        assert!(dialog.lines.iter().any(|line| line.contains("Branch:")));
        assert!(
            dialog
                .lines
                .iter()
                .any(|line| line.contains("Remote: origin"))
        );
        assert_eq!(dialog.buttons[1].label, verb);
    }
}

#[test]
fn a_mutating_git_action_without_selection_does_not_choose_a_worktree() {
    let mut a = App::new(Theme::default(), true);
    let fx = act(&mut a, UiAction::GitPush);
    assert!(nets(&fx).is_empty());
    assert!(a.dialog.is_none());
    assert!(
        a.surfaces
            .toasts
            .items()
            .iter()
            .any(|t| t.text.contains("select a worktree"))
    );
}

#[test]
fn stale_panel_metadata_reaches_the_app_and_disables_mutating_git_actions() {
    let mut a = app();
    let worktree = a.panel_worktree().expect("demo selection");
    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Panel {
            worktree: worktree.clone(),
            section: crate::net::PanelSection::Git,
        },
        epoch: 2,
        rev: 1,
        stale: Some(true),
        stale_since_ms: Some(1_700_000_000_000),
        body: ViewBody::Panel(crate::net::PanelPart::Git(Ok(
            crate::net::GitStatus::default(),
        ))),
    }));
    assert_eq!(
        a.panel_section_stale(&worktree, crate::net::PanelSection::Git),
        Some((Some(true), Some(1_700_000_000_000)))
    );
    let fx = act(&mut a, UiAction::GitPush);
    assert!(nets(&fx).is_empty());
    assert!(a.dialog.is_none());
}

#[test]
fn commit_enter_repeat_is_latched_and_success_clears_the_editor() {
    let mut a = app();
    // What the panel showed as staged, with its index tree: the commit guard
    // refuses to commit an index it was never shown.
    let wt = a.panel_worktree().expect("demo selection");
    a.update(UiEvent::Net(NetEvent::panel(
        wt,
        demo::panel_for("/home/demo/code/thegn/merry-stream"),
    )));
    act(&mut a, UiAction::ShowDiff);
    for c in "fix: commit this".chars() {
        key(&mut a, Key::Char(c), Mods::NONE);
    }
    let first = key(&mut a, Key::Enter, Mods::CTRL);
    assert_eq!(
        nets(&first)
            .iter()
            .filter(|c| matches!(c, NetCmd::GitCommit { .. }))
            .count(),
        1
    );
    let repeated = key(&mut a, Key::Enter, Mods::CTRL);
    assert!(
        nets(&repeated).is_empty(),
        "a repeated key cannot queue another commit"
    );
    a.update(UiEvent::Net(NetEvent::GitResult {
        req: 0,
        operation: "commit".into(),
        result: Ok("commit created".into()),
    }));
    let Some(Overlay::Diff(state)) = a.surfaces.overlay.as_ref() else {
        panic!("diff remains open");
    };
    assert!(state.message.text().is_empty());
}

#[test]
fn connection_changes_toast_once_and_a_retry_of_the_same_outage_does_not() {
    let mut a = app();
    a.update(UiEvent::Net(NetEvent::Conn(ConnState::Connected)));
    a.update(UiEvent::Net(NetEvent::Conn(ConnState::Reconnecting(
        "link dropped".into(),
    ))));
    a.update(UiEvent::Net(NetEvent::Conn(ConnState::Reconnecting(
        "link dropped again".into(),
    ))));
    a.update(UiEvent::Net(NetEvent::Conn(ConnState::Connected)));
    let texts: Vec<(&str, Level)> = a
        .surfaces
        .inbox
        .newest_first()
        .map(|e| (e.text.as_str(), e.level))
        .collect();
    assert_eq!(
        texts,
        [
            ("Connected to the daemon", Level::Success),
            ("Connection lost, reconnecting", Level::Warn),
            ("Connected to the daemon", Level::Success),
        ]
    );
    a.update(UiEvent::Net(NetEvent::Conn(ConnState::Failed(
        "connection refused".into(),
    ))));
    let newest: Vec<&str> = a
        .surfaces
        .inbox
        .newest_first()
        .take(2)
        .map(|e| e.text.as_str())
        .collect();
    assert_eq!(newest[0], "daemon: connection refused");
    assert_ne!(
        newest[1], "daemon: connection refused",
        "the failure is toasted once, not once by the event and once by the notice"
    );
}

#[test]
fn a_toast_arms_exactly_its_expiry_and_leaves_no_timer_behind() {
    let mut a = app();
    assert_eq!(a.surfaces.toasts.deadline(), None, "no toast, no timer");
    // Reduced motion: no fade frames, only the expiry.
    a.apply_change(Change::ReducedMotion(true), &mut Vec::new());
    a.notify(Level::Info, "hello");
    let due = a.surfaces.toasts.deadline().expect("the expiry");
    assert!(
        a.next_deadline().is_some_and(|d| d <= due),
        "the loop wakes no later than the expiry"
    );
    a.take_damage();
    a.update(UiEvent::Deadline {
        now: due + Duration::from_secs(1),
    });
    assert!(a.surfaces.toasts.is_empty(), "expired");
    let (d, _) = a.take_damage();
    assert!(d.chrome, "the stack is redrawn without it");
    assert_eq!(
        a.surfaces.toasts.deadline(),
        None,
        "and nothing of the toasts keeps the loop awake"
    );
    assert_eq!(a.surfaces.inbox.len(), 1, "the inbox keeps it");
}

#[test]
fn closing_the_inbox_does_not_mark_entries_read() {
    let mut a = app();
    a.notify(Level::Warn, "one");
    a.notify(Level::Error, "two");
    assert!(
        a.widget_chips()
            .iter()
            .any(|c| c.kind == widgets::Kind::Inbox && c.text == "2 new")
    );
    act(&mut a, UiAction::OpenInbox);
    key(&mut a, Key::Escape, Mods::NONE);
    assert_eq!(a.surfaces.inbox.unread(), 2);
    assert!(
        a.widget_chips()
            .iter()
            .any(|c| c.kind == widgets::Kind::Inbox && c.text == "2 new")
    );
}

#[test]
fn inbox_topic_and_mark_read_are_feature_gated_busy_and_confirmation_driven() {
    let mut a = app();
    let absent = act(&mut a, UiAction::OpenInbox);
    assert!(
        !nets(&absent)
            .iter()
            .any(|cmd| matches!(cmd, NetCmd::Subscribe(Topic::Notifications)))
    );
    assert_eq!(
        a.notification_reason().as_deref(),
        Some("not available on this daemon")
    );
    act(&mut a, UiAction::OpenInbox);
    a.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        notifications_v1: true,
        ..Default::default()
    })));
    let open = act(&mut a, UiAction::OpenInbox);
    assert!(
        nets(&open)
            .iter()
            .any(|cmd| matches!(cmd, NetCmd::Subscribe(Topic::Notifications)))
    );
    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Notifications,
        epoch: 1,
        rev: 1,
        stale: Some(false),
        stale_since_ms: None,
        body: ViewBody::Notifications(crate::net::views::NotificationsData {
            items: vec![crate::net::views::NotificationData {
                id: 27,
                kind: "warn".into(),
                title: "Review".into(),
                body: "ready".into(),
                worktree: None,
                repo: None,
                url: None,
                created_at: 10,
                read: false,
            }],
            unread: 1,
            truncated: false,
        }),
    }));
    let first = key(&mut a, Key::Enter, Mods::NONE);
    let req = nets(&first)
        .iter()
        .find_map(|cmd| match cmd {
            NetCmd::NotificationRead { id: 27, req } => Some(*req),
            _ => None,
        })
        .expect("opening the unread item sends mark-read");
    let second = key(&mut a, Key::Enter, Mods::NONE);
    assert!(
        !nets(&second)
            .iter()
            .any(|cmd| matches!(cmd, NetCmd::NotificationRead { .. })),
        "no duplicate while pending"
    );
    assert_eq!(
        a.surfaces.inbox.unread(),
        1,
        "badge waits for daemon confirmation"
    );
    a.update(UiEvent::Net(NetEvent::NotificationResult {
        req,
        all: false,
        id: Some(27),
        result: Err("denied".into()),
    }));
    assert_eq!(
        a.surfaces.inbox.unread(),
        2,
        "the error is local while the daemon row stays unread"
    );
    assert!(
        a.surfaces
            .toasts
            .items()
            .iter()
            .any(|toast| toast.text.contains("denied"))
    );
    assert!(
        a.surfaces
            .inbox
            .newest_first()
            .any(|row| row.remote.as_deref() == Some("27") && !row.read)
    );
    key(&mut a, Key::Down, Mods::NONE);
    let retry = key(&mut a, Key::Enter, Mods::NONE);
    let req = nets(&retry)
        .iter()
        .find_map(|cmd| match cmd {
            NetCmd::NotificationRead { req, .. } => Some(*req),
            _ => None,
        })
        .expect("a failed request can be retried");
    a.update(UiEvent::Net(NetEvent::NotificationResult {
        req,
        all: false,
        id: Some(27),
        result: Ok(()),
    }));
    assert_eq!(
        a.surfaces.inbox.unread(),
        1,
        "the reply clears the daemon count; the local error remains unread"
    );
}

#[test]
fn stale_notification_rows_do_not_open_or_mutate() {
    let mut a = app();
    a.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        notifications_v1: true,
        ..Default::default()
    })));
    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Notifications,
        epoch: 1,
        rev: 1,
        stale: Some(true),
        stale_since_ms: Some(1_700_000_000_000),
        body: ViewBody::Notifications(crate::net::views::NotificationsData {
            items: vec![crate::net::views::NotificationData {
                id: 9,
                kind: "info".into(),
                title: "Stale item".into(),
                body: String::new(),
                worktree: None,
                repo: None,
                url: Some("https://example.com".into()),
                created_at: 10,
                read: false,
            }],
            unread: 1,
            truncated: false,
        }),
    }));
    act(&mut a, UiAction::OpenInbox);
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert!(
        nets(&fx)
            .iter()
            .all(|cmd| !matches!(cmd, NetCmd::NotificationRead { .. }))
    );
    assert!(!fx.iter().any(|effect| matches!(effect, Effect::OpenUrl(_))));
    assert!(
        a.notification_reason()
            .is_some_and(|reason| reason.contains("stale"))
    );
}

#[test]
fn mark_all_read_uses_the_route_and_waits_for_its_confirmation() {
    let mut a = app();
    a.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        notifications_v1: true,
        ..Default::default()
    })));
    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Notifications,
        epoch: 1,
        rev: 1,
        stale: Some(false),
        stale_since_ms: None,
        body: ViewBody::Notifications(crate::net::views::NotificationsData {
            items: vec![],
            unread: 3,
            truncated: false,
        }),
    }));
    act(&mut a, UiAction::OpenInbox);
    let fx = key(&mut a, Key::Char('m'), Mods::NONE);
    let req = nets(&fx)
        .iter()
        .find_map(|cmd| match cmd {
            NetCmd::NotificationReadAll { req } => Some(*req),
            _ => None,
        })
        .expect("m sends notify.mark_all_read");
    assert_eq!(
        a.surfaces.inbox.unread(),
        3,
        "no optimistic daemon badge update"
    );
    a.update(UiEvent::Net(NetEvent::NotificationResult {
        req,
        all: true,
        id: None,
        result: Ok(()),
    }));
    assert_eq!(
        a.surfaces.inbox.unread(),
        0,
        "confirmation clears daemon unread"
    );
}

#[test]
fn inbox_keys_mark_remove_and_clear() {
    let mut a = app();
    for t in ["a", "b", "c"] {
        a.notify(Level::Info, t);
    }
    act(&mut a, UiAction::OpenInbox);
    key(&mut a, Key::Down, Mods::NONE);
    key(&mut a, Key::Delete, Mods::NONE);
    let left: Vec<&str> = a
        .surfaces
        .inbox
        .newest_first()
        .map(|e| e.text.as_str())
        .collect();
    assert_eq!(left, ["c", "a"], "the second newest went");
    key(&mut a, Key::Char('c'), Mods::NONE);
    assert!(a.surfaces.inbox.is_empty());
}

#[test]
fn the_daemon_serving_views_makes_the_app_follow_the_widget_topics_once() {
    let mut a = app();
    let subs = |fx: &[Effect]| -> Vec<Topic> {
        fx.iter()
            .filter_map(|e| {
                if let Effect::Net(NetCmd::Subscribe(t)) = e {
                    Some(t.clone())
                } else {
                    None
                }
            })
            .collect()
    };
    let feat = |v| {
        NetEvent::Features(DaemonFeatures {
            views_v1: v,
            ..DaemonFeatures::default()
        })
    };
    assert!(
        subs(&a.update(UiEvent::Net(feat(false)))).is_empty(),
        "an older daemon has none"
    );
    let fx = a.update(UiEvent::Net(feat(true)));
    assert_eq!(
        subs(&fx),
        [Topic::Weather, Topic::Metrics, Topic::Usage, Topic::Config],
        "the widgets' topics, then the daemon's keybinding projection"
    );
    assert!(
        subs(&a.update(UiEvent::Net(feat(true)))).is_empty(),
        "a repeat greeting does not resubscribe"
    );
}

#[test]
fn a_daemon_with_plugins_v1_makes_the_app_follow_the_plugins_topic() {
    let subs = |fx: &[Effect]| -> Vec<Topic> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Net(NetCmd::Subscribe(t)) => Some(t.clone()),
                _ => None,
            })
            .collect()
    };
    let feat = |views_v1, plugins_v1| {
        UiEvent::Net(NetEvent::Features(DaemonFeatures {
            views_v1,
            plugins_v1,
            ..DaemonFeatures::default()
        }))
    };
    // Advertised in the first streaming greeting: followed with the widgets.
    let mut a = app();
    assert!(subs(&a.update(feat(true, true))).contains(&Topic::Plugins));
    assert!(
        !subs(&a.update(feat(true, true))).contains(&Topic::Plugins),
        "a repeat greeting does not resubscribe"
    );
    // Gained by a later greeting: followed then, once.
    let mut a = app();
    assert!(!subs(&a.update(feat(true, false))).contains(&Topic::Plugins));
    assert_eq!(subs(&a.update(feat(true, true))), [Topic::Plugins]);
    // Without the view stream there is nothing to subscribe to.
    let mut a = app();
    assert!(subs(&a.update(feat(false, true))).is_empty());
}

#[test]
fn plugin_segments_reach_the_chips_and_go_with_their_topic() {
    let mut a = app();
    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Plugins,
        epoch: 1,
        rev: 1,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Plugins(demo::widgets::plugins()),
    }));
    let texts: Vec<String> = a
        .widget_chips()
        .into_iter()
        .filter(|c| c.kind == widgets::Kind::Plugin)
        .map(|c| c.text)
        .collect();
    assert_eq!(texts, ["\u{23f1} 09:41", "builds 3/3 green"]);
    a.update(UiEvent::Net(NetEvent::ViewGone {
        topic: Topic::Plugins,
    }));
    assert!(
        a.widget_chips()
            .iter()
            .all(|c| c.kind != widgets::Kind::Plugin),
        "a topic that ends takes its segments"
    );
}

/// The gallery through the app's front door: the action opens it, the
/// keyboard and the pointer reach the renderer, and Esc closes it.
#[test]
fn the_plugin_gallery_answers_the_keyboard_and_the_pointer_through_the_app() {
    let mut a = app();
    a.apply_change(
        crate::surfaces::settings::Change::ReducedMotion(true),
        &mut Vec::new(),
    );
    let last = |a: &App| match a.overlay() {
        Some(Overlay::Gallery(g)) => g.last_event(),
        _ => None,
    };
    act(&mut a, UiAction::OpenPluginGallery);
    assert_eq!(kind(&a), Some(Kind::Gallery));
    // The frame the shell draws first: it records where the controls are.
    assert!(!crate::view::View::dry_hit_map(&a).is_empty());
    assert_eq!(last(&a), None);
    // Keyboard: down to Berlin, Space selects it.
    key(&mut a, Key::Down, Mods::NONE);
    key(&mut a, Key::Char(' '), Mods::NONE);
    assert_eq!(last(&a).as_deref(), Some("navigation: selected [berlin]"));
    // Pointer: a press on the first row selects it (the group), at the
    // pointer, on what the last frame drew.
    assert!(!crate::view::View::dry_hit_map(&a).is_empty());
    let Some(Overlay::Gallery(g)) = a.overlay() else {
        panic!("the gallery is open");
    };
    let (x, y) = g.first_row_point().expect("the frame recorded its rows");
    a.update(UiEvent::PointerMoved { x, y });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    });
    assert_eq!(
        last(&a).as_deref(),
        Some("navigation: selected [group, berlin]")
    );
    assert_eq!(kind(&a), Some(Kind::Gallery), "a press in the body stays");
    key(&mut a, Key::Escape, Mods::NONE);
    assert_eq!(kind(&a), None, "Esc closes the gallery");
}

#[test]
fn losing_plugin_views_clears_the_segments_and_regaining_them_follows_again() {
    let feat = |views_v1, plugins_v1| {
        UiEvent::Net(NetEvent::Features(DaemonFeatures {
            views_v1,
            plugins_v1,
            ..DaemonFeatures::default()
        }))
    };
    let has = |fx: &[Effect], want: fn(&NetCmd) -> bool| {
        fx.iter().any(|e| matches!(e, Effect::Net(c) if want(c)))
    };
    let subscribes = |c: &NetCmd| matches!(c, NetCmd::Subscribe(Topic::Plugins));
    let unsubscribes = |c: &NetCmd| matches!(c, NetCmd::Unsubscribe(Topic::Plugins));
    let segments = |a: &App| {
        a.widget_chips()
            .iter()
            .filter(|c| c.kind == widgets::Kind::Plugin)
            .count()
    };
    // Which feature is lost: plugins alone, or the whole view stream.
    for (lost_views, lost_plugins) in [(true, false), (false, true)] {
        let mut a = app();
        a.update(feat(true, true));
        a.update(UiEvent::Net(NetEvent::View {
            topic: Topic::Plugins,
            epoch: 1,
            rev: 1,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Plugins(demo::widgets::plugins()),
        }));
        assert_eq!(segments(&a), 2, "segments are visible to start with");
        let fx = a.update(feat(lost_views, lost_plugins));
        assert_eq!(
            segments(&a),
            0,
            "views {lost_views}, plugins {lost_plugins}: the old segments are gone"
        );
        assert!(has(&fx, unsubscribes), "and the topic is unfollowed");
        let fx = a.update(feat(true, true));
        assert!(has(&fx, subscribes), "regaining the feature follows again");
        assert_eq!(segments(&a), 0, "until the daemon publishes fresh ones");
    }
}

#[test]
fn widget_bodies_reach_the_chips_and_their_absence_is_tolerated() {
    let mut a = app();
    assert!(a.widget_chips().is_empty(), "no topic, no chip");
    let body = |topic, body| {
        UiEvent::Net(NetEvent::View {
            topic,
            epoch: 1,
            rev: 1,
            stale: None,
            stale_since_ms: None,
            body,
        })
    };
    a.update(body(
        Topic::Weather,
        ViewBody::Weather(Some(demo::widgets::weather())),
    ));
    a.update(body(Topic::Usage, ViewBody::Usage(demo::widgets::usage())));
    a.update(body(
        Topic::Metrics,
        ViewBody::Metrics(MetricsFacts {
            targets: vec![MetricTarget {
                name: "n".into(),
                health: Health::Up,
                samples: 1,
                ..MetricTarget::default()
            }],
            ..MetricsFacts::default()
        }),
    ));
    let chips = a.widget_chips();
    let text = |k| chips.iter().find(|c| c.kind == k).map(|c| c.text.clone());
    assert_eq!(
        text(widgets::Kind::Weather).as_deref(),
        Some("14\u{b0}C partly cloudy")
    );
    assert_eq!(text(widgets::Kind::Usage).as_deref(), Some("codex 7d 95%"));
    assert_eq!(text(widgets::Kind::Metrics).as_deref(), Some("metrics 1/1"));
    // Weather turned off at the daemon: a body with no reading takes the chip away.
    a.update(UiEvent::Net(NetEvent::View {
        topic: Topic::Weather,
        epoch: 1,
        rev: 2,
        stale: None,
        stale_since_ms: None,
        body: ViewBody::Weather(None),
    }));
    assert!(
        a.widget_chips()
            .iter()
            .all(|c| c.kind != widgets::Kind::Weather)
    );
    // And a topic that ends is forgotten.
    a.update(UiEvent::Net(NetEvent::ViewGone {
        topic: Topic::Usage,
    }));
    assert!(
        a.widget_chips()
            .iter()
            .all(|c| c.kind != widgets::Kind::Usage)
    );
}

#[test]
fn the_key_lock_is_a_chip_that_is_never_shed() {
    let mut a = app();
    act(&mut a, UiAction::NewSession);
    assert!(
        a.widget_chips()
            .iter()
            .all(|c| c.kind != widgets::Kind::Lock)
    );
    act(&mut a, UiAction::ToggleKeyLock);
    assert!(
        a.widget_chips()
            .iter()
            .any(|c| c.kind == widgets::Kind::Lock)
    );
}

#[test]
fn the_wheel_scrolls_a_surface_and_does_not_reach_the_page() {
    let mut a = app();
    act(&mut a, UiAction::OpenKeymap);
    let g = a.surface_geom().expect("geometry");
    a.update(UiEvent::PointerMoved {
        x: g.body.x + 20.0,
        y: g.body.y + g.body.h / 2.0,
    });
    a.update(UiEvent::Wheel {
        dx: 0.0,
        dy: -1.0,
        pixels: false,
    });
    let Some(Overlay::Keymap(k)) = a.overlay() else {
        panic!("keymap")
    };
    assert_eq!(k.top, 3, "a notch is three rows");
    a.update(UiEvent::Wheel {
        dx: 0.0,
        dy: 1.0,
        pixels: false,
    });
    let Some(Overlay::Keymap(k)) = a.overlay() else {
        panic!("keymap")
    };
    assert_eq!(k.top, 0);
}

#[test]
fn a_press_outside_the_box_closes_it_and_a_press_inside_does_not() {
    let mut a = app();
    act(&mut a, UiAction::OpenKeymap);
    let g = a.surface_geom().expect("geometry");
    // Inside the box, on its background: swallowed.
    a.update(UiEvent::PointerMoved {
        x: g.panel.x + g.panel.w / 2.0,
        y: g.header.y + 4.0,
    });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    });
    assert_eq!(kind(&a), Some(Kind::Keymap));
    // Outside it (over the scrim): closes.
    a.update(UiEvent::PointerMoved { x: 3.0, y: 3.0 });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    });
    assert_eq!(kind(&a), None);
}

#[test]
fn a_saved_configuration_is_what_the_next_change_starts_from() {
    let mut a = app();
    let cfg = crate::shell::ClientConfig {
        theme: Some("nord".into()),
        keybinds: vec![("toggle-sidebar".into(), "Ctrl Alt s".into())],
        ..Default::default()
    };
    a.set_prefs(cfg);
    let mut fx = Vec::new();
    a.apply_change(Change::CopyOnSelect(true), &mut fx);
    let saved = persisted(&fx)[0];
    assert_eq!(
        saved.theme.as_deref(),
        Some("nord"),
        "what the file said is kept"
    );
    assert_eq!(saved.keybinds.len(), 1, "so are the user's keybinds");
    assert!(saved.copy_on_select);
}

fn notifications_view(epoch: u64, rev: u64, ids: &[i64]) -> UiEvent {
    UiEvent::Net(NetEvent::View {
        topic: Topic::Notifications,
        epoch,
        rev,
        stale: Some(false),
        stale_since_ms: None,
        body: ViewBody::Notifications(crate::net::views::NotificationsData {
            items: ids
                .iter()
                .map(|id| crate::net::views::NotificationData {
                    id: *id,
                    kind: "warn".into(),
                    title: format!("note-{id}"),
                    body: "body".into(),
                    worktree: None,
                    repo: None,
                    url: Some("javascript:alert(1)".into()),
                    created_at: 10,
                    read: false,
                })
                .collect(),
            unread: u32::try_from(ids.len()).unwrap_or(0),
            truncated: false,
        }),
    })
}

fn toasted(a: &App, needle: &str) -> usize {
    a.surfaces
        .toasts
        .items()
        .iter()
        .filter(|t| t.text.contains(needle))
        .count()
}

#[test]
fn a_daemon_notification_toasts_once_across_reconnects_and_resubscribes() {
    let mut a = app();
    a.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        notifications_v1: true,
        ..Default::default()
    })));
    // What the daemon already held when this client connected is not news.
    a.update(notifications_view(1, 1, &[1, 2]));
    assert_eq!(toasted(&a, "note-"), 0, "the first list is the baseline");
    a.update(notifications_view(1, 2, &[1, 2, 3]));
    assert_eq!(toasted(&a, "note-3"), 1, "a new one toasts");
    // The same list again from a new connection (epoch), a topic that ended
    // and began again, and a repeat of the revision: nothing more.
    a.update(notifications_view(2, 1, &[1, 2, 3]));
    a.update(UiEvent::Net(NetEvent::ViewGone {
        topic: Topic::Notifications,
    }));
    a.update(notifications_view(3, 1, &[1, 2, 3]));
    a.update(notifications_view(3, 1, &[1, 2, 3]));
    assert_eq!(toasted(&a, "note-3"), 1, "still once");
    assert_eq!(toasted(&a, "note-1") + toasted(&a, "note-2"), 0);
    a.update(notifications_view(3, 2, &[1, 2, 3, 4]));
    assert_eq!(toasted(&a, "note-4"), 1);
    assert_eq!(
        a.surfaces.inbox.len(),
        4,
        "one row per id, never a duplicate"
    );
}

#[test]
fn a_refused_notifications_topic_turns_every_control_off_and_says_how_to_fix_it() {
    let mut a = app();
    a.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        notifications_v1: true,
        ..Default::default()
    })));
    a.update(notifications_view(1, 1, &[7]));
    a.update(UiEvent::Net(NetEvent::Notice(
        "refused (forbidden_topic:notifications): denied".into(),
    )));
    let reason = a.notification_reason().expect("refused");
    assert!(reason.contains("--allow-topic notifications"), "{reason}");
    act(&mut a, UiAction::OpenInbox);
    for k in [Key::Enter, Key::Char('m')] {
        let fx = key(&mut a, k, Mods::NONE);
        assert!(
            nets(&fx).iter().all(|c| !matches!(
                c,
                NetCmd::NotificationRead { .. } | NetCmd::NotificationReadAll { .. }
            )),
            "{k:?}: {fx:?}"
        );
        assert!(!fx.iter().any(|e| matches!(e, Effect::OpenUrl(_))));
    }
    // A good body again lifts the refusal.
    a.update(notifications_view(1, 2, &[7]));
    assert_eq!(a.notification_reason(), None);
}

#[test]
fn a_help_fetch_that_fails_says_so_keeps_the_core_and_can_be_tried_again() {
    let mut a = app();
    act(&mut a, UiAction::OpenHelp);
    // The desktop client embeds every page and never asks for more.
    assert!(!a.help_fetching);
    let Some(Overlay::Help(h)) = a.surfaces.overlay.as_mut() else {
        panic!("help is open")
    };
    h.begin_loading();
    a.help_fetching = true;
    a.on_help_pages(Err("the server answered 404".into()));
    assert!(!a.help_fetching, "free to try again");
    let Some(Overlay::Help(h)) = a.surfaces.overlay.as_ref() else {
        panic!("help stays open")
    };
    assert!(
        !h.loading && !h.cat.is_empty(),
        "the pages in hand still work"
    );
    assert!(
        a.surfaces
            .toasts
            .items()
            .iter()
            .any(|t| t.text.contains("could not be loaded") && t.text.contains("404"))
    );
    // An empty bundle changes nothing and says nothing.
    let toasts = a.surfaces.toasts.items().len();
    a.on_help_pages(Ok(Vec::new()));
    assert_eq!(a.surfaces.toasts.items().len(), toasts);
}

mod clocks;
