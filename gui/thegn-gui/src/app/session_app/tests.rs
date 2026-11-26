//! The session model through the app's front door: actions become ops, the
//! model's panes become attached panes, and nothing reaches a session an
//! observer pane does not own.

use super::*;
use crate::actions::UiAction;
use crate::app::{PointerButton, UiEvent};
use crate::demo;
use crate::net::{NetEvent, PaneStatus};
use crate::theme::Theme;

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

fn nets(fx: &[Effect]) -> Vec<&NetCmd> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Net(c) => Some(c),
            _ => None,
        })
        .collect()
}

/// A shell with `n` panes in one tab.
fn panes(n: usize) -> App {
    let mut a = app();
    act(&mut a, UiAction::NewSession);
    for _ in 1..n {
        act(&mut a, UiAction::SplitRight);
    }
    a
}

fn wt(a: &App, dir: &str) -> String {
    a.worktrees
        .iter()
        .map(|w| w.path.clone())
        .find(|p| p.ends_with(dir))
        .unwrap()
}

#[test]
fn every_tab_belongs_to_the_group_of_its_worktree_and_the_tab_bar_shows_that_group() {
    let mut a = app();
    act(&mut a, UiAction::AttachSession("build-7f3a".into()));
    act(&mut a, UiAction::AttachSession("agent-2c91".into()));
    assert_eq!(
        a.tabs.len(),
        2,
        "two sessions of merry-stream: two tabs of one group"
    );
    act(&mut a, UiAction::AttachSession("logs-55e0".into()));
    assert_eq!(
        a.tabs.len(),
        1,
        "quiet-river is another group: its own tab bar"
    );
    let model = a.session_model();
    assert_eq!(model.groups.len(), 2);
    assert!(
        model
            .groups
            .iter()
            .all(|g| g.path.contains("merry-stream") || g.path.contains("quiet-river"))
    );
    assert!(model.validate().is_ok());
    // Back to the first worktree: its two tabs return.
    act(&mut a, UiAction::AttachSession("build-7f3a".into()));
    assert_eq!(a.tabs.len(), 2);
}

#[test]
fn a_new_pane_is_a_session_op_and_attaches_only_what_is_shown() {
    let mut a = app();
    let fx = act(&mut a, UiAction::NewSession);
    assert!(matches!(
        nets(&fx).first(),
        Some(NetCmd::Open { pane: 1, .. })
    ));
    let fx = act(&mut a, UiAction::NewSession);
    let opens = nets(&fx)
        .iter()
        .filter(|c| matches!(c, NetCmd::Open { .. }))
        .count();
    assert_eq!(opens, 1, "the new tab's pane, once");
    // Switching tabs attaches nothing again.
    let fx = act(&mut a, UiAction::SwitchTab(0));
    assert!(
        nets(&fx)
            .iter()
            .all(|c| !matches!(c, NetCmd::Open { .. } | NetCmd::Attach { .. }))
    );
    assert_eq!(
        a.session_model().rev,
        2,
        "tab switches are this client's own: no op"
    );
}

#[test]
fn the_pane_session_the_driver_reports_is_recorded_in_the_model() {
    let mut a = panes(1);
    let id = a.tabs[0].focus;
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane: id,
        session: "s-7".into(),
    }));
    let slot = a
        .session_model()
        .pane(id)
        .and_then(|(_, t)| t.panes.get(&id))
        .unwrap();
    assert_eq!(slot.session.as_deref(), Some("s-7"));
}

#[test]
fn close_is_a_pane_in_a_split_tab_and_the_tab_otherwise() {
    let mut a = panes(3);
    act(&mut a, UiAction::Close);
    assert_eq!(a.tabs[0].tree.pane_ids().len(), 2);
    act(&mut a, UiAction::Close);
    act(&mut a, UiAction::Close);
    assert!(
        a.tabs.is_empty() && a.panes.is_empty(),
        "the last pane of the last tab closes the group"
    );
    assert!(a.session_model().groups.is_empty());
    assert_eq!(a.focus, Focus::Sidebar);
}

