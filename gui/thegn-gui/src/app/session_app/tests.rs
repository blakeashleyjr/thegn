//! The session model through the app's front door: actions become ops, the
//! model's panes become attached panes, and nothing reaches a session an
//! observer pane does not own.

use super::*;
use crate::actions::UiAction;
use crate::app::layout_restore::LayoutRestore;
use crate::app::session::{AuthorityEvent, NextIds, SessionAuthority, SessionHost};
use crate::app::{PointerButton, UiEvent};
use crate::demo;
use crate::net::{NetEvent, PaneStatus};
use crate::theme::Theme;
use std::cell::RefCell;
use std::rc::Rc;
use thegn_ui_core::center::Branch;
use thegn_ui_core::session::{ClientIds, OpError, OpRequest, Reply, SessionModel, SessionOp};

/// A shared authority whose subscriber sees only the newest delta. External
/// TUI operations update the model without delivering intermediate deltas;
/// the next native request therefore exercises SessionHost's snapshot repair.
struct LatestAuthority {
    model: Rc<RefCell<SessionModel>>,
    ids: ClientIds,
    queue: Vec<AuthorityEvent>,
}

impl SessionAuthority for LatestAuthority {
    fn client(&self) -> u64 {
        77
    }
    fn snapshot(&self) -> SessionModel {
        self.model.borrow().clone()
    }
    fn next_ids(&self) -> NextIds {
        let model = self.model.borrow();
        NextIds {
            group: model.next_group_id(),
            tab: model.next_tab_id(),
            pane: model.next_pane_id(),
        }
    }
    fn submit(&mut self, req: OpRequest) {
        match self.model.borrow_mut().apply_request(&mut self.ids, &req) {
            Ok(applied) => {
                if !applied.effects.authority.is_empty() {
                    self.queue
                        .push(AuthorityEvent::Effects(applied.effects.authority));
                }
                self.queue.push(match applied.reply {
                    Reply::Delta(delta) => AuthorityEvent::Delta(delta),
                    Reply::Ack(ack) => AuthorityEvent::Ack(ack),
                });
            }
            Err(rejected) => self.queue.push(AuthorityEvent::Rejected(rejected)),
        }
    }
    fn author(&mut self, op: SessionOp) -> Result<(), OpError> {
        let (effects, delta) = self.model.borrow_mut().apply_with_delta(&op)?;
        if !effects.authority.is_empty() {
            self.queue.push(AuthorityEvent::Effects(effects.authority));
        }
        if let Some(delta) = delta {
            self.queue.push(AuthorityEvent::Delta(delta));
        }
        Ok(())
    }
    fn drain(&mut self) -> Vec<AuthorityEvent> {
        std::mem::take(&mut self.queue)
    }
}

fn tui_apply_latest(model: &Rc<RefCell<SessionModel>>, op: SessionOp) {
    model.borrow_mut().apply(&op).unwrap();
}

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

fn install_tree(a: &mut App, tree: CenterTree) {
    let tab = a.tabs[0].id.unwrap();
    let model = a.session_model();
    let (_, source) = model.tab(tab).unwrap();
    let panes = client_slots(&source.panes);
    let focused = a.tabs[0].focus;
    let out = a
        .session
        .submit(SessionOp::ApplyLayout {
            tab,
            tree,
            panes,
            focused,
        })
        .unwrap();
    a.finish(out, &mut Vec::new());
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
fn native_pin_strip_resyncs_tui_changes_through_the_latest_shared_model() {
    let mut a = panes(2);
    let pane = a.tabs[0].focus;
    let tab_id = a.tabs[0].id.unwrap();
    let mut model = a.session.model().clone();
    model
        .groups
        .iter_mut()
        .flat_map(|group| &mut group.tabs)
        .find(|tab| tab.id == tab_id)
        .unwrap()
        .panes
        .get_mut(&pane)
        .unwrap()
        .session = Some("stable-pin-process".into());
    let shared = Rc::new(RefCell::new(model));
    a.session = SessionHost::with_authority(Box::new(LatestAuthority {
        model: shared.clone(),
        ids: ClientIds::new(),
        queue: Vec::new(),
    }));
    a.project();

    // Native controls use reducer operations and accepted authority results.
    for action in [
        UiAction::GrowStrip,
        UiAction::ToggleStrip,
        UiAction::ToggleStrip,
    ] {
        a.update(UiEvent::Action(action));
    }
    assert!(a.session.model().pin_strip_visible);
    assert!((a.session.model().pin_strip_ratio - 0.28).abs() < f32::EPSILON);

    // TUI promotion and strip changes land while native is disconnected.
    // Intermediate deltas are missed, but pane and process identities remain.
    tui_apply_latest(&shared, SessionOp::PromotePaneToPin { pane });
    tui_apply_latest(&shared, SessionOp::GrowPinStrip);
    tui_apply_latest(&shared, SessionOp::TogglePinStrip);
    tui_apply_latest(&shared, SessionOp::TogglePinStrip);
    assert_eq!(
        shared
            .borrow()
            .pins
            .iter()
            .map(|pin| pin.pane)
            .collect::<Vec<_>>(),
        [pane]
    );
    assert_eq!(
        shared.borrow().pins[0].slot.session.as_deref(),
        Some("stable-pin-process")
    );

    // The accepted native resize receives only a later delta. Snapshot repair
    // restores the TUI promotion and applies the native result.
    a.update(UiEvent::Action(UiAction::ShrinkStrip));
    assert!(a.session.model().pin_strip_visible);
    assert!((a.session.model().pin_strip_ratio - 0.28).abs() < f32::EPSILON);
    assert_eq!(
        a.session
            .model()
            .pins
            .iter()
            .map(|pin| pin.pane)
            .collect::<Vec<_>>(),
        [pane]
    );
    assert_eq!(
        a.session.model().pins[0].slot.session.as_deref(),
        Some("stable-pin-process")
    );
    assert!(a.layout().pin_panes.iter().any(|shown| shown.id == pane));

    // Native focus selects that stable pane. Unpin removes model membership
    // and kills its attached process once.
    let mut effects = Vec::new();
    a.focus_pin(pane, &mut effects);
    assert_eq!(a.session.pin_strip().selected, Some(pane));
    a.unpin(pane, &mut effects);
    assert!(a.session.model().pins.is_empty());
    assert_eq!(a.session.model().rev, shared.borrow().rev);
    assert_eq!(
        nets(&effects)
            .iter()
            .filter(
                |cmd| matches!(cmd, NetCmd::Kill { session } if session == "stable-pin-process")
            )
            .count(),
        1,
        "accepted unpin kills the stable process once"
    );
    assert!(
        !a.session
            .model()
            .groups
            .iter()
            .flat_map(|g| &g.tabs)
            .any(|tab| tab.panes.contains_key(&pane))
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
    let pane = a.tabs[0].focus;
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane,
        session: "ordinary-close-session".into(),
    }));
    let fx = act(&mut a, UiAction::Close);
    assert!(
        nets(&fx)
            .iter()
            .any(|c| matches!(c, NetCmd::Detach { pane: detached } if *detached == pane))
    );
    assert!(
        nets(&fx).iter().all(|c| !matches!(c, NetCmd::Kill { .. })),
        "closing a view is not ending the program"
    );
}

