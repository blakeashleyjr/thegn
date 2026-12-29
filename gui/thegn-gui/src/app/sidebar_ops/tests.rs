//! The sidebar through the app's front door: keys and clicks in, requests and
//! rows out. A daemon with `sidebar.v1` (the demo's) and one without.

use super::*;
use crate::app::{App, Effect, KeyInput, UiEvent};
use crate::demo;
use crate::net::{DaemonFeatures, NetEvent};
use crate::sidebar_state::Tier;
use crate::theme::Theme;
use thegn_term::input::Mods;

fn base(features: DaemonFeatures, detail: bool, demo_mode: bool) -> App {
    let mut a = App::new(Theme::default(), demo_mode);
    a.update(UiEvent::Resized {
        width: 1600,
        height: 1000,
    });
    a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
    a.update(UiEvent::Net(NetEvent::Features(features)));
    a.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
    a.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
    if detail {
        a.update(UiEvent::Net(NetEvent::sidebar(demo::sidebar_detail())));
    }
    a.take_damage();
    a
}

fn sidebar_features() -> DaemonFeatures {
    DaemonFeatures {
        views_v1: true,
        observer_readonly: true,
        sidebar_v1: true,
        ..Default::default()
    }
}

/// A daemon that offers the sidebar topic and verbs (what the demo advertises).
fn app() -> App {
    base(sidebar_features(), true, true)
}

fn old_features() -> DaemonFeatures {
    DaemonFeatures {
        views_v1: true,
        observer_readonly: true,
        sidebar_v1: false,
        ..Default::default()
    }
}

/// A daemon that has `worktrees.create` and `folders.assign` and nothing more.
fn old_app() -> App {
    base(old_features(), false, true)
}

fn key(c: char) -> UiEvent {
    UiEvent::Key(KeyInput {
        key: Some(Key::Char(c)),
        text: Some(c.to_string()),
        mods: Mods::NONE,
    })
}

fn named(k: Key) -> UiEvent {
    UiEvent::Key(KeyInput {
        key: Some(k),
        text: None,
        mods: Mods::NONE,
    })
}

fn type_str(a: &mut App, s: &str) -> Vec<Effect> {
    s.chars().flat_map(|c| a.update(key(c))).collect()
}

fn op(fx: &[Effect]) -> Option<&SidebarOp> {
    fx.iter().find_map(|e| match e {
        Effect::Net(NetCmd::Sidebar(o)) => Some(o),
        _ => None,
    })
}

fn opens(fx: &[Effect]) -> Vec<Option<String>> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Net(NetCmd::Open { worktree, .. }) => Some(worktree.clone()),
            _ => None,
        })
        .collect()
}

fn path(a: &App, dir: &str) -> String {
    a.worktrees
        .iter()
        .map(|w| w.path.clone())
        .find(|p| p.ends_with(dir))
        .unwrap_or_else(|| panic!("no worktree {dir}"))
}

fn row_of(a: &App, dir: &str) -> usize {
    let p = path(a, dir);
    a.rows
        .iter()
        .position(|r| r.key == RowKey::Worktree(p.clone()))
        .unwrap_or_else(|| panic!("no row {dir}"))
}

fn select(a: &mut App, dir: &str) {
    let p = path(a, dir);
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    let mut fx = Vec::new();
    a.select(RowKey::Worktree(p), &mut fx);
}

fn badges(a: &App, dir: &str) -> crate::model::Badges {
    match &a.rows[row_of(a, dir)].kind {
        RowKind::Worktree { badges, .. } => badges.clone(),
        other => panic!("{other:?}"),
    }
}

/// The centre of row `i`, physical px (clear of the "+" button).
fn center(a: &App, i: usize) -> (f32, f32) {
    let side = a.layout().sidebar.expect("sidebar shown");
    let (rects, _) = layout::sidebar_rows(&a.rows, side, a.scale);
    let r = rects[i];
    (r.x + r.w * 0.4, r.y + r.h / 2.0 - a.scroll.round())
}

fn point(a: &mut App, (x, y): (f32, f32)) {
    a.update(UiEvent::PointerMoved { x, y });
}