#[test]
fn closing_never_kills_a_process() {
    let mut a = panes(2);
    let fx = act(&mut a, UiAction::Close);
    assert!(nets(&fx).iter().any(|c| matches!(c, NetCmd::Detach { .. })));
    assert!(
        nets(&fx).iter().all(|c| !matches!(c, NetCmd::Kill { .. })),
        "closing a view is not ending the program"
    );
}

#[test]
fn resize_grows_the_focused_pane_and_asks_the_pty_for_its_new_size() {
    let mut a = panes(2);
    let focus = a.tabs[0].focus;
    for id in a.tabs[0].tree.pane_ids() {
        a.update(UiEvent::Net(NetEvent::PaneSession {
            pane: id,
            session: format!("s{id}"),
        }));
    }
    a.take_damage();
    let before = a.content_of(focus).unwrap().w;
    let fx = act(&mut a, UiAction::ResizePane(Move::Left));
    assert!(
        a.content_of(focus).unwrap().w > before,
        "the focused pane (the right one) grew leftward"
    );
    let resized = nets(&fx)
        .iter()
        .filter(|c| matches!(c, NetCmd::Resize { .. }))
        .count();
    assert_eq!(resized, 2, "both panes of the pair are told");
}

#[test]
fn swap_trades_places_and_leaves_focus_on_the_same_pane() {
    let mut a = panes(2);
    let ids = a.tabs[0].tree.pane_ids();
    let focus = a.tabs[0].focus;
    act(&mut a, UiAction::SwapPane(Move::Left));
    let after = a.tabs[0].tree.pane_ids();
    assert_eq!(after, [ids[1], ids[0]]);
    assert_eq!(a.tabs[0].focus, focus);
    // Nothing to the right of the right-hand pane: no change, no complaint.
    let rev = a.session_model().rev;
    act(&mut a, UiAction::SwapPane(Move::Down));
    assert_eq!(a.session_model().rev, rev);
}

#[test]
fn zoom_shows_one_pane_per_client_and_the_model_never_hears_of_it() {
    let mut a = panes(3);
    let rev = a.session_model().rev;
    act(&mut a, UiAction::Zoom);
    assert_eq!(
        a.layout().panes.len(),
        1,
        "the focused pane fills the center"
    );
    assert!(a.sidebar_visible);
    act(&mut a, UiAction::Zoom);
    assert_eq!(a.layout().panes.len(), 1);
    assert!(
        a.layout().sidebar.is_none(),
        "fullscreen: the side zones step away"
    );
    act(&mut a, UiAction::Zoom);
    assert_eq!(a.layout().panes.len(), 3);
    assert!(a.layout().sidebar.is_some());
    assert_eq!(a.session_model().rev, rev);
}

#[test]
fn new_pane_splits_the_longer_side() {
    let mut a = app();
    a.sidebar_visible = false;
    a.panel_visible = false;
    act(&mut a, UiAction::NewSession);
    act(&mut a, UiAction::NewPane);
    let wide = a
        .layout()
        .panes
        .iter()
        .map(|p| p.content.x)
        .collect::<Vec<_>>();
    assert!(
        wide[0] != wide[1],
        "a wide pane splits side by side: {wide:?}"
    );
    // A tall pane splits top and bottom.
    let mut a = app();
    a.update(UiEvent::Resized {
        width: 700,
        height: 1400,
    });
    a.sidebar_visible = false;
    a.panel_visible = false;
    act(&mut a, UiAction::NewSession);
    act(&mut a, UiAction::NewPane);
    let ys = a
        .layout()
        .panes
        .iter()
        .map(|p| p.content.y)
        .collect::<Vec<_>>();
    assert!(ys[0] != ys[1], "a tall pane splits top over bottom: {ys:?}");
}

#[test]
fn worktrees_and_projects_step_through_the_sidebars_order() {
    let mut a = app();
    let first = a.panel_worktree().unwrap();
    act(&mut a, UiAction::NextWorktree);
    let second = a.panel_worktree().unwrap();
    assert_ne!(first, second);
    act(&mut a, UiAction::PrevWorktree);
    assert_eq!(a.panel_worktree(), Some(first.clone()));
    act(&mut a, UiAction::PrevWorktree);
    assert!(a.panel_worktree().is_some_and(|w| w != first), "it wraps");
    // Projects: the first worktree of the next repo.
    let root = |a: &App| {
        a.worktrees
            .iter()
            .find(|w| Some(&w.path) == a.panel_worktree().as_ref())
            .map(|w| w.repo_root.clone())
    };
    let r0 = root(&a);
    act(&mut a, UiAction::NextProject);
    assert_ne!(root(&a), r0);
    act(&mut a, UiAction::PrevProject);
    assert_eq!(root(&a), r0);
}