#[test]
fn promotion_keeps_the_existing_process_attached_to_the_model_pin() {
    let mut a = panes(2);
    let pane = a.tabs[0].focus;
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane,
        session: "promotion-session".into(),
    }));

    let fx = act(&mut a, UiAction::PinFocused);
    assert_eq!(
        a.session_model()
            .pins
            .iter()
            .find(|pin| pin.pane == pane)
            .and_then(|pin| pin.slot.session.as_deref()),
        Some("promotion-session"),
        "promotion retains the original model identity and session"
    );
    assert!(
        nets(&fx).iter().all(|cmd| {
            !matches!(cmd, NetCmd::Kill { .. })
                && !matches!(cmd, NetCmd::Detach { pane: detached } if *detached == pane)
        }),
        "promotion preserves the existing runtime instead of closing its process"
    );
}

#[test]
fn unpin_before_open_reply_kills_the_late_session_once() {
    let mut a = panes(2);
    let pane = a.tabs[0].focus;
    act(&mut a, UiAction::PinFocused);
    let unpin = act(&mut a, UiAction::Unpin);
    assert!(
        nets(&unpin)
            .iter()
            .all(|cmd| !matches!(cmd, NetCmd::Kill { .. }))
    );

    let late = a.update(UiEvent::Net(NetEvent::PaneSession {
        pane,
        session: "late-open-session".into(),
    }));
    assert_eq!(
        nets(&late)
            .iter()
            .filter(|cmd| matches!(cmd, NetCmd::Kill { session } if session == "late-open-session"))
            .count(),
        1,
        "the open reply for a removed model pin is killed once"
    );
    assert!(!a.session_model().owns_pane(pane));
}