/// Move the pointer to the centre of row `i`.
fn goto(a: &mut App, i: usize) {
    let at = center(a, i);
    point(a, at);
}

fn click(a: &mut App, at: (f32, f32), button: PointerButton) -> Vec<Effect> {
    point(a, at);
    let mut fx = a.update(UiEvent::Button {
        button,
        pressed: true,
    });
    fx.extend(a.update(UiEvent::Button {
        button,
        pressed: false,
    }));
    fx
}

#[test]
fn the_daemons_detail_reaches_the_rows_and_without_it_they_draw_the_roster_alone() {
    let a = app();
    let b = badges(&a, "merry-stream");
    assert_eq!((b.dirty, b.ahead, b.pinned), (4, 2, true));
    assert_eq!(b.tier, Tier::Working);
    assert_eq!(badges(&a, "quiet-river").tier, Tier::Failure);
    assert!(a.sidebar_detail_available());
    let old = old_app();
    assert!(!old.sidebar_detail_available());
    // The roster still gives the agent-driven worktree its dot.
    let mut old = old;
    old.update(UiEvent::Net(NetEvent::Activity {
        session: "agent-2c91".into(),
        state: "blocked".into(),
    }));
    assert_eq!(badges(&old, "merry-stream").tier, Tier::Blocked);
    assert_eq!(badges(&old, "merry-stream").dirty, 0);
    // A daemon that stops offering the topic takes the badges with it.
    let mut a = app();
    a.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        ..Default::default()
    })));
    assert!(!a.sidebar_detail_available());
    assert_eq!(badges(&a, "merry-stream").dirty, 0);
}

#[test]
fn n_in_the_sidebar_opens_the_form_and_create_sends_one_request_and_opens_the_worktree() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    a.update(key('n'));
    let d = a.dialog.as_ref().expect("the new worktree dialog");
    assert_eq!(d.title, "New worktree");
    assert!(d.text_of("Base").is_some(), "this daemon takes a base");
    assert_eq!(
        d.choice_of("Project"),
        Some(1),
        "the project under the selection (thegn) is chosen"
    );
    // Create is refused until the name is valid.
    assert!(
        a.update(named(Key::Enter))
            .iter()
            .all(|e| !matches!(e, Effect::Net(NetCmd::Sidebar(_))))
    );
    type_str(&mut a, "tg/new-x");
    let fx = a.update(named(Key::Enter));
    let sent = op(&fx).expect("one request").clone();
    assert!(
        matches!(&sent.cmd, SidebarCmd::CreateWorktree { branch, base: None, template: None, repo_root } if branch == "tg/new-x" && repo_root.ends_with("/thegn")),
        "{sent:?}"
    );
    assert!(
        a.dialog.as_ref().is_some_and(|d| d.busy.is_some()),
        "in flight"
    );
    assert!(
        op(&a.update(named(Key::Enter))).is_none(),
        "a second Enter cannot send it twice"
    );
    // The daemon lists the worktree, then answers.
    let created = format!("{}/tg-new-x", a.worktrees[0].repo_root);
    let mut list = demo::worktrees();
    list.push(thegn_proto::control_dto::WorktreeInfo {
        id: String::new(),
        path: created.clone(),
        branch: "tg/new-x".into(),
        repo_root: a.worktrees[0].repo_root.clone(),
        location: String::new(),
        created_at: 1,
    });
    let mut fx = a.update(UiEvent::Net(NetEvent::worktrees(list)));
    fx.extend(a.update(UiEvent::Net(NetEvent::SidebarResult {
        id: sent.id,
        what: "created worktree tg/new-x".into(),
        result: Ok(Some(created.clone())),
    })));
    assert!(a.dialog.is_none(), "the answer closes the dialog");
    assert_eq!(
        opens(&fx),
        [Some(created.clone())],
        "a shell opens in it, once"
    );
    assert_eq!(a.selected, Some(RowKey::Worktree(created)));
    assert_eq!(a.notice.as_deref(), Some("created worktree tg/new-x"));
}