#[test]
fn stepping_to_a_worktree_with_tabs_shows_them() {
    let mut a = app();
    act(&mut a, UiAction::AttachSession("logs-55e0".into()));
    act(&mut a, UiAction::AttachSession("build-7f3a".into()));
    let quiet = wt(&a, "quiet-river");
    a.select(RowKey::Worktree(quiet.clone()), &mut Vec::new());
    act(&mut a, UiAction::NextWorktree);
    act(&mut a, UiAction::PrevWorktree);
    assert_eq!(a.panel_worktree(), Some(quiet.clone()));
    assert_eq!(
        a.session.group().map(|g| g.path.clone()),
        Some(quiet),
        "and its tab bar with it"
    );
}

#[test]
fn attention_next_goes_to_the_pane_that_rang_out_of_sight() {
    let mut a = app();
    act(&mut a, UiAction::AttachSession("logs-55e0".into()));
    let logs = a.tabs[0].focus;
    act(&mut a, UiAction::AttachSession("build-7f3a".into()));
    let fx = act(&mut a, UiAction::AttentionNext);
    assert!(nets(&fx).is_empty());
    assert!(a.notice.as_deref().is_some_and(|n| n.contains("nothing")));
    a.update(UiEvent::Net(NetEvent::Term {
        pane: logs,
        event: thegn_term::events::TermEvent::Bell,
    }));
    assert!(a.panes[&logs].attention);
    act(&mut a, UiAction::AttentionNext);
    assert_eq!(a.focused().map(|p| p.id), Some(logs));
}

#[test]
fn terminals_are_their_own_region() {
    let mut a = app();
    act(&mut a, UiAction::AttachSession("build-7f3a".into()));
    let home = a.session.group().map(|g| g.id);
    let first = act(&mut a, UiAction::NewTerminal);
    assert_eq!(a.session.group().map(|g| g.kind), Some(GroupKind::Terminal));
    let first_pane = nets(&first).into_iter().find_map(|cmd| match cmd { NetCmd::Open { pane, worktree: None, .. } => Some(*pane), _ => None }).unwrap();
    a.update(UiEvent::Net(NetEvent::PaneSession { pane: first_pane, session: "terminal-returned-id".into() }));
    assert_eq!(a.session_model().pane(first_pane).and_then(|(_, tab)| tab.panes.get(&first_pane)).and_then(|slot| slot.session.as_deref()), Some("terminal-returned-id"), "the returned id is bound to the opened pane");
    let fx = act(&mut a, UiAction::NewTerminal);
    assert_eq!(
        a.tabs.len(),
        2,
        "a second terminal is another tab of the terminals"
    );
    assert!(matches!(
        nets(&fx).first(),
        Some(NetCmd::Open { worktree: None, .. })
    ));
    act(&mut a, UiAction::ToggleRegion);
    assert_eq!(a.session.group().map(|g| g.id), home, "back where it was");
    act(&mut a, UiAction::ToggleRegion);
    assert_eq!(a.session.group().map(|g| g.kind), Some(GroupKind::Terminal));
}

#[test]
fn a_tool_tab_asks_for_its_program_by_name() {
    let mut a = app();
    act(&mut a, UiAction::AttachSession("build-7f3a".into()));
    let fx = act(&mut a, UiAction::OpenLazygit);
    assert!(
        matches!(nets(&fx).first(), Some(NetCmd::Open { kind: OpenKind::Tool(ToolKind::Lazygit), worktree: Some(w), .. }) if w.ends_with("merry-stream")),
        "{:?}",
        nets(&fx)
    );
    let slot = a
        .session_model()
        .tab(a.tabs[a.active].id.unwrap())
        .map(|(_, t)| t.panes.values().next().cloned().unwrap())
        .unwrap();
    assert_eq!(slot.tool.as_deref(), Some("lazygit"));
}