#[test]
fn restoring_a_saved_pin_attaches_its_saved_session() {
    let mut a = panes(2);
    let pane = a.tabs[0].focus;
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane,
        session: "saved-pin-session".into(),
    }));
    act(&mut a, UiAction::PinFocused);
    let saved = a
        .update(UiEvent::Deadline {
            now: Instant::now() + Duration::from_secs(60),
        })
        .into_iter()
        .find_map(|effect| match effect {
            Effect::PersistSession(doc) => Some(doc),
            _ => None,
        })
        .expect("pin model is saved");

    let mut restored = app();
    restored.update(UiEvent::Net(NetEvent::sessions(roster(&[
        "saved-pin-session",
    ]))));
    let (fx, dropped) = restored.restore_session_for_sessions(&saved);
    assert_eq!(
        dropped, 1,
        "the unbound pane beside the pin is not reopened"
    );
    assert!(
        nets(&fx).iter().any(|cmd| matches!(cmd,
            NetCmd::Attach { pane: attached, session, .. }
                if *attached == pane && session == "saved-pin-session"
        )),
        "the saved pin is materialized through the usual attach path"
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
fn summon_worktree_goes_to_the_nth_visible_worktree() {
    let mut a = app();
    let second = a
        .rows
        .iter()
        .filter_map(|row| match &row.key {
            RowKey::Worktree(path) => Some(path.clone()),
            _ => None,
        })
        .nth(1)
        .unwrap();
    act(&mut a, UiAction::SummonWorktree(2));
    assert_eq!(a.panel_worktree(), Some(second));
    let current = a.panel_worktree();
    act(&mut a, UiAction::SummonWorktree(9));
    assert_eq!(a.panel_worktree(), current);
}

#[test]
fn summon_project_goes_to_the_nth_project() {
    let mut a = app();
    let second = a
        .rows
        .iter()
        .filter_map(|row| match &row.key {
            RowKey::Repo(root) => Some(root.clone()),
            _ => None,
        })
        .nth(1)
        .unwrap();
    act(&mut a, UiAction::SummonProject(2));
    let current_root = a
        .worktrees
        .iter()
        .find(|w| Some(&w.path) == a.panel_worktree().as_ref())
        .map(|w| w.repo_root.clone());
    assert_eq!(current_root, Some(second));
}

#[test]
fn summon_pin_focuses_the_first_pin_in_pin_strip_order() {
    let mut a = app();
    act(&mut a, UiAction::NewSession);
    act(&mut a, UiAction::PinFocused);
    let first = a.session_pin_strip().panes[0];
    act(&mut a, UiAction::NewSession);
    act(&mut a, UiAction::PinFocused);

    act(&mut a, UiAction::SummonPin(1));

    assert_eq!(a.input_target_id(), Some(first));
    assert_eq!(a.session_pin_strip().selected, Some(first));
}

#[test]
fn composite_dispatches_actions_in_order() {
    let mut a = app();
    let effects = act(
        &mut a,
        UiAction::Composite(vec![UiAction::CycleLatency, UiAction::ToggleRecorder]),
    );

    assert!(matches!(
        effects.as_slice(),
        [Effect::CycleLatency, Effect::ToggleRecorder]
    ));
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
    let first_pane = nets(&first)
        .into_iter()
        .find_map(|cmd| match cmd {
            NetCmd::Open {
                pane,
                worktree: None,
                ..
            } => Some(*pane),
            _ => None,
        })
        .unwrap();
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane: first_pane,
        session: "terminal-returned-id".into(),
    }));
    assert_eq!(
        a.session_model()
            .pane(first_pane)
            .and_then(|(_, tab)| tab.panes.get(&first_pane))
            .and_then(|slot| slot.session.as_deref()),
        Some("terminal-returned-id"),
        "the returned id is bound to the opened pane"
    );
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
    for (action, expected) in [
        (UiAction::OpenLazygit, "lazygit"),
        (UiAction::OpenEditor, "editor"),
    ] {
        let mut a = app();
        act(&mut a, UiAction::AttachSession("build-7f3a".into()));
        let fx = act(&mut a, action);
        let pane = nets(&fx)
            .into_iter()
            .find_map(|cmd| match cmd {
                NetCmd::Open {
                    pane,
                    kind: OpenKind::Tool(tool),
                    ..
                } if tool.name() == expected => Some(*pane),
                _ => None,
            })
            .expect("the tool opens a pane");
        a.update(UiEvent::Net(NetEvent::PaneSession {
            pane,
            session: format!("returned-{expected}"),
        }));
        let slot = a
            .session_model()
            .pane(pane)
            .and_then(|(_, tab)| tab.panes.get(&pane))
            .unwrap();
        assert_eq!(
            slot.session.as_deref(),
            Some(format!("returned-{expected}").as_str())
        );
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
    // Pastes travel as their own frame (THE-2501), never as typed input.
    assert!(matches!(nets(&fx).as_slice(), [NetCmd::Paste { text, .. }] if text == "ls"));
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
fn a_pinned_leading_pane_drag_commits_source_weights_and_unpin_restores_them() {
    let mut a = panes(3);
    let ids = a.tabs[0].tree.pane_ids();
    install_tree(
        &mut a,
        CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::single(ids[0]),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::single(ids[1]),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::single(ids[2]),
                },
            ],
        },
    );
    let pinned = ids[0];
    a.session.pin_strip_mut().pin(pinned);
    let before = a.tabs[0].tree.clone();
    let splitter = a.layout().splitters[0].clone();
    let (press_x, press_y) = (splitter.line.x, splitter.line.y + splitter.line.h / 2.0);
    a.update(UiEvent::PointerMoved {
        x: press_x,
        y: press_y,
    });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    let pos = splitter.span.0 + (splitter.span.1 - splitter.span.0) * 0.65;
    let (move_x, move_y) = if splitter.dir == Dir::Row {
        (pos, press_y)
    } else {
        (press_x, pos)
    };
    a.update(UiEvent::PointerMoved {
        x: move_x,
        y: move_y,
    });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    });

    assert_ne!(
        a.tabs[0].tree, before,
        "release commits authoritative layout weights"
    );
    let dragged = a.tabs[0].tree.clone();
    a.session.pin_strip_mut().unpin(pinned);
    assert_eq!(
        a.layout()
            .panes
            .iter()
            .map(|pane| pane.id)
            .collect::<Vec<_>>(),
        dragged.pane_ids()
    );
    assert_eq!(
        a.tabs[0].tree, dragged,
        "unpin retains the dragged source weights"
    );
}