#[test]
fn a_refused_create_keeps_the_dialog_open_with_the_reason_and_can_be_sent_again() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewWorktree));
    type_str(&mut a, "main");
    let first = op(&a.update(named(Key::Enter))).expect("sent").id;
    a.update(UiEvent::Net(NetEvent::SidebarResult {
        id: first,
        what: String::new(),
        result: Err("branch main already has a worktree".into()),
    }));
    let d = a.dialog.as_ref().expect("still open");
    assert_eq!(
        d.error.as_deref(),
        Some("branch main already has a worktree")
    );
    assert!(d.busy.is_none() && d.primary().is_some());
    type_str(&mut a, "2");
    assert!(
        a.dialog.as_ref().is_some_and(|d| d.error.is_none()),
        "editing clears the refusal"
    );
    let second = op(&a.update(named(Key::Enter))).expect("sent again").id;
    assert_ne!(first, second);
    // A late answer to a dialog the user already dismissed is only a status line.
    a.update(named(Key::Escape));
    assert!(a.dialog.is_none());
    a.update(UiEvent::Net(NetEvent::SidebarResult {
        id: second,
        what: String::new(),
        result: Err("too late".into()),
    }));
    assert_eq!(a.notice.as_deref(), Some("too late"));
}

#[test]
fn closing_a_worktree_defaults_to_cancel_and_deleting_files_takes_two_deliberate_moves() {
    let mut a = app();
    select(&mut a, "merry-stream");
    a.update(UiEvent::Action(UiAction::CloseWorktree));
    let d = a.dialog.as_ref().expect("confirm");
    assert!(
        d.lines.iter().any(|l| l.contains("4 uncommitted changes")),
        "{:?}",
        d.lines
    );
    let fx = a.update(named(Key::Enter));
    assert!(
        op(&fx).is_none() && a.dialog.is_none(),
        "Enter on a fresh confirmation cancels"
    );
    // Close, keeping the files.
    a.update(UiEvent::Action(UiAction::CloseWorktree));
    a.update(named(Key::Right));
    let fx = a.update(named(Key::Enter));
    assert!(matches!(
        op(&fx).map(|o| &o.cmd),
        Some(SidebarCmd::RemoveWorktree {
            delete_files: false,
            ..
        })
    ));
    a.update(named(Key::Escape));
    // Delete them.
    a.update(UiEvent::Action(UiAction::CloseWorktree));
    a.update(named(Key::Right));
    a.update(named(Key::Right));
    let fx = a.update(named(Key::Enter));
    assert!(
        op(&fx).is_none(),
        "the first Delete choice only opens confirmation"
    );
    let second = a.dialog.as_ref().expect("second confirmation");
    assert!(
        second
            .lines
            .iter()
            .any(|line| line.contains("Unpushed commits: 2"))
    );
    assert_eq!(second.buttons[0].label, "Cancel");
    a.update(named(Key::Right));
    let fx = a.update(named(Key::Enter));
    assert!(matches!(
        op(&fx).map(|o| &o.cmd),
        Some(SidebarCmd::RemoveWorktree {
            delete_files: true,
            ..
        })
    ));
    // Home stays.
    a.update(named(Key::Escape));
    select(&mut a, "thegn/main");
    a.update(UiEvent::Action(UiAction::CloseWorktree));
    assert!(a.dialog.is_none());
    assert!(a.notice.as_deref().unwrap_or("").contains("home"));
}

#[test]
fn a_daemon_without_the_verbs_is_told_which_one_is_missing_and_gets_no_request() {
    let mut a = old_app();
    select(&mut a, "merry-stream");
    for (action, verb) in [
        (UiAction::CloseWorktree, "worktrees.remove"),
        (UiAction::RenameItem, "worktrees.rename"),
        (UiAction::MoveItemUp, "sidebar.reorder"),
        (UiAction::NewProject, "workspaces.add"),
        (UiAction::DeleteProject, "workspaces.remove"),
    ] {
        let fx = a.update(UiEvent::Action(action.clone()));
        assert!(a.dialog.is_none() && op(&fx).is_none(), "{action:?}");
        let n = a.notice.clone().unwrap_or_default();
        assert!(
            n.contains(verb) && n.contains("not available on this daemon"),
            "{action:?}: {n}"
        );
    }
    // What the daemon has still works: a worktree without the base field, and filing.
    a.update(UiEvent::Action(UiAction::NewWorktree));
    assert!(
        a.dialog
            .as_ref()
            .is_some_and(|d| d.text_of("Base").is_none())
    );
    a.update(named(Key::Escape));
    a.update(UiEvent::Action(UiAction::MoveWorktreeToFolder));
    assert!(a.dialog.is_some());
    // Pinning needs nothing from the daemon.
    let mut a = base(old_features(), false, false);
    select(&mut a, "merry-stream");
    let fx = a.update(UiEvent::Action(UiAction::TogglePin));
    assert!(op(&fx).is_none());
    assert!(badges(&a, "merry-stream").pinned);
}

