use super::*;
use crate::demo;
use crate::loop_core::{LoopCore, Painter};
use std::time::Duration;
use thegn_gfx::{FramePacer, Pace, Rect};
use thegn_ui_core::center::Move;
use thegn_ui_core::render_plan::{RenderPlan, plan};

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

#[test]
fn alt_w_opens_the_new_worktree_dialog_from_the_sidebar() {
    let mut a = app();
    a.update(key('w', Mods::ALT));
    assert!(matches!(
        a.dialog.as_ref().map(|dialog| &dialog.purpose),
        Some(crate::app::dialog::Purpose::NewWorktree { .. })
    ));
}

fn key(c: char, mods: Mods) -> UiEvent {
    UiEvent::Key(KeyInput {
        key: Some(Key::Char(c)),
        text: Some(c.to_string()),
        mods,
    })
}

fn named(k: Key) -> UiEvent {
    UiEvent::Key(KeyInput {
        key: Some(k),
        text: None,
        mods: Mods::NONE,
    })
}

fn cs() -> Mods {
    Mods::CTRL | Mods::SHIFT
}

fn nets(fx: &[Effect]) -> Vec<&NetCmd> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Net(c) => Some(c),
            _ => None,
        })
        .collect()
}

#[test]
fn all_audited_media_ids_resolve_to_native_actions_and_worker_commands() {
    let cases = [
        ("media-chapter-next", MediaCommand::ChapterNext),
        ("media-chapter-prev", MediaCommand::ChapterPrev),
        ("media-fullscreen", MediaCommand::Fullscreen),
        ("media-loop-cycle", MediaCommand::LoopCycle),
        ("media-next", MediaCommand::Next),
        ("media-play-pause", MediaCommand::PlayPause),
        ("media-previous", MediaCommand::Previous),
        ("media-seek-back", MediaCommand::SeekBack),
        ("media-seek-forward", MediaCommand::SeekForward),
        ("media-select-player", MediaCommand::ListPlayers),
        ("media-select-playlist", MediaCommand::ListPlaylists),
        ("media-shuffle-toggle", MediaCommand::ShuffleToggle),
        ("media-volume-down", MediaCommand::VolumeDown),
        ("media-volume-up", MediaCommand::VolumeUp),
    ];
    for (id, expected) in cases {
        let action = UiAction::from_id(id).unwrap_or_else(|| panic!("{id} is registered"));
        let mut app = app();
        let effects = app.update(UiEvent::Action(action));
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Media(command) if command == &expected)),
            "{id} must reach the seat-local media worker"
        );
    }

    let mut app = app();
    let effects = app.update(UiEvent::Action(
        UiAction::from_id("media-open-panel").expect("panel action is registered"),
    ));
    assert!(matches!(
        app.surfaces.overlay,
        Some(crate::surfaces::Overlay::Media(_))
    ));
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Media(MediaCommand::Refresh)))
    );
}

#[test]
fn media_adapter_failure_is_shown_in_the_panel_and_status_notice() {
    let mut app = app();
    app.update(UiEvent::Action(UiAction::MediaOpenPanel));
    app.update(UiEvent::MediaSnapshot(Err("permission denied".into())));
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|notice| notice.contains("permission denied"))
    );
    let Some(crate::surfaces::Overlay::Media(state)) = app.surfaces.overlay.as_ref() else {
        panic!("media panel remains open after a control failure");
    };
    assert_eq!(state.error.as_deref(), Some("permission denied"));
}

/// Let the pending session save fire, so the next assertion about timers sees
/// only what is still pending (a save is a deadline that exists only while a
/// change waits to be written).
fn saved(a: &mut App) -> Vec<Effect> {
    let due = a.next_deadline().unwrap_or_else(Instant::now);
    a.update(UiEvent::Deadline {
        now: due + Duration::from_secs(1),
    })
}

fn plan_of(a: &mut App) -> RenderPlan {
    let (d, _) = a.take_damage();
    plan(&d, &a.overlays())
}

#[derive(Default)]
struct LayoutDeltaPainter {
    full_rebuilds: u32,
    presents: u32,
}

impl Painter for LayoutDeltaPainter {
    fn rebuild_full(&mut self) {
        self.full_rebuilds += 1;
    }

    fn rebuild_incremental(&mut self, _: &[u32], _: bool, _: bool, _: bool) {
        panic!("a layout change must rebuild the full frame");
    }

    fn present(&mut self) -> bool {
        self.presents += 1;
        true
    }
}

#[test]
fn layout_delta_schedules_one_full_frame_then_attached_quiet_wake_skips() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    a.update(UiEvent::Action(UiAction::SplitRight));
    let visible_pane = a.tabs[a.active].focus;
    a.update(UiEvent::Net(NetEvent::PaneStatus {
        pane: visible_pane,
        status: PaneStatus::Attached { cols: 80, rows: 24 },
    }));
    assert!(matches!(
        a.panes[&visible_pane].status,
        PaneStatus::Attached { .. }
    ));

    // Settle startup/layout and attach damage before the reducer's layout-only delta.
    a.take_damage();
    let old_tree = a.tabs[a.active].tree.clone();
    a.update(UiEvent::Action(UiAction::LayoutPreset("even-rows".into())));
    assert_ne!(
        a.tabs[a.active].tree, old_tree,
        "the visible tab layout changed"
    );
    let (delta_damage, urgent) = a.take_damage();
    assert!(delta_damage.full || delta_damage.switch || delta_damage.chrome);
    assert!(!delta_damage.bars && !delta_damage.statusbar && !delta_damage.sidebar);

    let mut core = LoopCore::new(FramePacer::default());
    core.merge(delta_damage, urgent);
    let mut painter = LayoutDeltaPainter::default();
    let now = Instant::now();
    assert_eq!(
        core.schedule(now),
        Pace::Now,
        "the delta schedules a redraw"
    );
    assert_eq!(core.frame(now, &mut painter), RenderPlan::Full);
    assert_eq!((painter.full_rebuilds, painter.presents), (1, 1));

    // The pane remains attached. A spurious wake with no new app damage skips all painter work.
    assert!(matches!(
        a.panes[&visible_pane].status,
        PaneStatus::Attached { .. }
    ));
    let effects = a.update(UiEvent::Net(NetEvent::PaneStatus {
        pane: visible_pane,
        status: PaneStatus::Attached { cols: 80, rows: 24 },
    }));
    assert!(
        effects.is_empty(),
        "an unchanged attached status has no effects"
    );
    let (attached_damage, attached_urgent) = a.take_damage();
    core.merge(attached_damage, attached_urgent);
    assert_eq!(core.schedule(now), Pace::Idle);
    let before = core.counters();
    assert_eq!(core.frame(now, &mut painter), RenderPlan::Skip);
    assert_eq!((painter.full_rebuilds, painter.presents), (1, 1));
    assert_eq!(core.counters().full_rebuilds, before.full_rebuilds);
    assert_eq!(core.counters().presents, before.presents);
}

#[test]
fn sidebar_model_is_built_from_the_dto_lists() {
    let a = app();
    let repos = a
        .rows
        .iter()
        .filter(|r| matches!(r.kind, RowKind::Repo { .. }))
        .count();
    let wts = a
        .rows
        .iter()
        .filter(|r| matches!(r.kind, RowKind::Worktree { .. }))
        .count();
    let sess = a
        .rows
        .iter()
        .filter(|r| matches!(r.kind, RowKind::Session { .. }))
        .count();
    assert_eq!((repos, wts, sess), (2, 5, 6));
    // The first worktree is selected so the panel has something to show.
    assert!(matches!(a.selected, Some(RowKey::Worktree(_))));
}

#[test]
fn redraw_requests_a_full_frame_without_refreshing_daemon_state() {
    let mut a = app();
    let fx = a.update(UiEvent::Action(UiAction::Redraw));
    assert!(nets(&fx).is_empty(), "redraw is a window-local action");
    assert_eq!(plan_of(&mut a), RenderPlan::Full);
}

#[test]
fn native_host_only_actions_report_the_platform_gap_without_network_effects() {
    let cases = [
        (
            UiAction::ToggleCorner,
            "toggle corner overlay",
            "Corner video pins are unavailable in the native GUI; they require the TUI's local terminal graphics path.",
        ),
        // `toggle-recorder` is no longer here: the GUI records its composed
        // view itself (`Effect::ToggleRecorder`), so it has no platform gap.
    ];
    for (action, query, expected) in cases {
        let mut a = app();
        a.update(UiEvent::Action(UiAction::OpenPalette));
        for c in query.chars() {
            a.update(key(c, Mods::NONE));
        }
        let items = &a.palette.as_ref().expect("palette open").items;
        assert_eq!(items.first().map(|item| &item.action), Some(&action));
        let fx = a.update(named(Key::Enter));
        assert!(a.palette.is_none(), "palette activation closes normally");
        assert_eq!(a.notice.as_deref(), Some(expected));
        assert!(
            nets(&fx).is_empty(),
            "host-only feedback must not call the daemon"
        );
        let (damage, urgent) = a.take_damage();
        assert!(damage.statusbar, "feedback must repaint the status area");
        assert!(urgent, "feedback must be visible immediately");
    }
}

#[test]
fn profile_picker_opens_injected_choices_and_emits_only_the_selected_profile() {
    let mut a = app();
    a.set_profile_actions(
        "work".into(),
        vec![
            UiAction::SwitchProfileTo("default".into()),
            UiAction::SwitchProfileTo("work".into()),
        ],
    );
    a.update(UiEvent::Action(UiAction::SwitchProfile));
    let items = &a.palette.as_ref().expect("profile picker open").items;
    assert_eq!(items.len(), 2);
    assert_eq!(items[1].label, "Profile: work ✓ (current)");
    for c in "default".chars() {
        a.update(key(c, Mods::NONE));
    }
    let fx = a.update(named(Key::Enter));
    assert!(a.palette.is_none(), "selection closes the palette");
    assert!(
        fx.iter()
            .any(|effect| matches!(effect, Effect::OpenProfile(name) if name == "default"))
    );
}