#[test]
fn pointer_drag_after_pin_collapses_a_nested_split_back_to_its_source_weights() {
    let mut a = panes(4);
    let ids = a.tabs[0].tree.pane_ids();
    install_tree(
        &mut a,
        CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::single(ids[0]),
                },
                Branch {
                    weight: 2.0,
                    child: CenterTree::Split {
                        dir: Dir::Row,
                        children: vec![
                            Branch {
                                weight: 1.0,
                                child: CenterTree::single(ids[1]),
                            },
                            Branch {
                                weight: 1.0,
                                child: CenterTree::single(ids[2]),
                            },
                            Branch {
                                weight: 1.0,
                                child: CenterTree::single(ids[3]),
                            },
                        ],
                    },
                },
            ],
        },
    );
    let pinned = ids[0];
    a.session.pin_strip_mut().pin(pinned);
    let splitter = a
        .layout()
        .splitters
        .iter()
        .find(|s| s.dir == Dir::Row)
        .unwrap()
        .clone();
    assert!(
        splitter.path.is_empty(),
        "the nested split is the displayed root after pinning"
    );
    let (press_x, press_y) = (splitter.line.x, splitter.line.y + splitter.line.h / 2.0);
    a.update(UiEvent::PointerMoved {
        x: press_x,
        y: press_y,
    });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    let pos = splitter.span.0 + (splitter.span.1 - splitter.span.0) * 0.65;
    a.update(UiEvent::PointerMoved { x: pos, y: press_y });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    });

    let dragged = a.tabs[0].tree.clone();
    let CenterTree::Split { children, .. } = &dragged else {
        panic!("outer source split remains");
    };
    let CenterTree::Split {
        children: nested, ..
    } = &children[1].child
    else {
        panic!("nested source split remains");
    };
    // f32 products: equal within rounding, not bit for bit.
    let weights: Vec<f32> = nested.iter().map(|branch| branch.weight).collect();
    assert!(
        weights.len() == 3
            && weights
                .iter()
                .zip([1.3f32, 0.7, 1.0])
                .all(|(got, want)| (got - want).abs() < 1e-4),
        "{weights:?}"
    );
    assert_eq!(
        children
            .iter()
            .map(|branch| branch.weight)
            .collect::<Vec<_>>(),
        [1.0, 2.0]
    );
    a.session.pin_strip_mut().unpin(pinned);
    assert_eq!(
        a.layout()
            .panes
            .iter()
            .map(|pane| pane.id)
            .collect::<Vec<_>>(),
        ids
    );
    assert_eq!(
        a.tabs[0].tree, dragged,
        "unpin exposes the updated nested weights"
    );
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
    let ids: Vec<String> = a.tabs[0]
        .tree
        .pane_ids()
        .iter()
        .map(|id| format!("s{id}"))
        .collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    b.update(UiEvent::Net(NetEvent::sessions(roster(&ids))));
    let (fx, dropped) = b.restore_session_for_sessions(&doc);
    assert_eq!(dropped, 0);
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
}

/// A roster naming exactly `ids`.
fn roster(ids: &[&str]) -> Vec<thegn_client::SessionInfo> {
    ids.iter()
        .map(|id| thegn_client::SessionInfo {
            id: (*id).to_string(),
            ..Default::default()
        })
        .collect()
}

/// A saved layout of two bound panes over `demo`'s first two sessions.
fn saved_layout() -> (String, Vec<PaneId>, Vec<String>) {
    let mut a = panes(2);
    let sessions: Vec<String> = demo::sessions()
        .iter()
        .take(2)
        .map(|s| s.id.clone())
        .collect();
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
        .find_map(|e| {
            if let Effect::PersistSession(d) = e {
                Some(d.clone())
            } else {
                None
            }
        })
        .expect("saved");
    (doc, ids, sessions)
}