#[test]
fn filing_a_worktree_offers_the_folders_and_creating_one_by_name() {
    let mut a = app();
    select(&mut a, "quiet-river");
    a.update(UiEvent::Action(UiAction::MoveWorktreeToFolder));
    let d = a.dialog.as_ref().expect("the folder picker");
    let labels: Vec<&str> = d
        .pick
        .as_ref()
        .unwrap()
        .items
        .iter()
        .map(|i| i.label.as_str())
        .collect();
    assert_eq!(
        labels,
        ["No folder", "agents"],
        "it is filed in agents, so it can be unfiled"
    );
    // Unfile.
    let fx = a.update(named(Key::Enter));
    assert!(
        matches!(
            op(&fx).map(|o| &o.cmd),
            Some(SidebarCmd::AssignFolder { folder: None, .. })
        ),
        "{:?}",
        op(&fx)
    );
    a.update(named(Key::Escape));
    // A name that matches no folder offers to create it.
    a.update(UiEvent::Action(UiAction::MoveWorktreeToFolder));
    type_str(&mut a, "docs");
    let fx = a.update(named(Key::Enter));
    assert!(
        matches!(op(&fx).map(|o| &o.cmd), Some(SidebarCmd::AssignFolder { folder: Some(f), .. }) if f == "docs")
    );
}

#[test]
fn the_filter_narrows_the_rows_as_you_type_and_escape_gives_them_back() {
    let mut a = app();
    let all = a.rows.len();
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    a.update(key('/'));
    assert!(a.sb.filter_editing && a.filter_active());
    type_str(&mut a, "river");
    let kinds: Vec<&str> = a
        .rows
        .iter()
        .map(|r| match r.kind {
            RowKind::Repo { .. } => "repo",
            RowKind::Folder { .. } => "folder",
            RowKind::Worktree { .. } => "worktree",
            RowKind::Session { .. } => "session",
            RowKind::Other { .. } => "other",
        })
        .collect();
    assert_eq!(
        kinds,
        ["repo", "folder", "worktree", "session"],
        "the project, the folder it is in, the match and its session"
    );
    assert!(
        a.selected
            .as_ref()
            .is_some_and(|s| a.rows.iter().any(|r| &r.key == s)),
        "the selection stays on a row that is there"
    );
    // While typing, j and x are letters, not navigation.
    type_str(&mut a, "x");
    assert!(a.rows.is_empty());
    a.update(named(Key::Backspace));
    assert!(!a.rows.is_empty());
    // Enter applies it; the next Escape clears it.
    a.update(named(Key::Enter));
    assert!(!a.sb.filter_editing && a.filter_active());
    assert!(a.rows.len() < all);
    a.update(named(Key::Escape));
    assert!(!a.filter_active());
    assert_eq!(a.rows.len(), all);
    // Escape while typing clears and closes at once.
    a.update(key('/'));
    type_str(&mut a, "main");
    a.update(named(Key::Escape));
    assert!(!a.filter_active() && a.rows.len() == all);
}