#[cfg(target_arch = "wasm32")]
#[test]
fn browser_profile_action_reports_its_platform_limit_immediately() {
    let mut a = app();
    let fx = a.update(UiEvent::Action(UiAction::SwitchProfile));
    assert!(
        a.palette.is_none(),
        "the browser has no native profile picker"
    );
    assert_eq!(
        a.notice.as_deref(),
        Some("Profile switching requires the native desktop client.")
    );
    assert!(nets(&fx).is_empty());
    let (damage, urgent) = a.take_damage();
    assert!(damage.statusbar);
    assert!(urgent);
}

#[test]
fn redraw_is_searchable_and_dispatches_from_the_palette_by_keyboard_and_pointer() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::OpenPalette));
    for c in "redraw screen".chars() {
        a.update(key(c, Mods::NONE));
    }
    let items = &a.palette.as_ref().expect("palette open").items;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].action, UiAction::Redraw);
    let fx = a.update(named(Key::Enter));
    assert!(a.palette.is_none());
    assert!(
        nets(&fx).is_empty(),
        "palette redraw does not refresh daemon state"
    );
    assert_eq!(plan_of(&mut a), RenderPlan::Full);

    a.take_damage();
    a.update(UiEvent::Action(UiAction::OpenPalette));
    for c in "redraw screen".chars() {
        a.update(key(c, Mods::NONE));
    }
    let row = a.palette_geom().expect("palette geometry").items[0];
    a.update(UiEvent::PointerMoved {
        x: row.x + row.w / 2.0,
        y: row.y + row.h / 2.0,
    });
    let fx = a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    assert!(a.palette.is_none());
    assert!(
        nets(&fx).is_empty(),
        "palette redraw does not refresh daemon state"
    );
    assert_eq!(plan_of(&mut a), RenderPlan::Full);
}

#[test]
fn pre_existing_sessions_attach_as_observers_and_never_type_or_resize() {
    let mut a = app();
    let fx = a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    let cmds = nets(&fx);
    assert!(
        matches!(cmds.as_slice(), [NetCmd::Attach { interactive: false, rows: 30, cols: 100, session, .. }, NetCmd::Unsubscribe(_), NetCmd::Subscribe(Topic::Panel { .. })] if session == "build-7f3a"),
        "{cmds:?}"
    );
    assert_eq!(a.tabs.len(), 1);
    assert_eq!(a.focus, Focus::Center);
    // Keys, IME and geometry changes send nothing to the PTY.
    let mut all = Vec::new();
    all.extend(a.update(key('x', Mods::NONE)));
    all.extend(a.update(named(Key::Enter)));
    all.extend(a.update(UiEvent::Ime("é".into())));
    all.extend(a.update(UiEvent::Resized {
        width: 1200,
        height: 700,
    }));
    all.extend(a.update(UiEvent::Action(UiAction::SplitRight)));
    let cmds = nets(&all);
    assert!(
        cmds.iter().all(|c| !matches!(
            c,
            NetCmd::Input { pane: 1, .. } | NetCmd::Resize { pane: 1, .. }
        )),
        "observer pane got input/resize: {cmds:?}"
    );
    // Killing it from the palette is refused.
    a.update(UiEvent::Action(UiAction::FocusPane(Move::Left)));
    assert_eq!(a.focused().map(|p| p.id), Some(1));
    let fx = a.update(UiEvent::Action(UiAction::KillSession));
    assert!(nets(&fx).is_empty());
    assert!(a.dialog.is_none());
    assert!(
        a.surfaces
            .toasts
            .items()
            .iter()
            .any(|t| t.text.contains("kill refused")),
        "the refusal is said"
    );
}

#[test]
fn toggling_interactive_reattaches_and_then_types_and_resizes() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::AttachSession(
        "shell-0001".into(),
    )));
    let fx = a.update(key('i', cs()));
    let cmds = nets(&fx);
    let content = a.layout().panes[0].content;
    let fit = a.fit(content);
    assert!(
        matches!(cmds.as_slice(), [NetCmd::Attach { interactive: true, rows, cols, .. }] if (*rows, *cols) == fit),
        "{cmds:?}"
    );
    let fx = a.update(key('x', Mods::NONE));
    assert!(matches!(nets(&fx).as_slice(), [NetCmd::Input { bytes, .. }] if bytes == b"x"));
    let fx = a.update(UiEvent::Resized {
        width: 1400,
        height: 900,
    });
    assert!(
        matches!(nets(&fx).as_slice(), [NetCmd::Resize { .. }]),
        "{:?}",
        nets(&fx)
    );
}

#[test]
fn new_sessions_are_interactive_and_sized_to_their_pane() {
    let mut a = app();
    let fx = a.update(key('n', cs()));
    let cmds = nets(&fx);
    let NetCmd::Open {
        pane,
        rows,
        cols,
        worktree,
        ..
    } = cmds[0]
    else {
        panic!("{cmds:?}")
    };
    assert_eq!(*worktree, a.panel_worktree());
    let g = a.layout().panes[0];
    assert_eq!(g.id, *pane);
    assert_eq!((*rows, *cols), a.fit(g.content));
    assert!(a.panes[pane].interactive && a.panes[pane].owned);
    // Typing goes to it (and Ctrl+K is the shell's, not the palette's).
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane: *pane,
        session: "s-new".into(),
    }));
    let fx = a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Char('k')),
        text: None,
        mods: Mods::CTRL,
    }));
    assert!(matches!(nets(&fx).as_slice(), [NetCmd::Input { bytes, .. }] if bytes == &[0x0b]));
    assert!(a.palette.is_none());
}

#[test]
fn tab_and_pane_lifecycle() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    let fx = a.update(UiEvent::Action(UiAction::SplitRight));
    assert!(matches!(nets(&fx).first(), Some(NetCmd::Open { .. })));
    a.update(UiEvent::Action(UiAction::SplitDown));
    assert_eq!(a.tabs.len(), 1);
    assert_eq!(a.tabs[0].tree.pane_ids().len(), 3);
    assert_eq!(a.layout().panes.len(), 3);
    // A second tab in the same worktree.
    a.update(UiEvent::Action(UiAction::NewSession));
    assert_eq!((a.tabs.len(), a.active), (2, 1));
    a.update(UiEvent::Action(UiAction::NextTab));
    assert_eq!(a.active, 0);
    // Close the focused pane: detach only, the tab stays.
    let focus = a.tabs[0].focus;
    let fx = a.update(UiEvent::Action(UiAction::ClosePane));
    // The survivors reflow into the freed space, so they may be resized (the
    // driver parks a resize for a pane whose session id is still unknown);
    // the one detach is the closed pane's.
    let detaches: Vec<_> = nets(&fx)
        .into_iter()
        .filter(|c| matches!(c, NetCmd::Detach { .. }))
        .collect();
    assert!(
        matches!(detaches.as_slice(), [NetCmd::Detach { pane }] if *pane == focus),
        "{detaches:?}"
    );
    assert!(!a.panes.contains_key(&focus));
    assert_eq!(a.tabs[0].tree.pane_ids().len(), 2);
    // Close the whole tab: every pane detaches; nothing is killed.
    let fx = a.update(UiEvent::Action(UiAction::CloseTab(0)));
    let cmds = nets(&fx);
    assert_eq!(
        cmds.iter()
            .filter(|c| matches!(c, NetCmd::Detach { .. }))
            .count(),
        2
    );
    assert!(cmds.iter().all(|c| !matches!(c, NetCmd::Kill { .. })));
    assert_eq!((a.tabs.len(), a.active), (1, 0));
    // Middle-click on the remaining tab closes it.
    let t = a.layout().tabs[0].rect;
    a.update(UiEvent::PointerMoved {
        x: t.x + 20.0,
        y: t.y + 10.0,
    });
    a.update(UiEvent::Button {
        button: PointerButton::Middle,
        pressed: true,
    });
    assert!(a.tabs.is_empty() && a.panes.is_empty());
    assert_eq!(a.focus, Focus::Sidebar);
}

#[test]
fn palette_filters_and_dispatches() {
    let mut a = app();
    a.update(key('p', cs()));
    assert!(a.palette.is_some());
    assert!(a.overlays().layers);
    for c in "new shell".chars() {
        a.update(key(c, Mods::NONE));
    }
    let top = a.palette.as_ref().unwrap().items[0].action.clone();
    assert_eq!(top, UiAction::NewSession);
    let fx = a.update(named(Key::Enter));
    assert!(a.palette.is_none());
    assert!(matches!(nets(&fx).as_slice(), [NetCmd::Open { .. }]));
    // Esc closes without running.
    a.update(UiEvent::Action(UiAction::OpenPalette));
    let fx = a.update(named(Key::Escape));
    assert!(a.palette.is_none() && nets(&fx).is_empty());
    // Ctrl+Space opens it while keys are not going to an interactive pane.
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Char(' ')),
        text: None,
        mods: Mods::CTRL,
    }));
    assert!(a.palette.is_some());
}

#[test]
fn palette_natural_queries_rank_read_surfaces_before_git_mutations() {
    for (query, expected) in [
        ("diff", UiAction::ShowDiff),
        ("pull req", UiAction::OpenPr),
        ("checks", UiAction::OpenCi),
        ("queues", UiAction::OpenMergeQueue),
        ("settings", UiAction::OpenSettings),
        ("help", UiAction::OpenHelp),
    ] {
        let mut a = app();
        a.update(UiEvent::Action(UiAction::OpenPalette));
        for c in query.chars() {
            a.update(key(c, Mods::NONE));
        }
        assert_eq!(
            a.palette
                .as_ref()
                .and_then(|p| p.items.first())
                .map(|i| &i.action),
            Some(&expected),
            "query {query:?}"
        );
    }
    let mut a = app();
    a.update(UiEvent::Action(UiAction::OpenPalette));
    for c in "pull".chars() {
        a.update(key(c, Mods::NONE));
    }
    assert_ne!(
        a.palette.as_ref().unwrap().items.first().map(|i| &i.action),
        Some(&UiAction::GitPull),
        "a shared read/mutate prefix never defaults to the mutation"
    );
}