fn attaches(fx: &[Effect]) -> Vec<(String, bool)> {
    nets(fx)
        .into_iter()
        .filter_map(|c| match c {
            NetCmd::Attach {
                session,
                interactive,
                ..
            } => Some((session.clone(), *interactive)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_browser_layout_restores_only_panes_whose_sessions_the_daemon_lists() {
    let (doc, ids, sessions) = saved_layout();
    let mut b = app();
    b.update(UiEvent::Net(NetEvent::sessions(vec![
        demo::sessions()[0].clone(),
    ])));
    let (fx, dropped) = b.restore_session_for_sessions(&doc);
    assert_eq!(dropped, 1);
    assert_eq!(b.tabs.len(), 1);
    assert_eq!(
        b.tabs[0].tree.pane_ids(),
        vec![ids[0]],
        "the vanished pane's split collapsed"
    );
    assert_eq!(
        attaches(&fx),
        vec![(sessions[0].clone(), true)],
        "{:?}",
        nets(&fx)
    );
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
        a.update(UiEvent::Net(NetEvent::PaneSession {
            pane: *pane,
            session: session.into(),
        }));
    }
    let fx = a.update(UiEvent::Deadline {
        now: Instant::now() + Duration::from_secs(60),
    });
    let doc = fx
        .iter()
        .find_map(|event| match event {
            Effect::PersistSession(doc) => Some(doc.clone()),
            _ => None,
        })
        .expect("saved layout");
    let mut restored = app();
    restored.update(UiEvent::Net(NetEvent::sessions(roster(&[
        "test-9d0c",
        "build-7f3a",
    ]))));
    let (fx, _) = restored.restore_session_for_sessions(&doc);
    let mut got = attaches(&fx);
    got.sort();
    assert_eq!(
        got,
        vec![("build-7f3a".into(), true), ("test-9d0c".into(), true)]
    );
}

#[test]
fn a_layout_whose_sessions_are_all_gone_restores_to_an_empty_window_and_attaches_nothing() {
    let (doc, _, _) = saved_layout();
    let mut b = app();
    b.update(UiEvent::Net(NetEvent::sessions(Vec::new())));
    let (fx, dropped) = b.restore_session_for_sessions(&doc);
    assert_eq!(dropped, 2);
    assert!(b.tabs.is_empty());
    assert!(
        nets(&fx)
            .iter()
            .all(|c| !matches!(c, NetCmd::Attach { .. } | NetCmd::Open { .. })),
        "{:?}",
        nets(&fx)
    );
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
    for doc in [
        "",
        "not json",
        "{\"version\":1}",
        "{\"model\": 7}",
        big.as_str(),
    ] {
        let (fx, dropped) = b.restore_session_for_sessions(doc);
        assert!(fx.is_empty() && dropped == 0, "{doc:.20}");
        assert_eq!(b.session_model(), &before);
    }
}

/// The document `a` would save now.
fn saved(a: &mut App) -> String {
    a.update(UiEvent::Deadline {
        now: Instant::now() + Duration::from_secs(60),
    })
    .into_iter()
    .find_map(|e| match e {
        Effect::PersistSession(doc) => Some(doc),
        _ => None,
    })
    .expect("saved")
}

/// A layout of `n` panes, the first `bound` of them on sessions `s0`, `s1`, …
fn layout_of(n: usize, bound: usize) -> String {
    let mut a = panes(n);
    for (i, pane) in a.tabs[0]
        .tree
        .pane_ids()
        .into_iter()
        .take(bound)
        .enumerate()
    {
        a.update(UiEvent::Net(NetEvent::PaneSession {
            pane,
            session: format!("s{i}"),
        }));
    }
    saved(&mut a)
}

/// A window that has just started with `doc` saved: no roster yet.
fn starting(doc: &str) -> (App, LayoutRestore) {
    let mut a = App::new(Theme::default(), false);
    a.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
    a.await_restore();
    (a, LayoutRestore::new(Some(doc.to_string())))
}

/// One network event, handled the way the shell's `drain_net` does.
fn drain(a: &mut App, r: &mut LayoutRestore, ev: NetEvent) -> Vec<Effect> {
    r.observe(&ev);
    let mut fx = a.update(UiEvent::Net(ev));
    fx.extend(a.restore_when_ready(r));
    fx
}

fn hello() -> NetEvent {
    NetEvent::Hello {
        server: "build-host-1".into(),
    }
}

fn opens(fx: &[Effect]) -> usize {
    nets(fx)
        .iter()
        .filter(|c| matches!(c, NetCmd::Open { .. } | NetCmd::OpenDrawer { .. }))
        .count()
}

#[test]
fn three_saved_panes_and_one_listed_session_restore_one_pane_and_one_notice() {
    let (mut b, mut r) = starting(&layout_of(3, 3));
    let mut fx = drain(&mut b, &mut r, hello());
    assert!(b.tabs.is_empty() && attaches(&fx).is_empty(), "no list yet");
    fx.extend(drain(&mut b, &mut r, NetEvent::sessions(roster(&["s1"]))));
    assert_eq!(b.tabs.len(), 1);
    assert_eq!(b.tabs[0].tree.pane_ids().len(), 1);
    assert_eq!(attaches(&fx), vec![("s1".to_string(), true)]);
    assert_eq!(opens(&fx), 0);
    assert_eq!(b.notice, crate::app::layout_restore::dropped_notice(2));
    // The notice is not repeated by the next roster.
    b.notice = None;
    drain(&mut b, &mut r, NetEvent::sessions(roster(&["s1", "x"])));
    assert_eq!(b.notice, None);
}

#[test]
fn restoring_unknown_sessions_an_empty_pane_and_an_empty_drawer_opens_nothing() {
    // Two panes on sessions this daemon does not know, one never bound, and
    // a drawer that was open when the daemon went away.
    let mut doc: crate::app::session::PersistedSession =
        serde_json::from_str(&layout_of(3, 2)).unwrap();
    doc.model.groups[0].drawer.open = true;
    let doc = serde_json::to_string(&doc).unwrap();
    // With one pane surviving the group (and so its drawer) is shown.
    for listed in [&["other"][..], &["s0"][..]] {
        let (mut b, mut r) = starting(&doc);
        let mut fx = drain(&mut b, &mut r, hello());
        fx.extend(drain(
            &mut b,
            &mut r,
            NetEvent::worktrees(demo::worktrees()),
        ));
        fx.extend(drain(&mut b, &mut r, NetEvent::sessions(roster(listed))));
        assert!(!r.pending());
        assert_eq!(opens(&fx), 0, "{:?}", nets(&fx));
        assert!(
            b.session_model().groups.iter().all(|g| !g.drawer.open),
            "an open drawer with no session would launch its program"
        );
        assert!(b.session_model().validate().is_ok());
    }
}

#[test]
fn a_live_drawer_comes_back_open_and_a_dead_one_closed() {
    let mut doc: crate::app::session::PersistedSession =
        serde_json::from_str(&layout_of(1, 1)).unwrap();
    doc.model.groups[0].drawer.open = true;
    doc.model.groups[0].drawer.session = Some("drawer-1".into());
    let doc = serde_json::to_string(&doc).unwrap();
    for (listed, live) in [(&["s0", "drawer-1"][..], true), (&["s0"][..], false)] {
        let (mut b, mut r) = starting(&doc);
        drain(&mut b, &mut r, hello());
        let fx = drain(&mut b, &mut r, NetEvent::sessions(roster(listed)));
        let drawer = &b.session_model().groups[0].drawer;
        assert_eq!((drawer.open, drawer.session.is_some()), (live, live));
        assert_eq!(attaches(&fx).iter().any(|(s, _)| s == "drawer-1"), live);
        assert_eq!(opens(&fx), 0);
    }
}

#[test]
fn a_restored_drawer_that_fails_to_attach_launches_and_ends_nothing() {
    let mut doc: crate::app::session::PersistedSession =
        serde_json::from_str(&layout_of(1, 1)).unwrap();
    doc.model.groups[0].drawer.open = true;
    doc.model.groups[0].drawer.session = Some("drawer-1".into());
    let doc = serde_json::to_string(&doc).unwrap();
    for status in [
        PaneStatus::Error("attach: refused".into()),
        PaneStatus::Exited(None),
    ] {
        let (mut b, mut r) = starting(&doc);
        drain(&mut b, &mut r, hello());
        let listed = NetEvent::sessions(roster(&["s0", "drawer-1"]));
        let fx = drain(&mut b, &mut r, listed);
        assert!(attaches(&fx).iter().any(|(s, _)| s == "drawer-1"));
        let pane = crate::app::drawer_ops::DRAWER_PANE;
        let mut fx = drain(&mut b, &mut r, NetEvent::PaneStatus { pane, status });
        let read = nets(&fx).into_iter().find_map(|c| match c {
            NetCmd::ReadSandboxProfile { req, worktree } => Some((*req, worktree.clone())),
            _ => None,
        });
        if let Some((req, worktree)) = read {
            fx.extend(drain(
                &mut b,
                &mut r,
                NetEvent::SandboxProfileRead {
                    req,
                    worktree,
                    result: Ok(None),
                },
            ));
        }
        assert_eq!(opens(&fx), 0, "{:?}", nets(&fx));
        assert!(
            nets(&fx).iter().all(|c| !matches!(c, NetCmd::Kill { .. })),
            "{:?}",
            nets(&fx)
        );
        let drawer = &b.session_model().groups[0].drawer;
        assert!(!drawer.open);
        assert_eq!(drawer.session.as_deref(), Some("drawer-1"));
    }
}

#[test]
fn a_pin_only_layout_made_while_the_list_was_pending_is_kept() {
    let (mut b, mut r) = starting(&layout_of(2, 2));
    drain(&mut b, &mut r, hello());
    drain(&mut b, &mut r, NetEvent::worktrees(demo::worktrees()));
    act(&mut b, UiAction::NewSession);
    act(&mut b, UiAction::SplitRight);
    act(&mut b, UiAction::PinFocused);
    act(&mut b, UiAction::CloseTab(0));
    assert!(b.session_model().groups.is_empty());
    assert_eq!(b.session_model().pins.len(), 1);
    b.settle_persist();
    let before = b.session_model().clone();
    drain(&mut b, &mut r, NetEvent::sessions(roster(&["s0", "s1"])));
    assert!(!r.pending());
    assert_eq!(b.session_model(), &before);
    assert!(b.persist_deadline().is_some());
}

#[test]
fn a_pending_or_failed_session_list_leaves_the_saved_layout_alone() {
    let (mut b, mut r) = starting(&layout_of(2, 2));
    for ev in [
        hello(),
        NetEvent::worktrees(demo::worktrees()),
        NetEvent::Notice("sessions.list: refused".into()),
    ] {
        let fx = drain(&mut b, &mut r, ev);
        assert_eq!(opens(&fx) + attaches(&fx).len(), 0);
        assert!(r.pending(), "the shell writes no save while this holds");
    }
    // Panes opened meanwhile are not covered by the late layout, and the save
    // that was held back is due again.
    act(&mut b, UiAction::NewSession);
    b.settle_persist();
    let before = b.session_model().clone();
    drain(&mut b, &mut r, NetEvent::sessions(roster(&["s0", "s1"])));
    assert!(!r.pending());
    assert_eq!(b.session_model(), &before);
    assert!(b.persist_deadline().is_some());
}

#[test]
fn a_session_named_on_the_command_line_lands_on_top_of_the_restored_layout() {
    let (mut b, mut r) = starting(&layout_of(1, 1));
    b.queue_attach("asked".into(), true);
    drain(&mut b, &mut r, hello());
    let fx = drain(&mut b, &mut r, NetEvent::sessions(roster(&["s0", "asked"])));
    let mut got: Vec<String> = attaches(&fx).into_iter().map(|(s, _)| s).collect();
    got.sort();
    assert_eq!(got, ["asked", "s0"], "both, not one in place of the other");
    // Both reasons are told in one notice when neither exists.
    let (mut b, mut r) = starting(&layout_of(1, 1));
    b.queue_attach("asked".into(), true);
    drain(&mut b, &mut r, hello());
    drain(&mut b, &mut r, NetEvent::sessions(Vec::new()));
    let notice = b.notice.clone().unwrap();
    assert!(notice.contains("1 saved pane was removed"), "{notice}");
    assert!(
        notice.contains("session asked is not on this daemon"),
        "{notice}"
    );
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

// ---- tab and pane rearranging (move-tab-*, move-pane-to-*-tab, break-pane-to-tab)

/// A shell in each of `n` tabs of one group, the last shown.
fn tabbed(n: usize) -> App {
    let mut a = app();
    for _ in 0..n {
        act(&mut a, UiAction::NewSession);
    }
    a
}

fn tab_ids(a: &App) -> Vec<TabId> {
    a.tabs.iter().filter_map(|t| t.id).collect()
}

fn shown_tab(a: &App) -> Option<TabId> {
    a.tabs.get(a.active).and_then(|t| t.id)
}

fn tab_titles(a: &App) -> Vec<String> {
    a.session
        .group()
        .map(|g| g.tabs.iter().map(|t| t.title.clone()).collect())
        .unwrap_or_default()
}

#[test]
fn move_tab_reorders_the_shown_tab_and_stops_at_the_ends() {
    let mut a = tabbed(3);
    let ids = tab_ids(&a);
    assert_eq!(ids.len(), 3);
    let (t1, t2, t3) = (ids[0], ids[1], ids[2]);
    assert_eq!(shown_tab(&a), Some(t3), "the newest tab is shown");
    let rev = a.session_model().rev;

    // The right edge: no wrap, no op, no complaint.
    act(&mut a, UiAction::MoveTabRight);
    assert_eq!(tab_ids(&a), [t1, t2, t3]);
    assert_eq!(a.session_model().rev, rev);

    act(&mut a, UiAction::MoveTabLeft);
    assert_eq!(tab_ids(&a), [t1, t3, t2]);
    assert_eq!(shown_tab(&a), Some(t3), "the moved tab stays the shown one");
    assert_eq!(a.active, 1);
    act(&mut a, UiAction::MoveTabLeft);
    assert_eq!(tab_ids(&a), [t3, t1, t2]);
    assert_eq!(a.active, 0);
    assert_eq!(a.session_model().rev, rev + 2, "one op per move");

    // The left edge.
    act(&mut a, UiAction::MoveTabLeft);
    assert_eq!(tab_ids(&a), [t3, t1, t2]);
    assert_eq!(a.session_model().rev, rev + 2);

    act(&mut a, UiAction::MoveTabRight);
    assert_eq!(tab_ids(&a), [t1, t3, t2]);
    assert_eq!(
        tab_titles(&a),
        ["1", "2", "3"],
        "chips keep reading by position"
    );
    assert!(a.session_model().validate().is_ok());
}

#[test]
fn move_tab_with_a_single_tab_does_nothing() {
    let mut a = tabbed(1);
    let rev = a.session_model().rev;
    act(&mut a, UiAction::MoveTabLeft);
    act(&mut a, UiAction::MoveTabRight);
    assert_eq!(a.tabs.len(), 1);
    assert_eq!(a.session_model().rev, rev);
}

#[test]
fn break_pane_to_tab_gives_the_pane_a_tab_of_its_own_and_touches_no_process() {
    let mut a = panes(2);
    for id in a.tabs[0].tree.pane_ids() {
        a.update(UiEvent::Net(NetEvent::PaneSession {
            pane: id,
            session: format!("s{id}"),
        }));
    }
    let ids = a.tabs[0].tree.pane_ids();
    let focus = a.tabs[0].focus;
    let other = ids.iter().copied().find(|p| *p != focus).unwrap();

    let fx = act(&mut a, UiAction::BreakPaneToTab);
    assert_eq!(a.tabs.len(), 2);
    assert_eq!(a.active, 1, "the new tab follows its tab's source");
    assert_eq!(a.tabs[1].tree.pane_ids(), [focus]);
    assert_eq!(a.tabs[1].focus, focus);
    assert_eq!(a.tabs[0].tree.pane_ids(), [other]);
    assert_eq!(a.focus, Focus::Center);
    assert_eq!(
        a.session_model()
            .pane(focus)
            .and_then(|(_, t)| t.panes.get(&focus))
            .and_then(|s| s.session.as_deref()),
        Some(format!("s{focus}").as_str()),
        "the pane keeps its session"
    );
    assert!(
        nets(&fx).iter().all(|c| !matches!(
            c,
            NetCmd::Kill { .. }
                | NetCmd::Detach { .. }
                | NetCmd::Open { .. }
                | NetCmd::Attach { .. }
        )),
        "a layout move is not a process event"
    );
    assert_eq!(tab_titles(&a), ["1", "2"]);

    // The pane is now a tab's only pane: it cannot be broken out again.
    let rev = a.session_model().rev;
    a.notice = None;
    act(&mut a, UiAction::BreakPaneToTab);
    assert_eq!(a.session_model().rev, rev);
    assert_eq!(a.tabs.len(), 2);
    assert_eq!(
        a.notice.as_deref(),
        Some("Pane is the tab's only pane — nothing to break out"),
        "the TUI's own words, with no internal id"
    );
}

#[test]
fn move_pane_to_the_next_and_previous_tab_stops_at_the_ends() {
    let mut a = panes(2);
    act(&mut a, UiAction::NewSession);
    act(&mut a, UiAction::SwitchTab(0));
    let ids = a.tabs[0].tree.pane_ids();
    let moving = a.tabs[0].focus;
    let stays = ids.iter().copied().find(|p| *p != moving).unwrap();
    let alone = a.tabs[1].tree.pane_ids()[0];

    // Previous tab of the first: nothing there.
    let rev = a.session_model().rev;
    act(&mut a, UiAction::MovePaneToPrevTab);
    assert_eq!(a.session_model().rev, rev);
    assert!(
        a.notice
            .as_deref()
            .is_some_and(|n| n.contains("No tab there")),
        "{:?}",
        a.notice
    );

    act(&mut a, UiAction::MovePaneToNextTab);
    assert_eq!(a.active, 1, "the pane's new tab is shown");
    assert_eq!(a.tabs[0].tree.pane_ids(), [stays]);
    let mut there = a.tabs[1].tree.pane_ids();
    there.sort_unstable();
    let mut want = vec![alone, moving];
    want.sort_unstable();
    assert_eq!(there, want);
    assert_eq!(a.tabs[1].focus, moving, "the moved pane has the keyboard");

    // The last tab has no next one.
    let rev = a.session_model().rev;
    act(&mut a, UiAction::MovePaneToNextTab);
    assert_eq!(a.session_model().rev, rev);

    act(&mut a, UiAction::MovePaneToPrevTab);
    assert_eq!(a.active, 0);
    assert_eq!(a.tabs[0].tree.pane_ids().len(), 2);
    assert_eq!(a.tabs[0].focus, moving);
    assert_eq!(a.tabs[1].tree.pane_ids(), [alone]);

    // A tab's only pane stays put.
    act(&mut a, UiAction::SwitchTab(1));
    let rev = a.session_model().rev;
    a.notice = None;
    act(&mut a, UiAction::MovePaneToPrevTab);
    assert_eq!(a.session_model().rev, rev);
    assert_eq!(
        a.notice.as_deref(),
        Some("No tab there to move the pane to"),
        "the TUI's own words, with no internal id"
    );
    assert_eq!(a.tabs[1].tree.pane_ids(), [alone]);
    assert!(a.session_model().validate().is_ok());
}

#[test]
fn moving_a_pane_to_another_tab_puts_both_tabs_back_to_tiled() {
    use thegn_ui_core::center::Grow;
    let mut a = panes(2);
    act(&mut a, UiAction::NewSession);
    // Zoom the destination (the tab just made, shown), then the source.
    act(&mut a, UiAction::Zoom);
    assert_ne!(a.session.zoom(), Grow::Tiled);
    act(&mut a, UiAction::SwitchTab(0));
    act(&mut a, UiAction::Zoom);
    assert_ne!(a.session.zoom(), Grow::Tiled);
    assert!(
        a.session.project().0.iter().all(|t| t.grow != Grow::Tiled),
        "both tabs are zoomed before the move"
    );
    let rev = a.session_model().rev;
    act(&mut a, UiAction::MovePaneToNextTab);
    assert!(a.session_model().rev > rev);
    assert_eq!(a.session.zoom(), Grow::Tiled, "the TUI resets zoom too");
    assert!(
        a.session.project().0.iter().all(|t| t.grow == Grow::Tiled),
        "the source tab as well as the destination"
    );
    assert_eq!(a.layout().panes.len(), 2, "both panes of the tab are shown");
    // A single-client zoom never reached the model.
    assert!(a.session_model().validate().is_ok());
}

#[test]
fn a_pinned_pane_is_not_in_a_tab_so_it_cannot_be_moved() {
    let mut a = panes(2);
    act(&mut a, UiAction::PinFocused);
    let rev = a.session_model().rev;
    for action in [
        UiAction::BreakPaneToTab,
        UiAction::MovePaneToNextTab,
        UiAction::MovePaneToPrevTab,
    ] {
        act(&mut a, action);
        assert_eq!(a.session_model().rev, rev);
        assert!(
            a.notice.as_deref().is_some_and(|n| n.contains("pinned")),
            "{:?}",
            a.notice
        );
        a.notice = None;
    }
}

#[test]
fn the_rearranging_actions_have_the_tuis_ids_and_labels() {
    for (id, action) in [
        ("move-tab-left", UiAction::MoveTabLeft),
        ("move-tab-right", UiAction::MoveTabRight),
        ("move-pane-to-prev-tab", UiAction::MovePaneToPrevTab),
        ("move-pane-to-next-tab", UiAction::MovePaneToNextTab),
        ("break-pane-to-tab", UiAction::BreakPaneToTab),
    ] {
        assert_eq!(UiAction::from_id(id), Some(action.clone()), "{id}");
        assert_eq!(action.tui_id(), Some(id));
        assert!(!action.label().is_empty());
    }
}