#[test]
fn right_click_opens_the_row_menu_and_a_missing_verb_is_shown_disabled_with_its_reason() {
    let mut a = old_app();
    let i = row_of(&a, "merry-stream");
    let at = center(&a, i);
    let fx = click(&mut a, at, PointerButton::Right);
    assert!(opens(&fx).is_empty());
    let m = a.menu.as_ref().expect("the row's menu");
    let find = |l: &str| {
        m.items
            .iter()
            .find(|it| it.label == l)
            .unwrap_or_else(|| panic!("no entry {l}"))
    };
    assert!(
        find("New shell here").enabled
            && find("Move to folder…").enabled
            && find("Copy path").enabled
    );
    let rename = find("Rename…");
    assert!(!rename.enabled);
    assert!(
        rename
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("worktrees.rename")
    );
    assert!(find("Close worktree…").danger && !find("Close worktree…").enabled);
    assert_eq!(
        a.selected,
        Some(RowKey::Worktree(path(&a, "merry-stream"))),
        "the menu acts on the row it opened for"
    );
    // A click on a disabled entry leaves the menu open; Escape closes it.
    let g = a.menu.as_ref().unwrap().geom(a.layout().window, a.scale);
    let at = |n: usize| {
        (
            g.rows[n].x + g.rows[n].w / 2.0,
            g.rows[n].y + g.rows[n].h / 2.0,
        )
    };
    let disabled = a
        .menu
        .as_ref()
        .unwrap()
        .items
        .iter()
        .position(|it| it.label == "Rename…")
        .unwrap();
    click(&mut a, at(disabled), PointerButton::Left);
    assert!(a.menu.is_some());
    a.update(named(Key::Escape));
    assert!(a.menu.is_none());
}

#[test]
fn a_menu_entry_runs_on_click_and_the_menu_key_opens_it_from_the_keyboard() {
    let mut a = app();
    select(&mut a, "merry-stream");
    a.update(key('m'));
    assert!(a.menu.is_some(), "m opens the menu");
    let m = a.menu.as_ref().unwrap();
    assert_eq!(m.items[0].label, "New shell here");
    assert!(
        m.items.iter().all(|it| it.enabled),
        "this daemon has every verb"
    );
    assert!(
        m.items.iter().any(|it| it.label == "Unpin"),
        "merry-stream is pinned"
    );
    let fx = a.update(named(Key::Enter));
    assert!(a.menu.is_none());
    assert_eq!(opens(&fx), [Some(path(&a, "merry-stream"))]);
    // A click outside closes it without acting.
    select(&mut a, "merry-stream");
    a.update(key('m'));
    assert!(a.menu.is_some());
    let fx = click(&mut a, (5.0, 5.0), PointerButton::Left);
    assert!(a.menu.is_none() && opens(&fx).is_empty());
}

#[test]
fn pin_and_the_step_keys_send_the_requests_they_mean() {
    let mut a = app();
    select(&mut a, "merry-stream");
    let fx = a.update(key('p'));
    assert!(
        matches!(
            op(&fx).map(|o| &o.cmd),
            Some(SidebarCmd::Pin { on: false, .. })
        ),
        "it is pinned, so p unpins"
    );
    select(&mut a, "quiet-river");
    let fx = a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Up),
        text: None,
        mods: Mods::SHIFT,
    }));
    let plan = match op(&fx).map(|o| &o.cmd) {
        Some(SidebarCmd::Move(m)) => m.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        (plan.folder, plan.before),
        (None, None),
        "up from the top of a folder leaves it, to the end of the loose list"
    );
}

#[test]
fn a_live_daemon_pins_as_a_seat_preference_without_a_request() {
    fn saved(fx: &[Effect]) -> Vec<Vec<String>> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::PersistConfig { cfg, .. } => Some(cfg.pinned_worktrees.clone()),
                _ => None,
            })
            .collect()
    }
    // No detail: every worktree is loose and unpinned, so the order is by branch.
    let mut a = base(sidebar_features(), false, false);
    select(&mut a, "quiet-river");
    assert!(!badges(&a, "quiet-river").pinned);
    assert!(row_of(&a, "merry-stream") < row_of(&a, "quiet-river"));
    let fx = a.update(key('p'));
    assert!(!fx.iter().any(|e| matches!(e, Effect::Net(_))));
    assert_eq!(saved(&fx), [vec![path(&a, "quiet-river")]]);
    assert!(badges(&a, "quiet-river").pinned);
    // Home stays first; the pinned worktree moves ahead of the unpinned one.
    assert!(row_of(&a, "thegn/main") < row_of(&a, "quiet-river"));
    assert!(row_of(&a, "quiet-river") < row_of(&a, "merry-stream"));
    let notice = a.notice.clone().unwrap_or_default();
    assert!(notice.starts_with("pinned "), "{notice}");

    let fx = a.update(key('p'));
    assert!(!fx.iter().any(|e| matches!(e, Effect::Net(_))));
    assert_eq!(saved(&fx), [Vec::<String>::new()]);
    assert!(!badges(&a, "quiet-river").pinned);
}