#[test]
fn sidebar_click_attaches_and_keyboard_navigates() {
    let mut a = app();
    let l = a.layout();
    let side = l.sidebar.unwrap();
    let (rects, _) = layout::sidebar_rows(&a.rows, side, a.scale);
    let i = a
        .rows
        .iter()
        .position(|r| r.key == RowKey::Session("top-a1b2".into()))
        .unwrap();
    a.update(UiEvent::PointerMoved {
        x: rects[i].x + 30.0,
        y: rects[i].y + 5.0,
    });
    let fx = a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    assert!(
        matches!(nets(&fx).as_slice(), [NetCmd::Attach { session, interactive: false, .. }] if session == "top-a1b2")
    );
    // Clicking it again switches to the existing tab instead of attaching twice.
    let fx = a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    assert!(nets(&fx).is_empty());
    assert_eq!(a.tabs.len(), 1);
    // Keyboard: focus the sidebar, walk down, Enter attaches the next session.
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    a.update(named(Key::Down));
    let sel = a.selected.clone().unwrap();
    assert_eq!(sel, a.rows[i + 1].key);
    let fx = a.update(named(Key::Enter));
    assert_eq!(a.tabs.len(), 1 + usize::from(!nets(&fx).is_empty()));
}

#[test]
fn pane_output_is_a_panes_plan_and_never_chrome() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    a.update(UiEvent::Action(UiAction::AttachSession(
        "agent-2c91".into(),
    )));
    plan_of(&mut a);
    // A fresh pane's term starts dirty; drain it.
    a.update(UiEvent::PaneOutput {
        now: Instant::now(),
    });
    plan_of(&mut a);
    // Output into the visible pane (tab 2) and into the hidden one (tab 1).
    for p in a.panes.values() {
        p.term.feed(b"hello\r\n");
        p.term.mark_dirty();
    }
    a.update(UiEvent::PaneOutput {
        now: Instant::now(),
    });
    let (d, urgent) = a.take_damage();
    assert!(!urgent, "output is paced, not immediate");
    let visible = a.tabs[a.active].focus;
    assert_eq!(
        plan(&d, &a.overlays()),
        RenderPlan::Incremental {
            panes: vec![visible],
            bars: false,
            statusbar: false,
            sidebar: false
        }
    );
}

#[test]
fn hidden_terminal_output_updates_content_without_pane_damage() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    let id = a.tab().unwrap().focus;
    a.update(UiEvent::Resized {
        width: 500,
        height: 700,
    });
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    assert!(
        a.layout().panes.is_empty(),
        "the sidebar replaces the panes"
    );
    plan_of(&mut a);

    let term = a.panes[&id].term.clone();
    term.feed(b"hidden terminal update\r\n");
    term.publish();
    term.mark_dirty();
    a.update(UiEvent::PaneOutput {
        now: Instant::now(),
    });

    assert_eq!(plan_of(&mut a), RenderPlan::Skip);
    let mut snapshot = thegn_term::rich::RichSnapshot::default();
    term.snapshot_full(&mut snapshot);
    assert!(
        crate::app::selection::snapshot_text(&snapshot).contains("hidden terminal update"),
        "hidden output remains in the terminal contents"
    );
}

#[test]
fn leaving_the_narrow_terminal_zone_closes_its_live_search() {
    let mut a = app();
    a.update(UiEvent::Resized {
        width: 500,
        height: 700,
    });
    a.update(UiEvent::Action(UiAction::NewSession));
    a.update(UiEvent::Action(UiAction::SearchPane));
    for c in "needle".chars() {
        a.update(key(c, Mods::NONE));
    }
    assert_eq!(
        a.search().map(|s| s.input.text().to_string()).as_deref(),
        Some("needle")
    );

    a.update(UiEvent::Action(UiAction::ToggleSidebar));

    assert_eq!(a.focus, Focus::Sidebar);
    assert!(a.layout().sidebar.is_some());
    assert!(
        a.search().is_none(),
        "hidden pane no longer owns search input"
    );

    a.update(UiEvent::Action(UiAction::ToggleSidebar));
    assert_eq!(a.focus, Focus::Center);
    a.update(UiEvent::Action(UiAction::SearchPane));
    assert!(a.search().is_some());
    a.update(UiEvent::Action(UiAction::TogglePanel));
    assert_eq!(a.focus, Focus::Panel);
    assert!(a.search().is_none(), "details also hides the searched pane");
}

#[test]
fn search_pane_does_not_open_for_a_pane_hidden_by_the_narrow_zone() {
    let mut a = app();
    a.update(UiEvent::Resized {
        width: 500,
        height: 700,
    });
    a.update(UiEvent::Action(UiAction::NewSession));
    a.update(UiEvent::Action(UiAction::ToggleSidebar));
    assert!(a.layout().panes.is_empty(), "the terminal pane is hidden");

    a.update(UiEvent::Action(UiAction::SearchPane));

    assert!(a.search().is_none());
}

#[test]
fn hidden_sidebar_update_preserves_and_reclamps_scroll() {
    let mut a = app();
    a.update(UiEvent::TouchDevice(true));
    a.update(UiEvent::Resized {
        width: 500,
        height: 300,
    });
    a.update(UiEvent::Action(UiAction::NewSession));
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    let old_max = a.max_scroll();
    assert!(old_max > 0.0);
    a.scroll = old_max;
    a.scroll_target = old_max;
    a.update(UiEvent::Action(UiAction::FocusCenter));
    assert!(a.layout().sidebar.is_none(), "the sidebar is off screen");
    assert!(a.touch_accessory_visible());

    let mut shorter_roster = demo::worktrees();
    shorter_roster.truncate(2);
    a.update(UiEvent::Net(NetEvent::worktrees(shorter_roster)));

    a.update(UiEvent::Action(UiAction::FocusSidebar));
    let new_max = a.max_scroll();
    assert!(
        new_max > 0.0,
        "the hidden sidebar still has scrollable rows"
    );
    assert!(new_max < old_max, "the roster update shortened the list");
    assert_eq!(a.scroll, new_max);
    assert_eq!(a.scroll_target, new_max);
}

#[test]
fn closing_last_tab_with_hidden_sidebar_does_not_repeat_chrome_damage() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    a.update(UiEvent::Action(UiAction::ToggleSidebar));
    assert!(!a.sidebar_visible);

    a.update(UiEvent::Action(UiAction::CloseTab(0)));
    assert!(a.tabs.is_empty());
    assert_eq!(a.focus, Focus::Center);
    plan_of(&mut a);

    a.update(UiEvent::PaneOutput {
        now: Instant::now(),
    });
    assert_eq!(plan_of(&mut a), RenderPlan::Skip);
}

#[test]
fn no_events_means_no_frame() {
    let mut a = app();
    assert_eq!(plan_of(&mut a), RenderPlan::Skip);
    // A wake with nothing dirty is still nothing.
    a.update(UiEvent::PaneOutput {
        now: Instant::now(),
    });
    assert_eq!(plan_of(&mut a), RenderPlan::Skip);
    // Moving the pointer within the same element repaints nothing.
    a.update(UiEvent::PointerMoved { x: 800.0, y: 500.0 });
    plan_of(&mut a);
    a.update(UiEvent::PointerMoved { x: 801.0, y: 501.0 });
    assert_eq!(plan_of(&mut a), RenderPlan::Skip);
}

#[test]
fn hover_and_selection_damage_only_the_sidebar() {
    let mut a = app();
    let side = a.layout().sidebar.unwrap();
    let (rects, _) = layout::sidebar_rows(&a.rows, side, a.scale);
    a.update(UiEvent::PointerMoved {
        x: rects[2].x + 30.0,
        y: rects[2].y + 5.0,
    });
    assert!(matches!(
        plan_of(&mut a),
        RenderPlan::Incremental { sidebar: true, .. }
    ));
    a.update(UiEvent::PointerMoved {
        x: rects[3].x + 30.0,
        y: rects[3].y + 5.0,
    });
    assert!(matches!(
        plan_of(&mut a),
        RenderPlan::Incremental { sidebar: true, .. }
    ));
}

#[test]
fn dragging_borders_resizes_zones_and_interactive_ptys() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    a.update(UiEvent::Action(UiAction::SplitRight));
    let ids = a.tabs[0].tree.pane_ids();
    for (i, id) in ids.iter().enumerate() {
        a.update(UiEvent::Net(NetEvent::PaneSession {
            pane: *id,
            session: format!("s{i}"),
        }));
    }
    a.take_damage();
    // Drag the split border 200px left.
    let sp = a.layout().splitters[0].clone();
    a.update(UiEvent::PointerMoved {
        x: sp.line.x,
        y: 500.0,
    });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    let fx = a.update(UiEvent::PointerMoved {
        x: sp.line.x - 200.0,
        y: 500.0,
    });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    });
    let resized = nets(&fx)
        .iter()
        .filter(|c| matches!(c, NetCmd::Resize { .. }))
        .count();
    assert_eq!(resized, 2, "both panes of the pair get their new size");
    assert_eq!(a.layout().splitters[0].line.x, sp.line.x - 200.0);
    // Drag the sidebar edge.
    let e = a.layout().sidebar_edge.unwrap();
    a.update(UiEvent::PointerMoved {
        x: e.x + 2.0,
        y: 500.0,
    });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    a.update(UiEvent::PointerMoved { x: 400.0, y: 500.0 });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    });
    assert_eq!(a.sidebar_w, 400.0);
    assert_eq!(a.layout().sidebar.unwrap().w, 400.0);
}

#[test]
fn panel_follows_selection_and_degrades() {
    let mut a = app();
    let wt = a.panel_worktree().unwrap();
    a.update(UiEvent::Net(NetEvent::panel(
        wt.clone(),
        PanelData {
            index_tree: None,
            git: Ok(vec![]),
            pr: Err(crate::net::PanelErr::classify(Some(404), None, "x")),
            ci: Err(crate::net::PanelErr::classify(None, None, "y")),
        },
    )));
    assert!(matches!(a.panel.get(&wt), Some(PanelState::Ready(_))));
    // Selecting another worktree asks for its facts.
    let other = a
        .worktrees
        .iter()
        .map(|w| w.path.clone())
        .find(|p| *p != wt)
        .unwrap();
    let mut fx = Vec::new();
    a.select(RowKey::Worktree(other.clone()), &mut fx);
    assert!(
        matches!(nets(&fx).as_slice(), [NetCmd::Unsubscribe(Topic::Panel { worktree: old, .. }), NetCmd::Subscribe(Topic::Panel { worktree, .. })] if *worktree == other && *old == wt),
        "the old panel is dropped and the new one followed: {:?}",
        nets(&fx)
    );
}