#[test]
fn lazygit_and_editor_open_results_bind_the_returned_session_to_the_requesting_pane() {
    for (action, expected) in [(UiAction::OpenLazygit, "lazygit"), (UiAction::OpenEditor, "editor")] {
        let mut a = app();
        act(&mut a, UiAction::AttachSession("build-7f3a".into()));
        let fx = act(&mut a, action);
        let pane = nets(&fx).into_iter().find_map(|cmd| match cmd {
            NetCmd::Open { pane, kind: OpenKind::Tool(tool), .. } if tool.name() == expected => Some(*pane),
            _ => None,
        }).expect("the tool opens a pane");
        a.update(UiEvent::Net(NetEvent::PaneSession { pane, session: format!("returned-{expected}") }));
        let slot = a.session_model().pane(pane).and_then(|(_, tab)| tab.panes.get(&pane)).unwrap();
        assert_eq!(slot.session.as_deref(), Some(format!("returned-{expected}").as_str()));
        assert_eq!(slot.tool.as_deref(), Some(expected));
    }
}

#[test]
fn layout_presets_rearrange_the_panes_a_tab_has() {
    let mut a = panes(4);
    let ids = a.tabs[0].tree.pane_ids();
    for preset in LAYOUT_PRESETS {
        act(&mut a, UiAction::LayoutPreset((*preset).into()));
        let mut now = a.tabs[0].tree.pane_ids();
        now.sort_unstable();
        let mut want = ids.clone();
        want.sort_unstable();
        assert_eq!(now, want, "{preset} keeps every pane");
        assert_eq!(a.layout().panes.len(), 4);
    }
}

#[test]
fn a_layout_exports_to_the_clipboard_and_imports_back() {
    let mut a = panes(3);
    act(&mut a, UiAction::LayoutPreset("main-left".into()));
    let tree = a.tabs[0].tree.clone();
    let fx = act(&mut a, UiAction::ExportLayout);
    let text = fx
        .iter()
        .find_map(|e| {
            if let Effect::WriteClipboard(t) = e {
                Some(t.clone())
            } else {
                None
            }
        })
        .expect("copied");
    act(&mut a, UiAction::LayoutPreset("even-rows".into()));
    assert_ne!(a.tabs[0].tree, tree);
    let fx = act(&mut a, UiAction::ImportLayout);
    assert!(fx.iter().any(|e| matches!(e, Effect::ReadClipboard)));
    a.update(UiEvent::Paste(text));
    assert_eq!(a.tabs[0].tree, tree, "the layout came back exactly");
    // Rubbish is refused with a reason and the paste is not typed anywhere.
    act(&mut a, UiAction::ImportLayout);
    let fx = a.update(UiEvent::Paste("rm -rf".into()));
    assert!(nets(&fx).is_empty());
    assert!(
        a.notice
            .as_deref()
            .is_some_and(|n| n.contains("not applied"))
    );
}

#[test]
fn an_import_layout_nobody_answered_does_not_swallow_a_later_paste() {
    let mut a = panes(1);
    let id = a.tabs[0].focus;
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane: id,
        session: "s".into(),
    }));
    act(&mut a, UiAction::ImportLayout);
    a.layout_import = Some(Instant::now() - Duration::from_secs(10));
    let fx = a.update(UiEvent::Paste("ls".into()));
    assert!(matches!(nets(&fx).as_slice(), [NetCmd::Input { bytes, .. }] if bytes == b"ls"));
}

#[test]
fn a_splitter_drag_is_previewed_and_then_one_op() {
    let mut a = panes(2);
    for id in a.tabs[0].tree.pane_ids() {
        a.update(UiEvent::Net(NetEvent::PaneSession {
            pane: id,
            session: format!("s{id}"),
        }));
    }
    let rev = a.session_model().rev;
    let sp = a.layout().splitters[0].clone();
    a.update(UiEvent::PointerMoved {
        x: sp.line.x,
        y: 500.0,
    });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    for dx in [20.0, 60.0, 120.0] {
        a.update(UiEvent::PointerMoved {
            x: sp.line.x - dx,
            y: 500.0,
        });
        assert_eq!(
            a.session_model().rev,
            rev,
            "the model is untouched while the pointer moves"
        );
    }
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    });
    assert_eq!(
        a.session_model().rev,
        rev + 1,
        "one ApplyLayout for the whole drag"
    );
    assert_eq!(a.layout().splitters[0].line.x, sp.line.x - 120.0);
}