#[test]
fn a_menu_or_dialog_swallows_the_keys_that_would_have_reached_a_program() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    assert!(a.typing());
    a.update(UiEvent::Action(UiAction::NewWorktree));
    assert!(!a.typing(), "keys belong to the dialog");
    let fx = type_str(&mut a, "ls\n");
    assert!(
        fx.iter()
            .all(|e| !matches!(e, Effect::Net(NetCmd::Input { .. }))),
        "nothing reached the pane"
    );
    assert_eq!(
        a.dialog.as_ref().and_then(|d| d.text_of("Branch")),
        Some("ls"),
        "typed into the field"
    );
    assert!(
        a.overlays().layers,
        "a dialog is a layer: the frame under it is Full"
    );
}

#[test]
fn clicking_outside_a_dialog_cancels_it_and_a_button_press_acts() {
    let mut a = app();
    select(&mut a, "merry-stream");
    a.update(UiEvent::Action(UiAction::CloseWorktree));
    assert!(a.dialog.is_some());
    click(&mut a, (3.0, 3.0), PointerButton::Left);
    assert!(a.dialog.is_none(), "outside is Cancel");
    select(&mut a, "merry-stream");
    a.update(UiEvent::Action(UiAction::CloseWorktree));
    let g = a.dialog.as_ref().unwrap().geom(a.layout().window, a.scale);
    let b = g.buttons[1];
    let fx = click(
        &mut a,
        (b.x + b.w / 2.0, b.y + b.h / 2.0),
        PointerButton::Left,
    );
    assert!(matches!(
        op(&fx).map(|o| &o.cmd),
        Some(SidebarCmd::RemoveWorktree {
            delete_files: false,
            ..
        })
    ));
}

#[test]
fn dragging_a_worktree_onto_another_sends_a_move_and_home_refuses() {
    let mut a = app();
    let (from, to) = (row_of(&a, "quiet-river"), row_of(&a, "merry-stream"));
    goto(&mut a, from);
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    assert!(a.sb.drag.is_some(), "a press on a worktree arms a drag");
    assert!(
        a.drag_view().is_none(),
        "but nothing is a drag until the pointer moves"
    );
    goto(&mut a, to);
    let v = a.drag_view().expect("dragging");
    assert_eq!((v.from, v.over, v.ok), (from, Some(to), true));
    let fx = a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    });
    match op(&fx).map(|o| &o.cmd) {
        Some(SidebarCmd::Move(m)) => assert_eq!(
            (m.before.as_deref(), m.folder.as_deref()),
            (Some(path(&a, "merry-stream").as_str()), None)
        ),
        other => panic!("{other:?}"),
    }
    assert!(a.sb.drag.is_none() && a.drag_view().is_none());
    // Home is anchored: dropping it anywhere is refused with the reason.
    let home = row_of(&a, "thegn/main");
    goto(&mut a, home);
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    goto(&mut a, to);
    assert_eq!(a.drag_view().map(|v| v.ok), Some(false));
    let fx = a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    });
    assert!(op(&fx).is_none());
    assert!(a.notice.as_deref().unwrap_or("").contains("home"));
    // Escape abandons a drag without moving anything.
    goto(&mut a, from);
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    goto(&mut a, to);
    a.update(named(Key::Escape));
    let fx = a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    });
    assert!(op(&fx).is_none() && a.sb.drag.is_none());
}

#[test]
fn a_daemon_that_cannot_reorder_starts_no_drag() {
    let mut a = old_app();
    let i = row_of(&a, "merry-stream");
    goto(&mut a, i);
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    assert!(a.sb.drag.is_none());
}