#[test]
fn smooth_wheel_scroll_animates_then_settles() {
    let mut a = app();
    a.update(UiEvent::Resized {
        width: 1600,
        height: 300,
    });
    let side = a.layout().sidebar.unwrap();
    a.update(UiEvent::PointerMoved {
        x: side.x + 20.0,
        y: side.y + 60.0,
    });
    a.take_damage();
    a.update(UiEvent::Wheel {
        dx: 0.0,
        dy: -1.0,
        pixels: false,
    });
    assert!(a.animating());
    let (d, urgent) = a.take_damage();
    assert!(d.sidebar && urgent, "the notch itself is input");
    let mut frames = 0;
    while a.animating() && frames < 100 {
        a.update(UiEvent::FramePresented);
        let (d, urgent) = a.take_damage();
        assert!(d.sidebar && !urgent && !d.chrome && !d.full);
        frames += 1;
    }
    assert!(frames > 2 && frames < 40, "{frames}");
    assert!(a.scroll > 0.0);
    // Settled: presenting again costs nothing.
    a.update(UiEvent::FramePresented);
    assert_eq!(plan_of(&mut a), RenderPlan::Skip);
}

#[test]
fn every_toolbar_action_is_reachable_by_mouse() {
    let mut a = app();
    let click = |a: &mut App, r: Rect| {
        a.update(UiEvent::PointerMoved {
            x: r.x + r.w / 2.0,
            y: r.y + r.h / 2.0,
        });
        let fx = a.update(UiEvent::Button {
            button: PointerButton::Left,
            pressed: true,
        });
        a.update(UiEvent::Button {
            button: PointerButton::Left,
            pressed: false,
        });
        fx
    };
    // Masthead: palette chip, sidebar and panel toggles.
    let l = a.layout();
    click(&mut a, l.mast_palette);
    assert!(a.palette.is_some());
    a.update(named(Key::Escape));
    click(&mut a, l.mast_sidebar);
    assert!(!a.sidebar_visible);
    let l = a.layout();
    click(&mut a, l.mast_sidebar);
    click(&mut a, l.mast_panel);
    assert!(a.sidebar_visible && !a.panel_visible);
    // A pane's header: split right, split down, mode toggle, close.
    a.update(UiEvent::Action(UiAction::AttachSession("logs-55e0".into())));
    let p = a.layout().panes[0];
    let fx = click(&mut a, p.buttons[1]);
    assert!(
        matches!(nets(&fx).as_slice(), [NetCmd::Open { .. }, ..]),
        "{:?}",
        nets(&fx)
    );
    assert_eq!(a.tabs[0].tree.pane_ids().len(), 2);
    let p = *a.layout().panes.iter().find(|g| g.id == 1).unwrap();
    click(&mut a, p.buttons[2]);
    assert_eq!(a.tabs[0].tree.pane_ids().len(), 3);
    let p = *a.layout().panes.iter().find(|g| g.id == 1).unwrap();
    let fx = click(&mut a, p.mode);
    assert!(
        matches!(
            nets(&fx).as_slice(),
            [
                NetCmd::Attach {
                    pane: 1,
                    interactive: true,
                    ..
                },
                ..
            ]
        ),
        "{:?}",
        nets(&fx)
    );
    let p = *a.layout().panes.iter().find(|g| g.id == 1).unwrap();
    let fx = click(&mut a, p.buttons[3]);
    assert!(
        nets(&fx)
            .iter()
            .any(|c| matches!(c, NetCmd::Detach { pane: 1 }))
    );
    assert_eq!(a.tabs[0].tree.pane_ids().len(), 2);
}

/// Leader (Ctrl+Shift+Space), then `c`.
fn leader_then(a: &mut App, c: char) -> Vec<Effect> {
    a.update(key(' ', cs()));
    a.update(key(c, Mods::NONE))
}

#[test]
fn browser_safe_alternates_dispatch_where_no_program_is_typing() {
    let mut a = app();
    // The sidebar has focus: Ctrl+Space and the Alt chords are app chords.
    a.update(ctrl(' '));
    assert!(a.palette.is_some());
    a.update(named(Key::Escape));
    assert!(a.palette.is_none());
    a.update(key('g', Mods::ALT));
    assert!(!a.panel_visible);
    a.update(key('b', Mods::ALT));
    assert!(!a.sidebar_visible);
}

#[test]
fn the_leader_reaches_every_action_from_an_interactive_pane() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    assert!(a.typing());
    leader_then(&mut a, '\\');
    assert_eq!(a.tabs[0].tree.pane_ids().len(), 2);
    leader_then(&mut a, '-');
    assert_eq!(a.tabs[0].tree.pane_ids().len(), 3);
    leader_then(&mut a, 'w');
    assert_eq!(a.tabs[0].tree.pane_ids().len(), 2);
    a.update(UiEvent::Action(UiAction::AttachSession("top-a1b2".into())));
    assert_eq!(a.active, 1);
    leader_then(&mut a, '1');
    assert_eq!(a.active, 0);
    // A sequence leaves no timer behind (what is pending is only the save).
    saved(&mut a);
    assert_eq!(a.next_deadline(), None);
}

#[test]
fn a_pending_leader_shows_a_hint_has_a_deadline_and_times_out() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    saved(&mut a);
    let fx = a.update(key(' ', cs()));
    assert!(
        nets(&fx).is_empty(),
        "the leader is never typed into the shell"
    );
    assert_eq!(a.pending_keys().as_deref(), Some("Ctrl+Shift+Space"));
    assert!(
        a.notice
            .as_deref()
            .is_some_and(|n| n.contains("Ctrl+Shift+Space"))
    );
    assert!(!a.which_key().is_empty());
    let due = a
        .next_deadline()
        .expect("a pending sequence has a deadline");
    a.update(UiEvent::Deadline { now: due });
    assert_eq!(a.pending_keys(), None);
    assert_eq!(a.notice, None);
    assert_eq!(a.next_deadline(), None);
    // The next `b` is a letter for the shell again, not a sequence tail.
    let fx = a.update(key('b', Mods::NONE));
    assert!(matches!(nets(&fx).as_slice(), [NetCmd::Input { bytes, .. }] if bytes == b"b"));
}

#[test]
fn alt_chords_belong_to_the_shell_in_an_interactive_pane() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    for (c, bytes) in [
        ('b', b"\x1bb".to_vec()),
        ('w', b"\x1bw".to_vec()),
        ('1', b"\x1b1".to_vec()),
    ] {
        let fx = a.update(key(c, Mods::ALT));
        assert!(
            matches!(nets(&fx).as_slice(), [NetCmd::Input { bytes: b, .. }] if *b == bytes),
            "Alt+{c}"
        );
    }
    assert!(a.sidebar_visible && a.tabs[0].tree.pane_ids().len() == 1);
    // F1 and Alt+arrows too.
    let fx = a.update(UiEvent::Key(KeyInput {
        key: Some(Key::F(1)),
        text: None,
        mods: Mods::NONE,
    }));
    assert!(matches!(nets(&fx).as_slice(), [NetCmd::Input { bytes, .. }] if bytes == b"\x1bOP"));
    assert!(a.palette.is_none());
    // The same Alt+B with the sidebar focused toggles it.
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    a.update(key('b', Mods::ALT));
    assert!(!a.sidebar_visible);
}

#[test]
fn the_key_lock_sends_everything_but_the_lock_chord_to_the_program() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    a.update(key('K', cs()));
    assert!(a.key_lock());
    let fx = a.update(key('P', cs()));
    assert!(
        a.palette.is_none(),
        "the palette chord is the program's while locked"
    );
    assert!(!nets(&fx).is_empty());
    a.update(key('K', cs()));
    assert!(!a.key_lock());
    a.update(key('P', cs()));
    assert!(a.palette.is_some());
}

#[test]
fn user_keybinds_override_the_defaults_by_tui_action_id() {
    let mut a = app();
    let rep = a.apply_keybinds(&[("toggle-sidebar", "Ctrl Alt s"), ("nope", "x")]);
    assert_eq!(rep.errors.len(), 1);
    a.update(UiEvent::Action(UiAction::NewSession));
    a.update(key('s', Mods::CTRL | Mods::ALT));
    assert!(
        !a.sidebar_visible,
        "a user binding is reserved: it works while a shell is focused"
    );
    a.update(key('B', cs()));
    assert!(
        !a.sidebar_visible,
        "the default Ctrl+Shift+B was replaced, so it does nothing"
    );
}

#[test]
fn ime_composition_swallows_keys_and_the_commit_is_text() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    assert!(matches!(a.ime_target(), input::ImeTarget::Pane(_)));
    a.update(UiEvent::ImePreedit {
        text: "にほ".into(),
        cursor: Some((0, 3)),
    });
    assert_eq!(a.preedit().map(|p| p.text.as_str()), Some("にほ"));
    // Keys during composition are the IME's: nothing reaches the PTY.
    let fx = a.update(key('n', Mods::NONE));
    assert!(nets(&fx).is_empty());
    let fx = a.update(named(Key::Enter));
    assert!(nets(&fx).is_empty());
    let fx = a.update(UiEvent::Ime("日本".into()));
    assert!(
        matches!(nets(&fx).as_slice(), [NetCmd::Input { bytes, .. }] if bytes == "日本".as_bytes())
    );
    assert_eq!(a.preedit(), None);
    // Keys work again afterwards, and an empty preedit ends a composition.
    a.update(UiEvent::ImePreedit {
        text: "x".into(),
        cursor: None,
    });
    a.update(UiEvent::ImePreedit {
        text: String::new(),
        cursor: None,
    });
    assert_eq!(a.preedit(), None);
    let fx = a.update(key('n', Mods::NONE));
    assert!(matches!(nets(&fx).as_slice(), [NetCmd::Input { bytes, .. }] if bytes == b"n"));
    // Losing window focus drops a composition.
    a.update(UiEvent::ImePreedit {
        text: "x".into(),
        cursor: None,
    });
    a.update(UiEvent::Focused(false));
    assert_eq!(a.preedit(), None);
}

fn press_touch_control(a: &mut App) {
    use crate::surfaces::{SurfaceHit, TouchKey};
    let mut fx = Vec::new();
    assert!(a.surface_press(
        Hit::Surface(SurfaceHit::TouchKey(TouchKey::Control)),
        PointerButton::Left,
        &mut fx,
    ));
    assert!(a.touch_control);
}