#[test]
fn the_session_is_saved_when_things_go_quiet_and_resumes_with_its_interactive_panes() {
    let mut a = panes(2);
    for id in a.tabs[0].tree.pane_ids() {
        a.update(UiEvent::Net(NetEvent::PaneSession {
            pane: id,
            session: format!("s{id}"),
        }));
    }
    assert!(
        a.next_deadline().is_some(),
        "a change is waiting to be saved"
    );
    let fx = a.update(UiEvent::Deadline {
        now: Instant::now() + Duration::from_secs(60),
    });
    let doc = fx
        .iter()
        .find_map(|e| {
            if let Effect::PersistSession(d) = e {
                Some(d.clone())
            } else {
                None
            }
        })
        .expect("saved");
    assert_eq!(a.next_deadline(), None, "no timer once it is written");
    // A new run resumes it: the panes attach again, the ones typed into interactively.
    let mut b = app();
    let fx = b.restore_session(&doc);
    assert_eq!(b.tabs.len(), 1);
    assert_eq!(b.tabs[0].tree.pane_ids(), a.tabs[0].tree.pane_ids());
    let attaches: Vec<_> = nets(&fx)
        .into_iter()
        .filter(|c| {
            matches!(
                c,
                NetCmd::Attach {
                    interactive: true,
                    ..
                }
            )
        })
        .collect();
    assert_eq!(attaches.len(), 2, "{:?}", nets(&fx));
    assert!(b.session_model().validate().is_ok());
    // A bad document changes nothing.
    let before = b.session_model().clone();
    assert!(b.restore_session("{\"model\": 7}").is_empty());
    assert_eq!(b.session_model(), &before);
}

/// A saved layout of two bound panes over `demo`'s first two sessions.
fn saved_layout() -> (String, Vec<PaneId>, Vec<String>) {
    let mut a = panes(2);
    let sessions: Vec<String> = demo::sessions().iter().take(2).map(|s| s.id.clone()).collect();
    let ids = a.tabs[0].tree.pane_ids();
    for (id, s) in ids.iter().zip(&sessions) {
        a.update(UiEvent::Net(NetEvent::PaneSession {
            pane: *id,
            session: s.clone(),
        }));
    }
    let fx = a.update(UiEvent::Deadline {
        now: Instant::now() + Duration::from_secs(60),
    });
    let doc = fx
        .iter()
        .find_map(|e| if let Effect::PersistSession(d) = e { Some(d.clone()) } else { None })
        .expect("saved");
    (doc, ids, sessions)
}