#[test]
fn the_template_picker_needs_configured_templates_and_leads_into_the_form() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewWorktreeFromTemplate));
    let d = a.dialog.as_ref().expect("the template picker");
    assert_eq!(d.pick.as_ref().map(|p| p.items.len()), Some(2));
    a.update(named(Key::Down));
    a.update(named(Key::Enter));
    let d = a.dialog.as_ref().expect("the form");
    assert_eq!(d.title, "New worktree from template");
    assert!(
        d.lines.iter().any(|l| l.contains("agent-task")),
        "the second template: {:?}",
        d.lines
    );
    type_str(&mut a, "tg/t");
    let fx = a.update(named(Key::Enter));
    assert!(
        matches!(op(&fx).map(|o| &o.cmd), Some(SidebarCmd::CreateWorktree { template: Some(t), .. }) if t == "agent-task")
    );
    // None configured: the TUI's own message.
    let mut a = base(
        DaemonFeatures {
            views_v1: true,
            observer_readonly: true,
            sidebar_v1: true,
            ..Default::default()
        },
        false,
        false,
    );
    a.update(UiEvent::Action(UiAction::NewWorktreeFromTemplate));
    assert_eq!(
        a.notice.as_deref(),
        Some("No [[worktree_templates]] configured")
    );
}

#[test]
fn the_palette_lists_every_sidebar_action_and_each_has_a_label_and_an_id() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::OpenPalette));
    let labels: Vec<String> = a
        .palette
        .as_ref()
        .unwrap()
        .items
        .iter()
        .map(|i| i.label.clone())
        .collect();
    for action in a.sidebar_palette_actions() {
        assert!(
            labels.contains(&action.label()),
            "{action:?} is not in the palette"
        );
        assert!(action.id().is_some(), "{action:?} cannot be bound");
    }
}

#[test]
fn folders_fold_and_next_worktree_follows_the_sidebar_order() {
    let mut a = app();
    let folder = a
        .rows
        .iter()
        .position(|r| matches!(r.kind, RowKind::Folder { .. }))
        .expect("the agents folder");
    let before = a.rows.len();
    a.activate_row(folder, false, &mut Vec::new());
    assert_eq!(
        a.rows.len(),
        before - 2,
        "its worktree and that worktree's session are hidden"
    );
    assert!(matches!(
        a.rows[folder].kind,
        RowKind::Folder {
            collapsed: true,
            ..
        }
    ));
    a.activate_row(folder, false, &mut Vec::new());
    assert_eq!(a.rows.len(), before);
    // The order the keys step through is the order the rows show: home, the
    // pinned worktree, then the folder's.
    select(&mut a, "thegn/main");
    let mut seen = Vec::new();
    for _ in 0..3 {
        let mut fx = Vec::new();
        a.dispatch(UiAction::NextWorktree, &mut fx);
        seen.push(a.panel_worktree().unwrap_or_default());
    }
    let dirs: Vec<&str> = seen
        .iter()
        .map(|p| p.rsplit('/').next().unwrap_or(""))
        .collect();
    assert_eq!(
        dirs,
        ["merry-stream", "quiet-river", "main"],
        "wraps to the first project's home: {seen:?}"
    );
}

#[test]
fn clicking_a_worktree_row_selects_it_and_moves_the_panel_subscription() {
    let mut a = app();
    let target = path(&a, "quiet-river");
    let row = row_of(&a, "quiet-river");
    let at = center(&a, row);
    let fx = click(&mut a, at, PointerButton::Left);
    assert_eq!(a.selected, Some(RowKey::Worktree(target.clone())));
    assert_eq!(a.panel_worktree(), Some(target.clone()));
    assert!(fx.iter().any(|effect| matches!(effect, Effect::Net(crate::net::NetCmd::Subscribe(crate::net::Topic::Panel { worktree, .. })) if worktree == &target)));
}