/// A touch device typing into a shell, with the accessory row's Ctrl pressed.
fn app_with_touch_control() -> App {
    let mut a = app();
    a.update(UiEvent::TouchDevice(true));
    a.update(UiEvent::Action(UiAction::NewSession));
    assert!(a.touch_accessory_visible());
    press_touch_control(&mut a);
    a
}

fn pty_input(fx: &[Effect]) -> Vec<u8> {
    nets(fx)
        .into_iter()
        .filter_map(|c| match c {
            NetCmd::Input { bytes, .. } => Some(bytes.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

#[test]
fn touch_control_applies_to_the_next_ime_commit_only() {
    // A soft keyboard may capitalise the first letter by itself.
    for text in ["c", "C"] {
        let mut a = app_with_touch_control();
        let fx = a.update(UiEvent::Ime(text.into()));
        assert_eq!(pty_input(&fx), [0x03], "{text}");
        assert!(!a.touch_control);
        let fx = a.update(UiEvent::Ime(text.into()));
        assert_eq!(pty_input(&fx), text.as_bytes());
    }
}

#[test]
fn touch_control_applies_to_the_next_key_only() {
    let mut a = app_with_touch_control();
    let fx = a.update(key('c', Mods::NONE));
    assert_eq!(pty_input(&fx), [0x03]);
    assert!(!a.touch_control);
    let fx = a.update(key('c', Mods::NONE));
    assert_eq!(pty_input(&fx), b"c");

    // A dead key types nothing, so the latch waits for the text after it.
    press_touch_control(&mut a);
    let keyless = |text: Option<&str>| {
        UiEvent::Key(KeyInput {
            key: None,
            text: text.map(str::to_string),
            mods: Mods::NONE,
        })
    };
    assert!(pty_input(&a.update(keyless(None))).is_empty());
    assert!(a.touch_control);
    assert_eq!(pty_input(&a.update(keyless(Some("d")))), [0x04]);
    assert!(!a.touch_control);
}

#[test]
fn touch_control_leaves_a_multi_character_commit_as_text_and_clears() {
    let mut a = app_with_touch_control();
    let fx = a.update(UiEvent::Ime("cd".into()));
    assert_eq!(pty_input(&fx), b"cd");
    assert!(!a.touch_control);
}

#[test]
fn a_touch_control_latch_that_is_not_shown_does_not_alter_keys() {
    let mut a = app_with_touch_control();
    a.update(UiEvent::TouchDevice(false));
    assert!(!a.touch_accessory_visible());
    let fx = a.update(key('c', Mods::NONE));
    assert_eq!(pty_input(&fx), b"c");
}

#[test]
fn ime_commit_goes_to_the_palette_when_it_is_open() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::OpenPalette));
    a.update(UiEvent::ImePreedit {
        text: "に".into(),
        cursor: None,
    });
    assert!(matches!(a.ime_target(), input::ImeTarget::Palette));
    a.update(UiEvent::Ime("日".into()));
    assert_eq!(a.palette.as_ref().map(|p| p.query.as_str()), Some("日"));
}

#[test]
fn the_help_model_lists_the_keymap() {
    let a = app();
    let h = a.help();
    assert_eq!(h[0].title, "Global");
    assert!(
        h.iter()
            .flat_map(|g| &g.entries)
            .any(|e| e.id.as_deref() == Some("palette"))
    );
}

fn wt(a: &App, dir: &str) -> String {
    a.worktrees
        .iter()
        .map(|w| w.path.clone())
        .find(|p| p.ends_with(dir))
        .unwrap()
}

#[test]
fn the_panel_follows_the_focused_pane_until_a_sidebar_pick() {
    let mut a = app();
    // build-7f3a lives in merry-stream, logs-55e0 in quiet-river.
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    assert_eq!(a.panel_worktree(), Some(wt(&a, "merry-stream")));
    assert_eq!(a.selected, Some(RowKey::Worktree(wt(&a, "merry-stream"))));
    // A sidebar click on another worktree wins while focus stays put…
    let i = a
        .rows
        .iter()
        .position(|r| r.key == RowKey::Worktree(wt(&a, "quiet-river")))
        .unwrap();
    let side = a.layout().sidebar.unwrap();
    let (rects, _) = layout::sidebar_rows(&a.rows, side, a.scale);
    a.update(UiEvent::PointerMoved {
        x: rects[i].x + 40.0,
        y: rects[i].y + 5.0,
    });
    let fx = a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    assert_eq!(a.panel_worktree(), Some(wt(&a, "quiet-river")));
    assert!(nets(&fx).iter().any(|c| matches!(c, NetCmd::Subscribe(Topic::Panel { worktree, .. }) if worktree.ends_with("quiet-river"))));
    // …until the pane focus moves back into the center.
    let p = a.layout().panes[0];
    a.update(UiEvent::PointerMoved {
        x: p.content.x + 20.0,
        y: p.content.y + 20.0,
    });
    let fx = a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    assert_eq!(a.panel_worktree(), Some(wt(&a, "merry-stream")));
    assert_eq!(a.selected, Some(RowKey::Worktree(wt(&a, "merry-stream"))));
    assert!(nets(&fx).iter().any(|c| matches!(c, NetCmd::Subscribe(Topic::Panel { worktree, .. }) if worktree.ends_with("merry-stream"))));
    // A session in another worktree is a tab of that worktree: the panel moves
    // with it, and back when the first one is shown again.
    a.update(UiEvent::Action(UiAction::AttachSession("logs-55e0".into())));
    assert_eq!(a.panel_worktree(), Some(wt(&a, "quiet-river")));
    a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    assert_eq!(a.panel_worktree(), Some(wt(&a, "merry-stream")));
}

#[test]
fn git_refresh_is_debounced_after_output_and_no_deadline_exists_when_idle() {
    let mut a = app();
    assert_eq!(a.next_deadline(), None, "no timer at rest");
    let fx = a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    let NetCmd::Attach { term, .. } = nets(&fx)[0] else {
        panic!()
    };
    let term = term.clone();
    let t0 = Instant::now();
    a.update(UiEvent::PaneOutput { now: t0 });
    a.update(UiEvent::Deadline {
        now: t0 + Duration::from_secs(5),
    });
    let base = t0 + Duration::from_secs(10);
    // A burst of output keeps re-arming the deadline.
    for k in 0..5u64 {
        term.feed(b"x");
        term.mark_dirty();
        a.update(UiEvent::PaneOutput {
            now: base + Duration::from_millis(100 * k),
        });
    }
    let due = a.next_deadline().expect("pending after output");
    assert_eq!(due, base + Duration::from_millis(400) + GIT_QUIET);
    // Not yet due: nothing fires.
    let fx = a.update(UiEvent::Deadline {
        now: due - Duration::from_millis(1),
    });
    assert!(nets(&fx).is_empty());
    let fx = a.update(UiEvent::Deadline { now: due });
    assert!(
        matches!(nets(&fx).as_slice(), [NetCmd::Subscribe(Topic::Panel { worktree, .. })] if worktree.ends_with("merry-stream"))
    );
    assert_eq!(a.next_deadline(), None, "fired: no timer left");
    // More output within 2 s of that refresh is held back to the gap.
    term.mark_dirty();
    a.update(UiEvent::PaneOutput {
        now: due + Duration::from_millis(100),
    });
    let fx = a.update(UiEvent::Deadline {
        now: due + Duration::from_millis(500),
    });
    assert!(nets(&fx).is_empty());
    assert_eq!(a.next_deadline(), Some(due + GIT_MIN_GAP));
    let fx = a.update(UiEvent::Deadline {
        now: due + GIT_MIN_GAP,
    });
    assert_eq!(nets(&fx).len(), 1);
    assert_eq!(a.next_deadline(), None);
    // Output in a worktree the panel is not showing arms nothing.
    a.update(UiEvent::Action(UiAction::TogglePanel));
    term.mark_dirty();
    a.update(UiEvent::PaneOutput {
        now: due + Duration::from_secs(9),
    });
    assert_eq!(a.next_deadline(), None);
}

#[test]
fn daemon_view_stream_replaces_the_gui_git_poll_after_pane_output() {
    let mut a = app();
    a.update(UiEvent::Net(NetEvent::Features(
        crate::net::DaemonFeatures {
            views_v1: true,
            ..Default::default()
        },
    )));
    let fx = a.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    let NetCmd::Attach { term, .. } = nets(&fx)[0] else {
        panic!()
    };
    term.feed(b"git commit\n");
    term.mark_dirty();

    a.update(UiEvent::PaneOutput {
        now: Instant::now(),
    });

    assert!(
        a.git_due.is_empty(),
        "the daemon watcher pushes view updates"
    );
}

#[test]
fn wheel_scrolls_an_observer_pane_back_and_input_resets_it() {
    let mut a = app();
    let fx = a.update(UiEvent::Action(UiAction::AttachSession(
        "shell-0001".into(),
    )));
    let NetCmd::Attach { term, .. } = nets(&fx)[0] else {
        panic!()
    };
    for i in 0..200 {
        term.feed(format!("line {i}\r\n").as_bytes());
    }
    let p = a.layout().panes[0];
    a.update(UiEvent::PointerMoved {
        x: p.content.x + 30.0,
        y: p.content.y + 30.0,
    });
    a.take_damage();
    a.update(UiEvent::Wheel {
        dx: 0.0,
        dy: 2.0,
        pixels: false,
    });
    assert_eq!(a.panes[&p.id].scrolled, 6);
    let (d, _) = a.take_damage();
    assert!(d.panes.contains(&p.id) && d.chrome, "pane + header chip");
    // A touchpad: fractional deltas accumulate into whole lines.
    let cell_h = a.cell.1;
    a.update(UiEvent::Wheel {
        dx: 0.0,
        dy: cell_h * 0.6,
        pixels: true,
    });
    assert_eq!(a.panes[&p.id].scrolled, 6);
    a.update(UiEvent::Wheel {
        dx: 0.0,
        dy: cell_h * 0.6,
        pixels: true,
    });
    assert_eq!(a.panes[&p.id].scrolled, 7);
    // Make it interactive; typing returns to the live tail.
    a.update(UiEvent::Action(UiAction::ToggleInteractive));
    a.update(UiEvent::Net(NetEvent::PaneStatus {
        pane: p.id,
        status: PaneStatus::Attached { cols: 80, rows: 24 },
    }));
    a.update(key('x', Mods::NONE));
    assert_eq!(a.panes[&p.id].scrolled, 0);
}

#[test]
fn paste_reads_the_clipboard_and_brackets_when_asked() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    let id = a.tabs[0].focus;
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane: id,
        session: "s".into(),
    }));
    let fx = a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Char('V')),
        text: Some("V".into()),
        mods: cs(),
    }));
    assert!(
        matches!(fx.as_slice(), [Effect::ReadClipboard, ..]),
        "{fx:?}"
    );
    let fx = a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Insert),
        text: None,
        mods: Mods::SHIFT,
    }));
    assert!(fx.iter().any(|e| matches!(e, Effect::ReadClipboard)));
    let fx = a.update(UiEvent::Paste("ls -la".into()));
    assert!(matches!(nets(&fx).as_slice(), [NetCmd::Paste { text, .. }] if text == "ls -la"));
    a.panes[&id].term.feed(b"\x1b[?2004h");
    let fx = a.update(UiEvent::Paste("x".into()));
    assert!(matches!(nets(&fx).as_slice(), [NetCmd::Paste { text, .. }] if text == "x"));
    // The active tab retains its pane while a narrow chrome zone replaces it
    // visually. A late clipboard response must not type into that hidden pane.
    a.update(UiEvent::Resized {
        width: 400,
        height: 600,
    });
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    assert!(a.layout().panes.is_empty());
    let fx = a.update(UiEvent::Action(UiAction::Paste));
    assert!(
        fx.iter()
            .all(|effect| !matches!(effect, Effect::ReadClipboard))
    );
    let fx = a.update(UiEvent::Paste("hidden terminal".into()));
    assert!(nets(&fx).is_empty());
    a.update(UiEvent::Action(UiAction::FocusCenter));
    let fx = a.update(UiEvent::Action(UiAction::Paste));
    assert!(
        fx.iter()
            .any(|effect| matches!(effect, Effect::ReadClipboard))
    );
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    let fx = a.update(UiEvent::Paste("late clipboard response".into()));
    assert!(nets(&fx).is_empty());
    // Observers never receive a paste.
    a.update(UiEvent::Action(UiAction::FocusCenter));
    a.update(UiEvent::Action(UiAction::AttachSession("logs-55e0".into())));
    let fx = a.update(UiEvent::Paste("rm -rf".into()));
    assert!(nets(&fx).is_empty());
}