fn attaches(fx: &[Effect]) -> Vec<(String, bool)> {
    nets(fx)
        .into_iter()
        .filter_map(|c| match c {
            NetCmd::Attach { session, interactive, .. } => Some((session.clone(), *interactive)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_browser_layout_restores_only_panes_whose_sessions_the_daemon_lists() {
    let (doc, ids, sessions) = saved_layout();
    let mut b = app();
    b.update(UiEvent::Net(NetEvent::sessions(vec![demo::sessions()[0].clone()])));
    let (fx, dropped) = b.restore_session_for_sessions(&doc);
    assert_eq!(dropped, 1);
    assert_eq!(b.tabs.len(), 1);
    assert_eq!(b.tabs[0].tree.pane_ids(), vec![ids[0]], "the vanished pane's split collapsed");
    assert_eq!(attaches(&fx), vec![(sessions[0].clone(), true)], "{:?}", nets(&fx));
    assert!(
        !nets(&fx).iter().any(|c| matches!(c, NetCmd::Open { .. })),
        "nothing is opened in place of the vanished session"
    );
    assert!(b.session_model().validate().is_ok());
}

#[test]
fn an_interactive_pane_restores_interactive_and_an_observer_stays_one() {
    let (doc, ids, sessions) = saved_layout();
    let mut p: crate::app::session::PersistedSession = serde_json::from_str(&doc).unwrap();
    p.interactive = vec![ids[0]];
    let doc = serde_json::to_string(&p).unwrap();
    let mut b = app();
    let (fx, dropped) = b.restore_session_for_sessions(&doc);
    assert_eq!(dropped, 0);
    let mut got = attaches(&fx);
    got.sort();
    let mut want = vec![(sessions[0].clone(), true), (sessions[1].clone(), false)];
    want.sort();
    assert_eq!(got, want, "as saved, through the ordinary attach path");
}

#[test]
fn restored_same_program_sessions_attach_by_saved_id() {
    let mut a = panes(2);
    let pane_ids = a.tabs[0].tree.pane_ids();
    for (pane, session) in pane_ids.iter().zip(["test-9d0c", "build-7f3a"]) {
        a.update(UiEvent::Net(NetEvent::PaneSession { pane: *pane, session: session.into() }));
    }
    let fx = a.update(UiEvent::Deadline { now: Instant::now() + Duration::from_secs(60) });
    let doc = fx.iter().find_map(|event| match event { Effect::PersistSession(doc) => Some(doc.clone()), _ => None }).expect("saved layout");
    let mut restored = app();
    let fx = restored.restore_session(&doc);
    let mut got = attaches(&fx);
    got.sort();
    assert_eq!(got, vec![("build-7f3a".into(), true), ("test-9d0c".into(), true)]);
}

#[test]
fn a_layout_whose_sessions_are_all_gone_restores_to_an_empty_window_and_attaches_nothing() {
    let (doc, _, _) = saved_layout();
    let mut b = app();
    b.update(UiEvent::Net(NetEvent::sessions(Vec::new())));
    let (fx, dropped) = b.restore_session_for_sessions(&doc);
    assert_eq!(dropped, 2);
    assert!(b.tabs.is_empty());
    assert!(nets(&fx).iter().all(|c| !matches!(c, NetCmd::Attach { .. } | NetCmd::Open { .. })), "{:?}", nets(&fx));
    assert!(b.session_model().validate().is_ok());
}

#[test]
fn a_saved_layout_is_not_laid_over_panes_opened_while_the_daemon_greeted() {
    let (doc, _, _) = saved_layout();
    let mut b = panes(1);
    let before = b.session_model().clone();
    let (fx, dropped) = b.restore_session_for_sessions(&doc);
    assert!(fx.is_empty());
    assert_eq!(dropped, 0);
    assert_eq!(b.session_model(), &before);
}

#[test]
fn an_unusable_saved_layout_changes_nothing() {
    let mut b = app();
    let before = b.session_model().clone();
    let big = "x".repeat(300 * 1024);
    for doc in ["", "not json", "{\"version\":1}", big.as_str()] {
        let (fx, dropped) = b.restore_session_for_sessions(doc);
        assert!(fx.is_empty() && dropped == 0, "{doc:.20}");
        assert_eq!(b.session_model(), &before);
    }
}

#[test]
fn an_observer_is_never_typed_into_or_resized_by_session_actions() {
    let mut a = app();
    act(&mut a, UiAction::AttachSession("build-7f3a".into()));
    let mut all = Vec::new();
    for action in [
        UiAction::Zoom,
        UiAction::Zoom,
        UiAction::Zoom,
        UiAction::ResizePane(Move::Left),
        UiAction::LayoutPreset("grid".into()),
        UiAction::NextWorktree,
        UiAction::PrevWorktree,
        UiAction::AttentionNext,
    ] {
        all.extend(act(&mut a, action));
    }
    for c in nets(&all) {
        assert!(
            !matches!(c, NetCmd::Input { .. } | NetCmd::Resize { .. }),
            "{c:?}"
        );
    }
}

#[test]
fn tui_mode_leaves_the_session_exactly_as_it_was() {
    let mut a = panes(2);
    let model = a.session_model().clone();
    let (tabs, focus) = (a.tabs.len(), a.tabs[0].focus);
    act(&mut a, UiAction::EnterTuiMode);
    assert!(a.tui_active());
    assert_eq!(
        a.session_model(),
        &model,
        "the TUI's pane is outside the shared model"
    );
    a.update(UiEvent::Net(NetEvent::PaneStatus {
        pane: a.tui_pane().unwrap(),
        status: PaneStatus::Exited(Some(0)),
    }));
    assert!(!a.tui_active());
    assert_eq!((a.tabs.len(), a.tabs[0].focus), (tabs, focus));
    assert_eq!(a.session_model(), &model);
}