#[test]
fn attention_next_without_a_ringing_pane_goes_to_the_worktree_that_needs_you() {
    let mut a = app();
    select(&mut a, "thegn/main");
    let here = |a: &App| {
        a.panel_worktree()
            .unwrap_or_default()
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_string()
    };
    // The demo's detail has one worktree in failure: quiet-river.
    a.update(UiEvent::Action(UiAction::AttentionNext));
    assert_eq!(here(&a), "quiet-river");
    assert!(a.notice.as_deref().unwrap_or("").contains("quiet-river"));
    // Alone, and already there: nothing else asks for you.
    a.update(UiEvent::Action(UiAction::AttentionNext));
    assert_eq!(a.notice.as_deref(), Some("nothing needs attention"));
    // An agent blocked on you outranks the failure, and the key then cycles.
    a.update(UiEvent::Net(NetEvent::Activity {
        session: "agent-2c91".into(),
        state: "blocked".into(),
    }));
    select(&mut a, "thegn/main");
    a.update(UiEvent::Action(UiAction::AttentionNext));
    assert_eq!(here(&a), "merry-stream", "blocked first");
    a.update(UiEvent::Action(UiAction::AttentionNext));
    assert_eq!(here(&a), "quiet-river");
    a.update(UiEvent::Action(UiAction::AttentionNext));
    assert_eq!(here(&a), "merry-stream", "wraps");
}

fn field_preedit(a: &App, label: &str) -> Option<String> {
    use crate::app::dialog::Field;
    a.dialog.as_ref()?.fields.iter().find_map(|f| match f {
        Field::Text {
            label: l, input, ..
        } if l == label => Some(input.preedit().map(|p| p.text.clone())),
        _ => None,
    })?
}

#[test]
fn ime_composition_and_commit_land_in_the_dialogs_focused_field_and_never_the_pane() {
    use crate::app::dialog::Focus;
    use crate::app::input::ImeTarget;
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    assert!(matches!(a.ime_target(), ImeTarget::Pane(_)));
    a.update(UiEvent::Action(UiAction::NewWorktree));
    assert_eq!(
        a.ime_target(),
        ImeTarget::Dialog,
        "a dialog is modal: composition goes to its field"
    );
    let area = a
        .ime_cursor_area()
        .expect("the candidate window opens at the field");
    let panel = a
        .dialog
        .as_ref()
        .unwrap()
        .geom(a.layout().window, a.scale)
        .panel;
    assert!(
        area.0 >= panel.x && area.1 >= panel.y && area.0 + area.2 <= panel.x + panel.w + 0.5,
        "{area:?} inside {panel:?}"
    );

    a.update(UiEvent::ImePreedit {
        text: "にほ".into(),
        cursor: Some((0, 3)),
    });
    assert_eq!(
        field_preedit(&a, "Branch").as_deref(),
        Some("にほ"),
        "drawn in the field, not yet text"
    );
    assert_eq!(
        a.dialog.as_ref().and_then(|d| d.text_of("Branch")),
        Some("")
    );
    let fx = a.update(UiEvent::Ime("日本".into()));
    assert!(
        fx.iter()
            .all(|e| !matches!(e, Effect::Net(NetCmd::Input { .. }))),
        "nothing reached the pane"
    );
    assert_eq!(
        a.dialog.as_ref().and_then(|d| d.text_of("Branch")),
        Some("日本")
    );
    assert_eq!(
        field_preedit(&a, "Branch"),
        None,
        "the commit ends the composition"
    );
    assert_eq!(a.preedit(), None);

    // Losing the window's focus drops a composition in flight.
    a.update(UiEvent::ImePreedit {
        text: "x".into(),
        cursor: None,
    });
    assert!(field_preedit(&a, "Branch").is_some());
    a.update(UiEvent::Focused(false));
    assert_eq!(field_preedit(&a, "Branch"), None);

    // A button has no text to compose into: nowhere, and no preedit is shown.
    a.dialog.as_mut().unwrap().focus = Focus::Button(0);
    assert_eq!(
        a.ime_target(),
        ImeTarget::Nowhere,
        "never the pane under the dialog"
    );
    assert_eq!(a.ime_cursor_area(), None);
    a.update(UiEvent::ImePreedit {
        text: "y".into(),
        cursor: None,
    });
    assert_eq!(field_preedit(&a, "Branch"), None);
}

#[test]
fn a_dialog_in_flight_takes_no_composition() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewWorktree));
    a.dialog.as_mut().unwrap().busy = Some("Creating worktree…".into());
    assert_eq!(a.ime_target(), crate::app::input::ImeTarget::Nowhere);
}