#[test]
fn the_touch_paste_key_reads_the_clipboard_and_releases_ctrl() {
    use crate::surfaces::{SurfaceHit, TouchKey};
    fn press(a: &mut App, key: TouchKey) -> Vec<Effect> {
        let mut fx = Vec::new();
        let hit = Hit::Surface(SurfaceHit::TouchKey(key));
        let taken = a.surface_press(hit, PointerButton::Left, &mut fx);
        assert!(taken, "the pane below never sees the press");
        fx
    }
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    // The row is not shown without a touch device: nothing is read.
    let fx = press(&mut a, TouchKey::Paste);
    assert!(fx.is_empty(), "{fx:?}");

    a.update(UiEvent::TouchDevice(true));
    assert!(a.touch_accessory_visible());
    press(&mut a, TouchKey::Control);
    assert!(a.touch_control);
    let fx = press(&mut a, TouchKey::Paste);
    assert!(
        fx.iter().any(|e| matches!(e, Effect::ReadClipboard)),
        "{fx:?}"
    );
    assert!(!a.touch_control, "Ctrl does not stay latched after a paste");
}

#[test]
fn zoom_changes_the_font_and_resizes_each_interactive_pane_once() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    a.update(UiEvent::Action(UiAction::SplitRight));
    // An observer in the same worktree: a second tab, then back to the first.
    a.update(UiEvent::Action(UiAction::AttachSession("top-a1b2".into())));
    a.update(UiEvent::Action(UiAction::SwitchTab(0)));
    for (i, id) in a.tabs[0].tree.pane_ids().into_iter().enumerate() {
        a.update(UiEvent::Net(NetEvent::PaneSession {
            pane: id,
            session: format!("z{i}"),
        }));
    }
    let fx = a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Char('+')),
        text: Some("+".into()),
        mods: cs(),
    }));
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::SetFontPx(px) if *px == MONO_PX_DEFAULT + 1.0))
    );
    // The shell answers with the bigger cell.
    let fx = a.update(UiEvent::CellSize { w: 11.0, h: 22.0 });
    let resizes: Vec<_> = nets(&fx)
        .into_iter()
        .filter(|c| matches!(c, NetCmd::Resize { .. }))
        .collect();
    assert_eq!(
        resizes.len(),
        2,
        "one per interactive pane in view; the observer is never resized"
    );
    let fx = a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Char('0')),
        text: Some("0".into()),
        mods: cs(),
    }));
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::SetFontPx(px) if *px == MONO_PX_DEFAULT))
    );
}

#[test]
fn switch_font_opens_a_picker_and_selection_changes_the_local_font() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    let pane = a.tabs[0].focus;
    a.update(UiEvent::Action(UiAction::SplitRight));
    let observer = a.tabs[0].focus;
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane,
        session: "font-session".into(),
    }));
    a.update(UiEvent::Net(NetEvent::PaneSession {
        pane: observer,
        session: "font-observer".into(),
    }));
    a.update(UiEvent::Action(UiAction::ToggleInteractive));
    a.update(UiEvent::Action(UiAction::FocusPane(Move::Left)));
    assert_eq!(a.focused().map(|p| p.id), Some(pane));
    assert!(!a.panes[&observer].interactive);
    let observer_size = a.panes[&observer].term.size();

    let cols = usize::from(a.panes[&pane].term.size().1);
    let oldest_marker = "oldest-retained-font-reflow-marker";
    let wrapped_row_len = cols + 1;
    assert!(oldest_marker.len() < wrapped_row_len);
    let output = (0..2500)
        .map(|row| {
            let prefix = if row == 0 {
                oldest_marker.to_owned()
            } else {
                format!("wrapped-row-{row:04}")
            };
            format!(
                "{}{}\r\n",
                prefix,
                "x".repeat(wrapped_row_len - prefix.len())
            )
        })
        .collect::<String>();
    a.panes[&pane].term.feed(output.as_bytes());
    a.panes[&pane].term.publish();
    // The visible screen holds the newest rows, so the wrapped rows alone leave
    // the history a screenful short of its budget. Pad with one-row lines
    // (after the oldest marker, so it stays the oldest) until it is full.
    while a.panes[&pane].term.meta().history_len < 5000 {
        a.panes[&pane].term.feed(b"pad\r\n");
        a.panes[&pane].term.publish();
    }
    let history = a.panes[&pane].term.meta().history_len;
    assert_eq!(history, 5000, "fixture fills the retained history budget");
    let bounded_history = i32::try_from(history).expect("fixture history fits in i32");
    assert_eq!(a.panes[&pane].term.scroll_by(bounded_history), history);
    let mut snapshot = thegn_term::rich::RichSnapshot::default();
    a.panes[&pane].term.snapshot_full(&mut snapshot);
    let text = snapshot
        .cells
        .iter()
        .map(|cell| cell.ch)
        .collect::<String>();
    assert!(
        text.contains(oldest_marker),
        "oldest marker is visible before resize"
    );
    a.update(UiEvent::FontFamilies {
        families: vec!["DejaVu Sans Mono".into(), "Test Wide Mono".into()],
        selected: "DejaVu Sans Mono".into(),
    });
    // Ctrl+Shift+P is reserved for the palette while the interactive pane is
    // focused; Ctrl+K belongs to the running terminal program in this context.
    a.update(key('p', cs()));
    for ch in "Switch font".chars() {
        a.update(key(ch, Mods::NONE));
    }
    let fx = a.update(named(Key::Enter));
    assert!(a.palette.is_some());
    assert!(nets(&fx).is_empty());
    assert!(a.palette.as_ref().is_some_and(|p| {
        p.items
            .iter()
            .any(|item| item.action == UiAction::SelectFont("Test Wide Mono".into()))
    }));
    for ch in "Test Wide Mono".chars() {
        a.update(key(ch, Mods::NONE));
    }
    let fx = a.update(named(Key::Enter));
    assert_eq!(a.mono_family, "Test Wide Mono");
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::SetFontFamily(name) if name == "Test Wide Mono"))
    );
    assert!(fx.iter().any(|e| matches!(e, Effect::PersistConfig { cfg, .. } if cfg.font_family.as_deref() == Some("Test Wide Mono"))));
    assert!(
        nets(&fx).is_empty(),
        "font changes do not replace or detach terminal sessions"
    );
    // A wider face leaves fewer columns, so existing wrapped content must
    // reflow without evicting the oldest row that was already retained.
    let fx = a.update(UiEvent::CellSize { w: 18.0, h: 20.0 });
    let content = a
        .layout()
        .panes
        .iter()
        .find(|g| g.id == pane)
        .unwrap()
        .content;
    let expected = a.fit(content);
    let resizes: Vec<_> = nets(&fx)
        .into_iter()
        .filter_map(|cmd| match cmd {
            NetCmd::Resize { pane, rows, cols } => Some((*pane, *rows, *cols)),
            _ => None,
        })
        .collect();
    assert_eq!(resizes, [(pane, expected.0, expected.1)]);
    assert_eq!(a.panes[&pane].term.size(), expected);
    assert_eq!(a.panes[&observer].term.size(), observer_size);
    assert_eq!(
        a.panes[&observer].sent, None,
        "observer PTY size is untouched"
    );
    let history_after_reflow = a.panes[&pane].term.meta().history_len;
    assert!(history_after_reflow >= history);
    let history_after_reflow =
        i32::try_from(history_after_reflow).expect("fixture history fits in i32");
    assert_eq!(
        a.panes[&pane].term.scroll_by(history_after_reflow),
        history_after_reflow as usize
    );
    assert!(a.panes[&pane].term.display_offset() > 0);
    snapshot = thegn_term::rich::RichSnapshot::default();
    a.panes[&pane].term.snapshot_full(&mut snapshot);
    let text = snapshot
        .cells
        .iter()
        .map(|cell| cell.ch)
        .collect::<String>();
    assert!(
        text.contains(oldest_marker),
        "oldest retained marker survives reflow"
    );
}

#[test]
fn singleton_font_picker_can_replace_an_unavailable_saved_family() {
    let mut a = app();
    a.surfaces.prefs.font_family = Some("Unavailable Mono".into());
    a.update(UiEvent::SystemFontsLoading);
    a.update(UiEvent::FontFamilies {
        families: vec!["DejaVu Sans Mono".into()],
        selected: "DejaVu Sans Mono".into(),
    });
    assert!(
        a.notice.is_none(),
        "the fallback loads before discovery finishes"
    );
    a.update(UiEvent::SystemFontsReady {
        families: vec!["DejaVu Sans Mono".into()],
        selected: "DejaVu Sans Mono".into(),
    });
    assert!(
        a.notice
            .as_deref()
            .is_some_and(|notice| notice.contains("Unavailable Mono"))
    );
    a.update(key('p', cs()));
    for ch in "Switch font".chars() {
        a.update(key(ch, Mods::NONE));
    }
    a.update(named(Key::Enter));
    assert!(a.palette.as_ref().is_some_and(|palette| {
        palette.items.iter().any(|item| {
            item.action == UiAction::SelectFont("DejaVu Sans Mono".into())
                && item.label == "Bundled font: DejaVu Sans Mono (current)"
        })
    }));
    for ch in "DejaVu Sans Mono".chars() {
        a.update(key(ch, Mods::NONE));
    }
    let fx = a.update(named(Key::Enter));
    assert!(fx.iter().any(|effect| matches!(
        effect,
        Effect::PersistConfig { cfg: config, .. }
            if config.font_family.as_deref() == Some("DejaVu Sans Mono")
    )));
}

#[test]
fn bundled_font_can_be_selected_from_the_normal_palette_before_discovery_finishes() {
    let mut a = app();
    a.surfaces.prefs.font_family = Some("Unavailable Mono".into());
    a.update(UiEvent::SystemFontsLoading);
    a.update(UiEvent::FontFamilies {
        families: vec!["DejaVu Sans Mono".into()],
        selected: "DejaVu Sans Mono".into(),
    });
    assert!(
        a.notice.is_none(),
        "unavailable saved-font notice is deferred"
    );

    a.update(key('p', cs()));
    for ch in "Switch font".chars() {
        a.update(key(ch, Mods::NONE));
    }
    a.update(named(Key::Enter));
    assert!(a.palette.as_ref().is_some_and(|palette| {
        palette.items.iter().any(|item| {
            item.action == UiAction::SelectFont("DejaVu Sans Mono".into())
                && item.label == "Bundled font: DejaVu Sans Mono (current)"
        })
    }));

    for ch in "DejaVu Sans Mono".chars() {
        a.update(key(ch, Mods::NONE));
    }
    let fx = a.update(named(Key::Enter));
    assert!(fx.iter().any(|effect| matches!(
        effect,
        Effect::PersistConfig { cfg, .. }
            if cfg.font_family.as_deref() == Some("DejaVu Sans Mono")
    )));
    assert_eq!(
        a.surfaces.prefs.font_family.as_deref(),
        Some("DejaVu Sans Mono")
    );

    a.update(UiEvent::SystemFontsReady {
        families: vec!["DejaVu Sans Mono".into(), "Installed Mono".into()],
        selected: "DejaVu Sans Mono".into(),
    });
    assert!(
        a.notice
            .as_deref()
            .is_none_or(|notice| !notice.contains("Unavailable Mono")),
        "choosing the fallback replaces the unavailable saved choice"
    );
}

#[test]
fn font_picker_discovery_keeps_the_unavailable_saved_family_notice_visible() {
    let mut a = app();
    a.surfaces.prefs.font_family = Some("Unavailable Mono".into());
    a.update(UiEvent::SystemFontsLoading);
    a.update(UiEvent::FontFamilies {
        families: vec!["DejaVu Sans Mono".into()],
        selected: "DejaVu Sans Mono".into(),
    });
    a.update(UiEvent::Action(UiAction::SwitchFont));
    assert!(
        a.notice
            .as_deref()
            .is_some_and(|notice| notice.contains("loading"))
    );

    a.update(UiEvent::SystemFontsReady {
        families: vec!["DejaVu Sans Mono".into()],
        selected: "DejaVu Sans Mono".into(),
    });
    assert!(
        a.notice
            .as_deref()
            .is_some_and(|notice| notice.contains("Unavailable Mono"))
    );
    assert!(
        a.palette.is_some(),
        "the picker remains open after discovery"
    );
}

#[test]
fn font_picker_opens_on_the_bundled_list_and_refreshes_when_installed_fonts_arrive() {
    let mut a = app();
    a.update(UiEvent::FontFamilies {
        families: vec!["DejaVu Sans Mono".into()],
        selected: "DejaVu Sans Mono".into(),
    });
    let loads = |fx: &[Effect]| {
        fx.iter()
            .filter(|e| matches!(e, Effect::LoadSystemFonts))
            .count()
    };
    let fx = a.update(UiEvent::Action(UiAction::SwitchFont));
    assert_eq!(loads(&fx), 1, "the first use asks for the installed fonts");
    assert!(
        a.palette.is_some(),
        "the picker opens at once on the bundled list"
    );
    let fx = a.update(UiEvent::Action(UiAction::SwitchFont));
    assert_eq!(loads(&fx), 0, "the scan is asked for once");
    a.update(UiEvent::SystemFontsReady {
        families: vec!["DejaVu Sans Mono".into(), "Installed Mono".into()],
        selected: "DejaVu Sans Mono".into(),
    });
    assert!(a.palette.as_ref().is_some_and(|palette| {
        palette
            .items
            .iter()
            .any(|item| item.action == UiAction::SelectFont("Installed Mono".into()))
    }));
    let fx = a.update(UiEvent::Action(UiAction::SwitchFont));
    assert_eq!(loads(&fx), 0, "a finished scan is never repeated");
}

// ---- browser round: input-path regressions ------------------------------------

fn ctrl(c: char) -> UiEvent {
    UiEvent::Key(KeyInput {
        key: Some(Key::Char(c)),
        text: None,
        mods: Mods::CTRL,
    })
}

/// F1 opens help outside a typing pane; Ctrl+Space opens the palette.
#[test]
fn f1_is_help_and_ctrl_space_opens_the_palette() {
    let mut a = app();
    let f1 = || {
        UiEvent::Key(KeyInput {
            key: Some(Key::F(1)),
            text: None,
            mods: Mods::NONE,
        })
    };
    a.update(ctrl(' '));
    assert!(
        a.palette.is_some(),
        "no program is typing: Ctrl+Space opens the palette"
    );
    a.update(UiEvent::Action(UiAction::ClosePalette));
    a.update(UiEvent::Key(KeyInput {
        key: Some(Key::F(1)),
        text: None,
        mods: Mods::NONE,
    }));
    assert!(matches!(
        a.overlay(),
        Some(crate::surfaces::Overlay::Help(_))
    ));
    a.update(named(Key::Escape));
    a.update(UiEvent::Action(UiAction::NewSession));
    assert!(a.typing());
    let fx = a.update(f1());
    assert!(a.palette.is_none());
    assert!(
        matches!(nets(&fx).as_slice(), [NetCmd::Input { bytes, .. }] if bytes == b"\x1bOP"),
        "{:?}",
        nets(&fx)
    );
    let chip = crate::view::masthead::palette_hint(&a);
    assert!(
        chip != "Ctrl+Space" && !chip.is_empty(),
        "the chip names a chord that works here, not {chip:?}"
    );
}

/// The chip names a chord that depends on who owns the keys: whenever that
/// changes the masthead is repainted.
#[test]
fn the_command_chip_is_repainted_when_keys_start_going_to_a_program() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    a.update(UiEvent::Action(UiAction::FocusSidebar));
    a.take_damage();
    a.update(UiEvent::Action(UiAction::FocusCenter));
    assert!(a.typing());
    let (d, _) = a.take_damage();
    assert!(
        d.bars || d.chrome || d.full,
        "the masthead is redrawn: {d:?}"
    );
    assert!(
        d.bars,
        "and it is its own damage channel, so a partial frame still carries it"
    );
}

/// Every action with a label is in the palette, except the ones that only mean
/// something inside another surface (a pending key sequence, the palette's own
/// navigation, the sidebar's keys, the search overlay's, a dynamic payload).
#[test]
fn every_labelled_action_is_in_the_palette_or_deliberately_excluded() {
    fn excluded(a: &UiAction) -> bool {
        matches!(
            a,
            UiAction::ClosePalette
                | UiAction::PaletteNav(_)
                | UiAction::Sidebar(_)
                | UiAction::Panel(_)
                | UiAction::BackToSidebar
                | UiAction::CloseSearch
                | UiAction::SearchNext
                | UiAction::SearchPrev
                | UiAction::LeaveTuiMode
                | UiAction::NavPane(_)
                | UiAction::KillSession
                | UiAction::SwitchTab(_)
                | UiAction::AttachSession(_)
                | UiAction::NewSessionIn(_)
                | UiAction::CloseTab(_)
                | UiAction::SetTheme(_)
                | UiAction::EnterTuiModeSession(_)
                | UiAction::GoProject(_)
                | UiAction::LayoutPreset(_)
                | UiAction::OpenPalette
        )
    }
    let mut a = app();
    a.update(UiEvent::Action(UiAction::OpenPalette));
    let listed: Vec<UiAction> = a
        .palette
        .as_ref()
        .expect("open")
        .items
        .iter()
        .map(|i| i.action.clone())
        .collect();
    let missing: Vec<String> = crate::actions::id_table()
        .into_iter()
        .map(|(_, act)| act)
        .filter(|act| !excluded(act) && !listed.contains(act))
        .map(|act| act.label())
        .collect();
    assert!(
        missing.is_empty(),
        "not in the palette (list a deliberate exclusion above): {missing:?}"
    );
    // The browser round's complaint, by name.
    for word in ["search", "searc", "copy", "scroll"] {
        a.update(UiEvent::Action(UiAction::ClosePalette));
        a.update(UiEvent::Action(UiAction::OpenPalette));
        for c in word.chars() {
            a.update(key(c, Mods::NONE));
        }
        assert!(
            !a.palette.as_ref().unwrap().items.is_empty(),
            "{word:?} matches something"
        );
    }
}

/// A key as a browser delivers it: a shifted letter arrives uppercase with
/// Shift held. Every default chord must resolve to its action that way, in every
/// context it is bound for (and, for a chord a program may own, in the contexts
/// where it does not yield).
#[test]
fn every_default_chord_resolves_with_the_key_shapes_a_browser_sends() {
    use crate::actions::{ChordKey, Ctx, Feed, Keymap, Query, SeqState, Step};
    let km = Keymap::new();
    let now = Instant::now();
    let mut checked = 0;
    // `feed` resolves in the ordinary mode: the Vim and Emacs defaults resolve
    // only in their own mode, so they are not part of this walk.
    for b in km.bindings().iter().filter(|b| b.mode.is_none()) {
        let [Step::Chord(c)] = b.seq.as_slice() else {
            continue;
        };
        let key = match c.key {
            ChordKey::Char(ch) if c.mods.contains(Mods::SHIFT) && ch.is_alphabetic() => {
                Key::Char(ch.to_ascii_uppercase())
            }
            ChordKey::Char(ch) => Key::Char(ch),
            ChordKey::Key(k) => k,
        };
        for ctx in b.when.list() {
            if ctx == Ctx::PaneInteractive && b.yields {
                continue;
            }
            let mut st = SeqState::default();
            let got = km.feed(&mut st, key, c.mods, Query { ctx, locked: false }, now);
            assert_eq!(
                got,
                Feed::Action(b.action.clone()),
                "{} in {ctx:?} (as {key:?})",
                b.label(&km.leader)
            );
            checked += 1;
        }
    }
    assert!(checked > 60, "the table was walked ({checked} chords)");
    // Ctrl+Shift+S, by name: search, from an interactive pane.
    let mut st = SeqState::default();
    let got = km.feed(
        &mut st,
        Key::Char('S'),
        Mods::CTRL | Mods::SHIFT,
        Query {
            ctx: Ctx::PaneInteractive,
            locked: false,
        },
        now,
    );
    assert_eq!(got, Feed::Action(UiAction::SearchPane));
}

#[test]
fn ctrl_shift_s_opens_the_search_from_an_interactive_pane_and_the_next_keys_are_its_text() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::NewSession));
    let fx = a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Char('S')),
        text: Some("S".into()),
        mods: cs(),
    }));
    assert!(a.search().is_some(), "the overlay is open");
    assert!(
        nets(&fx).is_empty(),
        "the chord is never typed into the shell"
    );
    let fx = a.update(key('x', Mods::NONE));
    assert!(nets(&fx).is_empty(), "what follows goes to the search line");
    assert_eq!(
        a.search().map(|s| s.input.text().to_string()).as_deref(),
        Some("x")
    );
}

#[test]
fn the_palette_query_edits_like_every_text_input() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::OpenPalette));
    for c in "split right".chars() {
        a.update(key(c, Mods::NONE));
    }
    let q = |a: &App| a.palette.as_ref().unwrap().query.clone();
    assert_eq!(q(&a), "split right");
    // Ctrl+A selects everything; typing replaces it, Backspace clears it.
    a.update(ctrl('a'));
    assert_eq!(
        a.palette.as_ref().unwrap().input.selection(),
        0.."split right".len()
    );
    a.update(named(Key::Backspace));
    assert_eq!(
        q(&a),
        "",
        "Backspace after select-all removes the lot, not one character"
    );
    assert!(
        !a.palette.as_ref().unwrap().items.is_empty(),
        "the list is the full one again"
    );
    for c in "new tab".chars() {
        a.update(key(c, Mods::NONE));
    }
    // Ctrl+Backspace deletes a word.
    a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Backspace),
        text: None,
        mods: Mods::CTRL,
    }));
    assert_eq!(q(&a), "new ");
    // Home and End move the caret; typing lands there.
    a.update(named(Key::Home));
    a.update(key('x', Mods::NONE));
    assert_eq!(q(&a), "xnew ");
    a.update(named(Key::End));
    a.update(key('y', Mods::NONE));
    assert_eq!(q(&a), "xnew y");
    a.update(named(Key::Left));
    a.update(named(Key::Delete));
    assert_eq!(q(&a), "xnew ");
    // Ctrl+Shift+A style chords are not text; Ctrl+A does not type an `a`.
    a.update(ctrl('a'));
    assert_eq!(q(&a), "xnew ");
}

#[test]
fn pasting_into_the_palette_lands_in_its_query_line() {
    let mut a = app();
    a.update(UiEvent::Action(UiAction::OpenPalette));
    let fx = a.update(UiEvent::Key(KeyInput {
        key: Some(Key::Char('v')),
        text: None,
        mods: Mods::CTRL,
    }));
    assert!(fx.iter().any(|e| matches!(e, Effect::ReadClipboard)));
    a.update(UiEvent::Paste("layout\n".into()));
    assert_eq!(a.palette.as_ref().unwrap().query, "layout ");
}

/// Browser round at 955 px: the window is wide enough for every masthead
/// control, with the demo banner on, and the banner gives way to them.
#[test]
fn the_masthead_keeps_its_controls_at_955_wide_with_a_banner() {
    let mut a = app();
    a.banner = Some("Demo mode: fake data, no daemon.".into());
    a.update(UiEvent::Resized {
        width: 955,
        height: 654,
    });
    let l = a.layout();
    assert!(l.mast_tui.w > 0.0, "the TUI button is shown at 955");
    for r in [l.mast_palette, l.mast_tui, l.mast_sidebar, l.mast_panel] {
        assert!(r.w > 0.0 && r.x >= 0.0 && r.x + r.w <= 955.0, "{r:?}");
    }
    assert!(
        l.mast_tui.x + l.mast_tui.w <= l.mast_sidebar.x,
        "the controls do not overlap"
    );
}

/// A phone-sized touch window with one interactive pane and the side zones
/// closed, 17 px terminal rows.
fn phone(width: u32, height: u32) -> App {
    let mut a = app();
    a.update(UiEvent::CellSize { w: 8.0, h: 17.0 });
    a.sidebar_visible = false;
    a.panel_visible = false;
    a.update(UiEvent::TouchDevice(true));
    a.update(UiEvent::Action(UiAction::NewSession));
    a.update(UiEvent::Resized { width, height });
    assert!(a.touch_accessory_visible());
    a
}

fn pane_rows(a: &App) -> u16 {
    a.fit(a.layout().panes[0].content).0
}

#[test]
fn a_short_touch_window_hides_chrome_and_more_opens_the_palette() {
    use crate::surfaces::{SurfaceHit, TouchKey};
    let mut a = phone(800, 160);
    let l = a.layout();
    assert_eq!((l.masthead.h, l.tabbar.h, l.status.h), (0.0, 0.0, 0.0));
    assert!(pane_rows(&a) >= 4, "{} rows", pane_rows(&a));

    // The More key is on screen, and a tap on it opens the palette.
    let more = Hit::Surface(SurfaceHit::TouchKey(TouchKey::More));
    let map = crate::view::View::dry_hit_map(&a);
    let rect = map
        .iter()
        .find(|(_, region, _)| region.hit == more)
        .map(|(_, _, rect)| rect)
        .expect("a More key");
    a.update(UiEvent::PointerMoved {
        x: rect.x + rect.w / 2.0,
        y: rect.y + rect.h / 2.0,
    });
    a.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    assert!(a.palette.is_some());
    assert_eq!(a.layout().masthead.h, 0.0, "the palette moves no chrome");
    assert!(!a.palette_geom().expect("a palette").items.is_empty());
    a.update(named(Key::Escape));

    // Space brings the chrome back, and the masthead's own button with it.
    a.update(UiEvent::Resized {
        width: 800,
        height: 800,
    });
    let l = a.layout();
    assert!(l.masthead.h > 0.0 && l.tabbar.h > 0.0 && l.status.h > 0.0);
    assert!(l.panes[0].header.h > 0.0);
    let map = crate::view::View::dry_hit_map(&a);
    assert!(!map.iter().any(|(_, region, _)| region.hit == more));
}

#[test]
fn the_hidden_chrome_remembers_which_side_of_the_gap_it_came_from() {
    let at = |a: &mut App, height| {
        a.update(UiEvent::Resized { width: 800, height });
        a.layout().status.h > 0.0
    };
    let mut a = phone(800, 800);
    assert!(at(&mut a, 395), "shrinking: twelve rows still fit");
    assert!(!at(&mut a, 380));
    assert!(!at(&mut a, 395), "growing: thirteen rows do not");
    assert!(at(&mut a, 410));
}

#[test]
fn only_a_touch_window_showing_one_zone_hides_chrome() {
    let whole = |a: &App| {
        let l = a.layout();
        l.masthead.h > 0.0 && l.tabbar.h > 0.0 && l.status.h > 0.0 && l.panes[0].header.h > 0.0
    };
    let mut a = phone(800, 240);
    assert!(!whole(&a));
    a.update(UiEvent::TouchDevice(false));
    assert!(whole(&a), "not a touch device");

    let mut a = phone(800, 240);
    a.sidebar_visible = true;
    a.update(UiEvent::Notice("n".into()));
    assert!(a.layout().sidebar.is_some());
    assert!(whole(&a), "the sidebar is beside the panes");
}

#[test]
fn a_short_window_keeps_the_header_of_split_panes_and_the_controls_of_an_observer() {
    let mut a = phone(800, 160);
    a.update(UiEvent::Action(UiAction::SplitRight));
    let l = a.layout();
    assert_eq!(l.panes.len(), 2);
    assert!(l.panes.iter().all(|p| p.header.h > 0.0));
    assert_eq!(l.masthead.h, 0.0);

    // No key row for an observer: the masthead still opens the palette.
    let mut a = phone(800, 160);
    let id = a.input_target_id().expect("a focused pane");
    a.panes.get_mut(&id).expect("the pane").interactive = false;
    a.update(UiEvent::Notice("n".into()));
    assert!(!a.touch_accessory_visible());
    let l = a.layout();
    assert!(l.masthead.h > 0.0 && l.panes[0].header.h > 0.0);
    assert_eq!((l.tabbar.h, l.status.h), (0.0, 0.0));
}
