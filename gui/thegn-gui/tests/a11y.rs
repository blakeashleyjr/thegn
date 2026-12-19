//! Accessibility tree snapshots use the real app and view hit map.

mod common;

use std::path::PathBuf;

use common::{Rig, scenes, surface_scenes};
use thegn_gui::a11y::{NodeId, Tree, is_backdrop};
use thegn_gui::actions::{InputMode, UiAction};
use thegn_gui::app::{KeyInput, PointerButton, UiEvent};
use thegn_gui::hit::Hit;
use thegn_gui::net::NetCmd;
use thegn_term::input::{Key, Mods};

/// The scene's tree, after the checks every scene must pass: every painted
/// control has a node with a name (unless a modal layer hides it), nothing is
/// unreachable, ids are unique, and building twice changes nothing.
fn tree_of(name: &str, build: fn(&mut Rig)) -> (Rig, Tree) {
    let mut rig = Rig::new(1280, 800, 1.0);
    rig.view.set_a11y_names(true);
    build(&mut rig);
    rig.settle(80);
    rig.frame();
    let map = rig.view.hit_map().lock().clone();
    let tree = Tree::from_app(&rig.app, &map);
    let mut seen = std::collections::BTreeSet::new();
    for (zone, region, _) in map.iter() {
        assert!(
            seen.insert(region.id),
            "{name}: two regions share the id {:?}",
            region.hit
        );
        let named = map
            .spoken(zone, region.id)
            .is_some_and(|spoken| !spoken.name.is_empty());
        if is_backdrop(region.hit) && !named {
            continue;
        }
        let Some(node) = tree.get(NodeId::from_element(region.id)) else {
            assert!(
                tree.has_modal(),
                "{name}: hit {:?} has no accessibility node and nothing modal hides it",
                region.hit
            );
            continue;
        };
        assert!(
            !node.name.trim().is_empty(),
            "{name}: unnamed hit {:?}",
            region.hit
        );
        if region.enabled && !is_backdrop(region.hit) {
            assert!(
                node.action.is_some(),
                "{name}: hit {:?} has no action",
                region.hit
            );
        }
    }
    assert!(tree.orphans().is_empty(), "{name}: unreachable nodes");
    let again = Tree::from_app(&rig.app, &map);
    assert!(
        again.diff(&tree).is_empty,
        "{name}: an unchanged app must produce an unchanged tree"
    );
    (rig, tree)
}

fn snapshot(name: &str, build: fn(&mut Rig)) -> String {
    tree_of(name, build).1.dump()
}

#[test]
fn keyboard_mode_is_exposed_as_a_live_status() {
    let mut rig = Rig::new(1280, 800, 1.0);
    rig.view.set_a11y_names(true);
    rig.app
        .update(UiEvent::Action(UiAction::from_id("mode-emacs").unwrap()));
    let map = rig.view.hit_map().lock().clone();
    let tree = Tree::from_app(&rig.app, &map);
    let mode = tree
        .nodes()
        .find(|node| node.name == "Keyboard mode")
        .expect("keyboard mode status");
    assert_eq!(mode.value.as_deref(), Some("Emacs"));
    assert_eq!(mode.role, thegn_gui::a11y::Role::Status);
    assert!(mode.states.live);
}

#[test]
fn desktop_mode_transitions_update_live_status_and_keep_keys_out_of_the_pty() {
    let mut rig = Rig::new(1280, 800, 1.0);
    rig.open_demo_shell(UiAction::NewSession);
    rig.settle(80);
    assert!(
        rig.app.focused().is_some_and(|pane| pane.interactive),
        "the desktop keyboard test needs a focused interactive pane"
    );

    let key = |key, mods| {
        UiEvent::Key(KeyInput {
            key: Some(key),
            text: None,
            mods,
        })
    };
    let mut transition = |event, expected, label| {
        let effects = rig.update(event);
        assert!(
            effects.iter().all(|effect| !matches!(
                effect,
                thegn_gui::app::Effect::Net(NetCmd::Input { bytes, .. }) if !bytes.is_empty()
            )),
            "mode action must not forward its key to a PTY"
        );
        assert_eq!(rig.app.input_mode(), expected);
        rig.frame();
        let map = rig.view.hit_map().lock().clone();
        let tree = Tree::from_app(&rig.app, &map);
        let status = tree
            .nodes()
            .find(|node| node.name == "Keyboard mode")
            .expect("keyboard mode status remains visible");
        assert_eq!(status.role, thegn_gui::a11y::Role::Status);
        assert!(status.states.live);
        assert_eq!(status.value.as_deref(), Some(label));
    };

    transition(
        key(Key::Char('v'), Mods::CTRL | Mods::ALT),
        InputMode::VimNormal,
        "Vim normal",
    );
    transition(
        key(Key::Char('i'), Mods::NONE),
        InputMode::VimInsert,
        "Vim insert",
    );
    transition(
        key(Key::Escape, Mods::NONE),
        InputMode::VimNormal,
        "Vim normal",
    );
    transition(
        key(Key::Escape, Mods::NONE),
        InputMode::Normal,
        "Normal",
    );
    transition(
        key(Key::Char('e'), Mods::CTRL | Mods::ALT),
        InputMode::Emacs,
        "Emacs",
    );
}

fn record_or_compare(name: &str, actual: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("tests/golden/a11y_scene/{name}.txt"));
    if std::env::var_os("THEGN_GUI_UPDATE_GOLDEN").is_some_and(|value| value == "1") {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
    } else {
        let expected = std::fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!(
                "{}: {error}; record with THEGN_GUI_UPDATE_GOLDEN=1",
                path.display()
            )
        });
        assert_eq!(actual, expected, "accessibility scene {name}");
    }
}

fn dialog(rig: &mut Rig) {
    rig.attach_demo("build-7f3a", 14);
    rig.act(UiAction::NewWorktree);
    assert!(
        rig.app.dialog.is_some(),
        "new-worktree scene did not open a dialog"
    );
}

fn context_menu(rig: &mut Rig) {
    rig.attach_demo("build-7f3a", 14);
    rig.frame();
    let map = rig.view.hit_map();
    let rect = map
        .lock()
        .iter()
        .find(|(_, region, _)| region.hit == Hit::SidebarRow(0))
        .map(|(_, _, rect)| rect)
        .unwrap();
    rig.update(UiEvent::PointerMoved {
        x: rect.x + rect.w / 2.0,
        y: rect.y + rect.h / 2.0,
    });
    rig.update(UiEvent::Button {
        button: PointerButton::Right,
        pressed: true,
    });
    rig.update(UiEvent::Button {
        button: PointerButton::Right,
        pressed: false,
    });
    assert!(
        rig.app.menu.is_some(),
        "sidebar scene did not open its context menu"
    );
}

fn tui_banner(rig: &mut Rig) {
    rig.act(UiAction::EnterTuiMode);
    assert!(
        rig.app.tui_banner().is_some(),
        "starting TUI should expose its status banner"
    );
}

#[test]
fn demo_and_each_current_overlay_match_accessibility_text_goldens() {
    type Scene = fn(&mut Rig);
    let cases: &[(&str, Scene)] = &[
        ("demo", scenes::one_pane),
        ("two_panes", scenes::two_panes_accessibility),
        ("palette", scenes::palette),
        ("palette_detach", scenes::palette_detach),
        ("dialog", dialog),
        ("context_menu", context_menu),
        ("pair_confirmation", scenes::pair_confirm),
        ("settings", surface_scenes::settings_themes),
        ("settings_display", surface_scenes::settings_display),
        ("help", surface_scenes::help_open),
        ("keymap", surface_scenes::keymap_open),
        ("inbox_toasts", surface_scenes::inbox_open),
        ("inbox_daemon", surface_scenes::inbox_daemon),
        (
            "inbox_notifications_refused",
            surface_scenes::inbox_notifications_refused,
        ),
        ("search", scenes::search_open),
        ("global_search", surface_scenes::global_search),
        (
            "search_replace_confirm",
            surface_scenes::search_replace_confirm,
        ),
        (
            "search_replace_applied",
            surface_scenes::search_replace_applied,
        ),
        ("search_replace_stale", surface_scenes::search_replace_stale),
        ("search_invalid_glob", surface_scenes::search_invalid_glob),
        ("diff", surface_scenes::diff_open),
        ("diff_git_index", surface_scenes::diff_git_index),
        ("diff_staged_view", surface_scenes::diff_staged_view),
        ("diff_discard_confirm", surface_scenes::diff_discard_confirm),
        ("diff_discard_report", surface_scenes::diff_discard_report),
        ("diff_stage_in_flight", surface_scenes::diff_stage_in_flight),
        ("checks_ci_controls", surface_scenes::checks_ci_controls),
        (
            "checks_ci_unavailable",
            surface_scenes::checks_ci_unavailable,
        ),
        ("ci_cancel_confirm", surface_scenes::ci_cancel_confirm),
        ("pr_conversation", surface_scenes::pr_conversation),
        (
            "pr_conversation_stale",
            surface_scenes::pr_conversation_stale,
        ),
        ("panel_file_menu", surface_scenes::panel_file_menu),
        (
            "panel_discard_confirm",
            surface_scenes::panel_discard_confirm,
        ),
        ("diff_list_focused", surface_scenes::diff_list_focused),
        (
            "git_sync_confirmation",
            surface_scenes::git_sync_confirmation,
        ),
        ("stale_panel", surface_scenes::stale_panel),
        ("git_outcome_unknown", surface_scenes::git_outcome_unknown),
        ("panel_unreadable", surface_scenes::panel_unreadable),
        ("pipeline_unreadable", surface_scenes::pipeline_unreadable),
        ("pull_request", surface_scenes::pr_open),
        ("checks", surface_scenes::checks_open),
        ("queues", surface_scenes::queues_open),
        ("bindings_picker", surface_scenes::bindings_picker),
        ("launch_picker", surface_scenes::launch_picker),
        ("launch_exec_refused", surface_scenes::launch_exec_refused),
        ("usage", surface_scenes::usage_open),
        ("calendar", surface_scenes::calendar_open),
        ("calendar_stale", surface_scenes::calendar_stale),
        ("calendar_refused", surface_scenes::calendar_refused),
        ("theme_builder", surface_scenes::theme_builder),
        (
            "theme_builder_invalid",
            surface_scenes::theme_builder_invalid,
        ),
        ("monitor", surface_scenes::monitor_open),
        ("pipeline", surface_scenes::pipeline_open),
        ("pipeline_stale", surface_scenes::pipeline_stale),
        ("pipeline_refused", surface_scenes::pipeline_refused),
        ("pipeline_empty", surface_scenes::pipeline_empty),
        ("shares", surface_scenes::shares_open),
        ("shares_refused", surface_scenes::shares_refused),
        ("shares_empty", surface_scenes::shares_empty),
        ("panel_focused", surface_scenes::panel_focused),
        ("usage_refused", surface_scenes::usage_refused),
        ("register_picker", surface_scenes::register_picker),
        ("sync_panes", surface_scenes::sync_panes),
        ("tui_banner", tui_banner),
    ];
    for (name, build) in cases.iter().copied() {
        record_or_compare(name, &snapshot(name, build));
    }
}

#[test]
fn detach_palette_entry_has_an_accessible_action_name() {
    let (_, tree) = tree_of("palette_detach", scenes::palette_detach);
    assert!(
        tree.nodes().any(|node| {
            node.role == thegn_gui::a11y::Role::ListBoxOption
                && node.name.contains("Detach")
                && node.states.selected
        }),
        "the detach command is named and selected in the accessibility tree: {}",
        tree.dump()
    );
}

#[test]
fn the_panel_names_its_items_and_focuses_the_one_the_keyboard_is_on() {
    let (_, tree) = tree_of("panel_focused", surface_scenes::panel_focused);
    let focused: Vec<_> = tree.nodes().filter(|n| n.states.focused).collect();
    assert_eq!(focused.len(), 1, "one focused node: {focused:?}");
    assert!(
        focused[0].name.contains("view.rs") && focused[0].name.contains("modified"),
        "the focused row is the file, with its status: {:?}",
        focused[0].name
    );
    for want in [
        "Worktree panel",
        "Open full diff",
        "Pull request #2171",
        "ci / lint",
    ] {
        assert!(
            tree.nodes().any(|n| n.name.contains(want)),
            "{want} is in the tree"
        );
    }
}

#[test]
fn a_refused_usage_topic_is_said_in_the_tree_and_no_figures_remain() {
    let (_, tree) = tree_of("usage_refused", surface_scenes::usage_refused);
    assert!(
        tree.nodes()
            .any(|n| n.name.contains("not allowed to read the usage topic")),
        "the refusal is named"
    );
    assert!(
        !tree.nodes().any(|n| n.name.contains("% used")),
        "no usage figures are shown under a refusal"
    );
}

#[test]
fn bindings_picker_exposes_active_and_disabled_choice_state() {
    let (_, tree) = tree_of("bindings_picker", surface_scenes::bindings_picker);
    let active = tree
        .nodes()
        .find(|n| n.name.contains("work") && n.name.contains("active"))
        .expect("active account row is named");
    assert_eq!(active.states.checked, Some(true));
    let disabled = tree
        .nodes()
        .find(|n| n.name.contains("old-login"))
        .expect("unauthenticated account is named");
    assert!(disabled.states.disabled);
    assert!(
        disabled
            .description
            .as_deref()
            .is_some_and(|d| d.contains("Not signed in"))
    );
}

#[test]
fn launch_picker_names_filter_rows_and_the_daemon_disabled_reason() {
    let (_, tree) = tree_of("launch_picker", surface_scenes::launch_picker);
    let filter = tree
        .nodes()
        .find(|node| node.name == "Filter launch catalog")
        .expect("filter has an a11y name");
    assert_eq!(filter.value.as_deref(), Some(""));
    let disabled = tree
        .nodes()
        .find(|node| node.name.contains("Unavailable tool"))
        .expect("disabled catalog row is named");
    assert!(disabled.states.disabled);
    assert!(
        disabled
            .description
            .as_deref()
            .is_some_and(|text| text.contains("Not configured on this daemon"))
    );
}

#[test]
fn launch_exec_refusal_is_an_explicit_a11y_state() {
    let (_, tree) = tree_of("launch_exec_refused", surface_scenes::launch_exec_refused);
    assert!(
        tree.nodes()
            .any(|node| node.name.contains("needs the exec scope"))
    );
}

/// Whether any node's name contains `needle`.
fn named(tree: &Tree, needle: &str) -> bool {
    tree.nodes().any(|n| n.name.contains(needle))
}

#[test]
fn the_theme_builder_names_each_role_with_its_colour_and_verdict_and_both_fields() {
    let (_, tree) = tree_of("theme_builder", surface_scenes::theme_builder);
    let muted = tree
        .nodes()
        .find(|n| n.name.starts_with("Muted text, #"))
        .expect("a role row names its colour");
    assert!(muted.name.contains("AA"), "{}", muted.name);
    assert!(muted.states.selected, "the selected role is selected");
    let hex = tree
        .nodes()
        .find(|n| n.name == "Hex value")
        .expect("the hex field is a named text field");
    assert!(
        hex.value.as_deref().is_some_and(|v| v.starts_with('#')) && hex.states.focused,
        "{hex:?}"
    );
    assert!(
        tree.nodes()
            .any(|n| n.name == "Theme name" && n.value.as_deref() == Some("")),
        "the name field is a text field too"
    );
    let save = tree
        .nodes()
        .find(|n| n.name == "Save")
        .expect("Save is a control");
    assert!(save.states.disabled, "no name, no save");
    assert!(
        save.description
            .as_deref()
            .is_some_and(|d| d.contains("Give the theme a name")),
        "{save:?}"
    );
    assert!(
        named(&tree, "Muted text on the surfaces is") || named(&tree, "Muted text on"),
        "the status line says how the role reads"
    );
}

#[test]
fn a_refused_hex_and_an_unusable_name_are_said_in_the_tree() {
    let (_, tree) = tree_of(
        "theme_builder_invalid",
        surface_scenes::theme_builder_invalid,
    );
    let name = tree
        .nodes()
        .find(|n| n.name == "Theme name")
        .expect("the name field");
    assert_eq!(
        name.value.as_deref(),
        Some("My Theme!"),
        "the name field holds what was typed"
    );
    assert!(
        name.description
            .as_deref()
            .is_some_and(|d| d.contains("lower-case letters")),
        "{name:?}"
    );
    assert!(
        named(&tree, "Use lower-case letters"),
        "the name's problem is the status: {}",
        tree.dump()
    );
    let hex = tree
        .nodes()
        .find(|n| n.name == "Hex value")
        .expect("the hex field");
    assert_eq!(
        hex.value.as_deref(),
        Some("#12"),
        "the half-typed colour is in its field"
    );
    assert!(
        hex.description
            .as_deref()
            .is_some_and(|d| d.contains("hex digits")),
        "{hex:?}"
    );
}

#[test]
fn the_calendar_names_today_events_and_clocks_in_the_display_zone() {
    let (_, tree) = tree_of("calendar", surface_scenes::calendar_open);
    assert!(
        named(&tree, "Wed 10 Mar, today, has events"),
        "today in Los Angeles, not in UTC: {}",
        tree.dump()
    );
    for want in [
        "all day, Quarterly planning",
        "09:30\u{2013}10:00, Standup",
        "13:00\u{2013}14:30, Design review",
        "23:00 \u{2192}, Deploy window",
        "home  04:00  UTC-8",
        "berlin  13:00  UTC+1",
        "tokyo  21:00  UTC+9",
    ] {
        assert!(
            named(&tree, want),
            "{want:?} is in the tree: {}",
            tree.dump()
        );
    }
    let (_, stale) = tree_of("calendar_stale", surface_scenes::calendar_stale);
    assert!(named(&stale, "Calendar data is stale"), "stale is said");
    let (_, refused) = tree_of("calendar_refused", surface_scenes::calendar_refused);
    assert!(
        named(&refused, "--allow-topic calendar:2027-03"),
        "the refusal names the topic to allow"
    );
}

#[test]
fn pipeline_cards_say_status_and_elapsed_only_for_runs_still_going() {
    let (_, tree) = tree_of("pipeline", surface_scenes::pipeline_open);
    for want in [
        "GUI-42, running, merry-stream \u{b7} codex \u{b7} 4m 02s",
        "GUI-47, waiting for you, bright-field \u{b7} codex \u{b7} 1h 02m",
        "GUI-31, failed, old-branch \u{b7} codex",
    ] {
        assert!(named(&tree, want), "{want:?}: {}", tree.dump());
    }
    assert!(
        !named(&tree, "GUI-31, failed, old-branch \u{b7} codex \u{b7}"),
        "a finished run shows no elapsed time"
    );
    let (_, stale) = tree_of("pipeline_stale", surface_scenes::pipeline_stale);
    assert!(named(&stale, "Pipeline data is stale"), "{}", stale.dump());
}

#[test]
fn an_applied_replacement_lists_each_file_and_a_refused_glob_is_the_status() {
    let (_, tree) = tree_of(
        "search_replace_applied",
        surface_scenes::search_replace_applied,
    );
    assert!(named(&tree, "src/main.rs, 1 replaced"));
    assert!(named(
        &tree,
        "src/lib.rs, not written: the final rename failed: permission denied"
    ));
    let (_, glob) = tree_of("search_invalid_glob", surface_scenes::search_invalid_glob);
    assert!(
        named(&glob, "must be relative to the worktree"),
        "{}",
        glob.dump()
    );
    let (_, stale) = tree_of("search_replace_stale", surface_scenes::search_replace_stale);
    assert!(named(&stale, "nothing was written"), "{}", stale.dump());
}

#[test]
fn app_focus_is_exposed_on_the_focused_terminal_pane() {
    let (mut rig, tree) = tree_of("demo", scenes::one_pane);
    let focused: Vec<_> = tree.nodes().filter(|node| node.states.focused).collect();
    assert!(
        focused
            .iter()
            .any(|node| node.role == thegn_gui::a11y::Role::Log),
        "the focused terminal's output is focused"
    );

    rig.act(UiAction::FocusSidebar);
    rig.frame();
    let map = rig.view.hit_map().lock().clone();
    let sidebar = Tree::from_app(&rig.app, &map);
    let focused: Vec<_> = sidebar.nodes().filter(|n| n.states.focused).collect();
    assert_eq!(focused.len(), 1);
    assert_eq!(focused[0].role, thegn_gui::a11y::Role::TreeItem);
}

#[test]
fn every_visible_pane_has_output_and_only_the_focused_pane_owns_terminal_focus() {
    let (_, tree) = tree_of("two_panes", scenes::two_panes_accessibility);
    let panes: Vec<_> = tree
        .nodes()
        .filter(|node| matches!(node.hit, Some(Hit::Pane(_))))
        .collect();
    assert_eq!(
        panes.len(),
        2,
        "both visible pane containers are present: {}",
        tree.dump()
    );
    let modes: Vec<_> = tree
        .nodes()
        .filter(|node| matches!(node.hit, Some(Hit::PaneMode(_))))
        .collect();
    assert!(modes.iter().any(|node| node.name.contains("observer")));
    assert!(modes.iter().any(|node| node.name.contains("interactive")));

    let logs: Vec<_> = tree
        .nodes()
        .filter(|node| node.role == thegn_gui::a11y::Role::Log)
        .collect();
    assert_eq!(
        logs.len(),
        2,
        "both panes expose their screen text: {}",
        tree.dump()
    );
    assert!(logs.iter().any(|node| {
        node.value
            .as_deref()
            .is_some_and(|value| value.contains("observer-pane-marker"))
    }));
    assert!(logs.iter().any(|node| {
        node.value
            .as_deref()
            .is_some_and(|value| value.contains("interactive-pane-marker"))
    }));
    assert_eq!(logs.iter().filter(|node| node.states.focused).count(), 1);
    assert!(
        logs.iter()
            .find(|node| node.states.focused)
            .unwrap()
            .value
            .as_deref()
            .unwrap()
            .contains("interactive-pane-marker")
    );
}

#[test]
fn chipless_observer_mode_and_output_are_exposed_in_single_and_split_layouts() {
    let mut rig = Rig::new(64, 640, 1.0);
    rig.view.set_a11y_names(true);
    rig.act(UiAction::ToggleSidebar);
    rig.act(UiAction::TogglePanel);
    let observer = rig.attach_demo("build-7f3a", 0);
    rig.output(observer, b"\nobs1\r\n");
    rig.settle(80);

    let neutral_tree = |rig: &Rig| {
        let map = rig.view.hit_map().lock().clone();
        Tree::from_app(&rig.app, &map)
    };
    let single = neutral_tree(&rig);
    let single_pane = single
        .nodes()
        .find(|node| node.hit == Some(Hit::Pane(observer)))
        .expect("the single observer pane is projected");
    assert_eq!(
        single_pane.description.as_deref(),
        Some("Observer terminal: output is readable; keyboard input is not sent to this program.")
    );
    assert!(
        !single
            .nodes()
            .any(|node| node.hit == Some(Hit::PaneMode(observer)))
    );
    let single_log = single
        .nodes()
        .find(|node| node.role == thegn_gui::a11y::Role::Log)
        .expect("the observer output is projected");
    assert!(
        single_log
            .value
            .as_deref()
            .is_some_and(|value| value.contains("obs1"))
    );

    // Widen the window so the interactive shell has room to render its marker;
    // the initial state above specifically exercises the chipless width.
    rig.resize(120, 640);
    let interactive = rig.open_demo_shell(UiAction::SplitRight);
    rig.output(observer, b"\nobs2\r\n");
    rig.output(interactive, b"\nsh2\r\n");
    rig.settle(80);
    let split = neutral_tree(&rig);
    let pane_description = |pane| {
        split
            .nodes()
            .find(|node| node.hit == Some(Hit::Pane(pane)))
            .and_then(|node| node.description.as_deref())
    };
    assert_eq!(
        pane_description(observer),
        Some("Observer terminal: output is readable; keyboard input is not sent to this program.")
    );
    assert_eq!(
        pane_description(interactive),
        Some("Interactive terminal: keyboard input is sent to this program.")
    );
    assert!(
        !split
            .nodes()
            .any(|node| node.hit == Some(Hit::PaneMode(observer)))
    );
    let logs: Vec<_> = split
        .nodes()
        .filter(|node| node.role == thegn_gui::a11y::Role::Log)
        .collect();
    assert_eq!(logs.len(), 2);
    assert!(
        logs.iter()
            .any(|node| node.value.as_deref().is_some_and(|v| v.contains("obs2")))
    );
    assert!(
        logs.iter()
            .any(|node| node.value.as_deref().is_some_and(|v| v.contains("sh2")))
    );
    assert_eq!(logs.iter().filter(|node| node.states.focused).count(), 1);
}

#[test]
#[cfg(all(feature = "a11y", not(target_arch = "wasm32")))]
fn native_pane_projection_uses_model_mode_and_keeps_identity_across_neighbors() {
    use thegn_gui::a11y::native::tree_update;
    use thegn_gui::net::PaneId;

    fn tree_and_update(rig: &Rig) -> (Tree, accesskit::TreeUpdate) {
        let map = rig.view.hit_map().lock().clone();
        let tree = Tree::from_app(&rig.app, &map);
        let update = tree_update(&tree);
        (tree, update)
    }

    fn pane_access_node<'a>(
        tree: &Tree,
        update: &'a accesskit::TreeUpdate,
        pane: PaneId,
    ) -> (NodeId, &'a accesskit::Node) {
        let id = tree
            .nodes()
            .find(|node| node.hit == Some(Hit::Pane(pane)))
            .expect("visible pane node")
            .id;
        let node = update
            .nodes
            .iter()
            .find(|(access_id, _)| access_id.0 == id.0)
            .map(|(_, node)| node)
            .expect("pane in native tree update");
        (id, node)
    }

    fn native_log_marker(
        update: &accesskit::TreeUpdate,
        pane: &accesskit::Node,
        expected_marker: &str,
    ) -> accesskit::NodeId {
        let log_id = pane
            .children()
            .iter()
            .find(|child_id| {
                update
                    .nodes
                    .iter()
                    .find(|(id, _)| id.0 == child_id.0)
                    .is_some_and(|(_, node)| node.role() == accesskit::Role::Log)
            })
            .copied()
            .expect("pane owns a native log");
        let (_, log) = update
            .nodes
            .iter()
            .find(|(id, _)| id.0 == log_id.0)
            .expect("pane log is in native tree update");
        let pane_id = pane
            .label()
            .and_then(|label| label.strip_prefix("Terminal pane "))
            .and_then(|label| label.split_once(": "))
            .map(|(pane_id, _)| pane_id)
            .expect("pane native label includes its stable pane ID");
        assert_eq!(
            log.label(),
            Some(format!("Terminal pane {pane_id} output").as_str())
        );
        let marker_is_in_own_log = log.children().iter().any(|line_id| {
            update
                .nodes
                .iter()
                .find(|(id, _)| id.0 == line_id.0)
                .and_then(|(_, line)| line.value())
                .is_some_and(|line| line.contains(expected_marker))
        });
        assert!(
            marker_is_in_own_log,
            "native pane log lacks {expected_marker:?}"
        );
        log_id
    }

    let mut rig = Rig::new(64, 640, 1.0);
    rig.view.set_a11y_names(true);
    rig.act(UiAction::ToggleSidebar);
    rig.act(UiAction::TogglePanel);
    let observer = rig.attach_demo("build-7f3a", 0);
    rig.settle(80);
    let (single_tree, single_update) = tree_and_update(&rig);
    let (survivor_id, single_pane) = pane_access_node(&single_tree, &single_update, observer);
    let survivor_title = rig.app.panes[&observer].display_title().to_string();
    assert_eq!(
        single_pane.label(),
        Some(format!("Terminal pane {observer}: {survivor_title}").as_str())
    );
    assert_eq!(
        single_pane.description(),
        Some("Observer terminal: output is readable; keyboard input is not sent to this program.")
    );
    assert!(
        !single_tree
            .nodes()
            .any(|node| node.hit == Some(Hit::PaneMode(observer))),
        "the narrow single observer has no mode chip"
    );
    rig.resize(120, 640);
    let neighbor = rig.open_demo_shell(UiAction::SplitRight);
    rig.output(observer, b"\nobs1\r\n");
    rig.output(neighbor, b"\nsh2\r\n");
    rig.settle(80);
    let (split_tree, split_update) = tree_and_update(&rig);
    let (split_survivor_id, split_survivor) =
        pane_access_node(&split_tree, &split_update, observer);
    assert_eq!(split_survivor_id, survivor_id);
    assert_eq!(split_survivor.label(), single_pane.label());
    assert_eq!(
        split_survivor.description(),
        Some("Observer terminal: output is readable; keyboard input is not sent to this program.")
    );
    let (_, interactive_pane) = pane_access_node(&split_tree, &split_update, neighbor);
    assert_eq!(
        interactive_pane.description(),
        Some("Interactive terminal: keyboard input is sent to this program.")
    );
    assert!(
        !split_tree
            .nodes()
            .any(|node| node.hit == Some(Hit::PaneMode(observer))),
        "the narrow observer has no mode chip"
    );
    let logs: Vec<_> = split_tree
        .nodes()
        .filter(|node| node.role == thegn_gui::a11y::Role::Log)
        .collect();
    assert_eq!(logs.len(), 2);
    assert!(
        logs.iter()
            .any(|node| { node.value.as_deref().is_some_and(|v| v.contains("obs1")) })
    );
    assert!(
        logs.iter()
            .any(|node| { node.value.as_deref().is_some_and(|v| v.contains("sh2")) })
    );
    let observer_log = native_log_marker(
        &split_update,
        pane_access_node(&split_tree, &split_update, observer).1,
        "obs1",
    );
    let interactive_log = native_log_marker(
        &split_update,
        pane_access_node(&split_tree, &split_update, neighbor).1,
        "sh2",
    );
    assert_eq!(
        split_update.focus.0,
        logs.iter().find(|node| node.states.focused).unwrap().id.0
    );
    assert_eq!(split_update.focus, interactive_log);
    assert!(
        logs.iter()
            .find(|node| node.states.focused)
            .unwrap()
            .value
            .as_deref()
            .unwrap()
            .contains("sh2")
    );

    rig.act(UiAction::FocusPane(thegn_ui_core::center::Move::Left));
    rig.settle(80);
    let (focused_tree, focused_update) = tree_and_update(&rig);
    let focused_logs: Vec<_> = focused_tree
        .nodes()
        .filter(|node| node.role == thegn_gui::a11y::Role::Log && node.states.focused)
        .collect();
    assert_eq!(focused_logs.len(), 1);
    assert_eq!(focused_update.focus.0, focused_logs[0].id.0);
    let focused_observer = pane_access_node(&focused_tree, &focused_update, observer).1;
    assert_eq!(
        native_log_marker(&focused_update, focused_observer, "obs1"),
        observer_log
    );
    assert_eq!(focused_update.focus, observer_log);
    assert!(focused_logs[0].value.as_deref().unwrap().contains("obs1"));

    rig.act(UiAction::FocusPane(thegn_ui_core::center::Move::Right));
    rig.act(UiAction::ClosePane);
    rig.settle(80);
    let (closed_tree, closed_update) = tree_and_update(&rig);
    let (closed_survivor_id, closed_survivor) =
        pane_access_node(&closed_tree, &closed_update, observer);
    assert_eq!(closed_survivor_id, survivor_id);
    assert_eq!(closed_survivor.label(), single_pane.label());
    assert_eq!(
        native_log_marker(&closed_update, closed_survivor, "obs1"),
        observer_log
    );
    assert_eq!(closed_update.focus, observer_log);
}

#[test]
fn the_sidebar_is_a_tree_whose_rows_name_state_and_nest_by_depth() {
    let (_, tree) = tree_of("demo", scenes::one_pane);
    let dump = tree.dump();
    assert!(dump.contains("tree \"Projects, worktrees and sessions\""));
    assert!(dump.contains("treeitem \"Project thegn, 3 worktrees\" [expanded]"));
    assert!(
        dump.contains("    treeitem \"Worktree main, 1 live session\""),
        "worktrees nest under their project and read singular"
    );
    assert!(
        dump.contains("button \"New session in worktree main\""),
        "a row's + names its row"
    );
}

#[test]
fn a_dialog_is_modal_and_names_its_fields_and_buttons() {
    let (_, tree) = tree_of("dialog", dialog);
    let dump = tree.dump();
    assert!(dump.contains("dialog \"New worktree\""), "{dump}");
    assert!(dump.contains("[modal]"));
    assert!(
        !dump.contains("tablist") && !dump.contains("treeitem"),
        "the page behind a modal is unreachable"
    );
    assert!(
        dump.contains("textfield \"Branch"),
        "fields carry their label"
    );
    assert!(
        tree.nodes().any(|n| n.name == "Create"
            && n.role == thegn_gui::a11y::Role::Button
            && n.states.disabled),
        "the primary button is named and disabled until the form is complete"
    );
    assert!(
        tree.nodes()
            .any(|n| n.name == "Cancel" && n.action.is_some()),
        "cancel stays reachable"
    );
}

#[test]
fn the_palette_is_a_combobox_over_a_listbox_of_options() {
    let (_, tree) = tree_of("palette", scenes::palette);
    let dump = tree.dump();
    assert!(dump.contains("combobox \"Search commands\""), "{dump}");
    assert!(dump.contains("listbox \"Commands\""));
    assert!(dump.contains("listboxoption"));
    assert!(
        tree.nodes()
            .any(|n| n.role == thegn_gui::a11y::Role::ListBoxOption && n.states.selected),
        "the highlighted command is selected"
    );
}

#[test]
fn settings_controls_are_named_switches_with_state() {
    let (_, tree) = tree_of("settings", surface_scenes::settings_themes);
    let dump = tree.dump();
    assert!(dump.contains("dialog \"Settings\""), "{dump}");
    assert!(dump.contains("tab \"Theme\" [selected]"));
    assert!(
        tree.nodes()
            .any(|n| n.role == thegn_gui::a11y::Role::ListBoxOption && n.states.selected),
        "the chosen theme is selected"
    );
}

#[test]
fn a_context_menu_gives_the_reason_an_entry_is_unavailable() {
    let (_, tree) = tree_of("context_menu", context_menu);
    let disabled: Vec<_> = tree
        .nodes()
        .filter(|n| n.role == thegn_gui::a11y::Role::MenuItem && n.states.disabled)
        .collect();
    assert!(!disabled.is_empty());
    assert!(
        disabled.iter().all(|n| n
            .description
            .as_deref()
            .is_some_and(|d| d.starts_with("unavailable: "))),
        "{disabled:?}"
    );
}

#[test]
fn the_pairing_question_is_reachable_and_answerable_by_assistive_technology() {
    let (mut rig, tree) = tree_of("pair_confirmation", scenes::pair_confirm);
    let dump = tree.dump();
    assert!(dump.contains("dialog \"Pair with this daemon?\""), "{dump}");
    let cancel = tree
        .nodes()
        .find(|n| n.name.starts_with("Cancel"))
        .expect("a cancel button");
    assert!(cancel.states.default, "cancel is the default answer");
    let effects = tree.activate(cancel.id, &mut rig.app);
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, thegn_gui::app::Effect::PairDecision(false))),
        "{effects:?}"
    );
}

#[test]
fn activating_a_control_runs_the_same_path_as_a_click() {
    let (mut rig, tree) = tree_of("demo", scenes::one_pane);
    let palette = tree
        .nodes()
        .find(|n| n.name == "Open command palette")
        .expect("the masthead palette button");
    tree.activate(palette.id, &mut rig.app);
    assert!(rig.app.palette.is_some());
}

#[test]
fn a_sync_confirmation_exposes_its_default_button_and_what_it_will_touch() {
    let (_, tree) = tree_of(
        "git_sync_confirmation",
        surface_scenes::git_sync_confirmation,
    );
    let dump = tree.dump();
    assert!(dump.contains("dialog \"Confirm git Push\""), "{dump}");
    assert!(
        tree.nodes()
            .any(|n| n.name == "Cancel" && n.states.default && n.states.focused),
        "Cancel is the default and has the keyboard: {dump}"
    );
    let described = |needle: &str| {
        tree.nodes()
            .any(|n| n.description.as_deref().is_some_and(|d| d.contains(needle)))
    };
    for named in ["Worktree:", "Branch:", "Remote: origin"] {
        assert!(described(named), "the dialog names {named}: {dump}");
    }
}

#[test]
fn stale_data_says_so_and_the_write_buttons_say_why_they_are_off() {
    let (_, tree) = tree_of("stale_panel", surface_scenes::stale_panel);
    let dump = tree.dump();
    for note in ["Stale panel", "Stale sidebar"] {
        assert!(
            tree.nodes()
                .any(|n| n.name == note && n.states.live && n.value.is_some()),
            "{note} is announced: {dump}"
        );
    }
    for button in ["Pull", "Push"] {
        let node = tree
            .nodes()
            .find(|n| n.name == button && n.states.disabled)
            .unwrap_or_else(|| panic!("{button} is disabled while stale: {dump}"));
        assert!(
            node.description
                .as_deref()
                .is_some_and(|d| d.contains("waiting for a live update")),
            "{button} says why: {:?}",
            node.description
        );
    }
    assert!(
        tree.nodes()
            .any(|n| n.name == "Fetch" && !n.states.disabled),
        "a fetch only reads, so it stays on"
    );
}

#[test]
fn the_diff_exposes_exactly_one_keyboard_owner_at_a_time() {
    let owners = |tree: &thegn_gui::a11y::Tree| -> Vec<(thegn_gui::a11y::Role, String)> {
        tree.nodes()
            .filter(|n| n.states.focused)
            .map(|n| (n.role, n.name.clone()))
            .collect()
    };
    let (_, editing) = tree_of("diff", surface_scenes::diff_open);
    let got = owners(&editing);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, thegn_gui::a11y::Role::TextField);
    assert!(got[0].1.starts_with("Commit message"), "{got:?}");

    let (_, browsing) = tree_of("diff_list_focused", surface_scenes::diff_list_focused);
    let got = owners(&browsing);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, thegn_gui::a11y::Role::ListBoxOption, "{got:?}");
}

#[test]
fn every_usage_meter_has_a_text_alternative_with_its_figure_and_reset() {
    let (_, tree) = tree_of("usage", surface_scenes::usage_open);
    for want in [
        "claude · work, 5h window: 31% used, resets in",
        "codex · home, 5h window: 78% used, nearly full",
        "codex · home, 7d window: 95% used, almost exhausted",
        "Model proxy spend, last 7 days: $12.48",
        "Stale: Usage data is stale",
    ] {
        assert!(
            tree.nodes().any(|n| n.name.contains(want)),
            "{want:?} is in the tree: {}",
            tree.dump()
        );
    }
}

#[test]
fn the_monitor_table_names_each_target_with_its_health_and_last_seen() {
    let (_, tree) = tree_of("monitor", surface_scenes::monitor_open);
    for want in [
        "node, up, 12 samples, last seen now",
        "queue, stale, 3 samples, last seen an earlier scrape",
        "Frame cost p50: 3.25 ms",
        "Live: Metrics data is current",
    ] {
        assert!(
            tree.nodes().any(|n| n.name.contains(want)),
            "{want:?} is in the tree: {}",
            tree.dump()
        );
    }
}

#[test]
fn a_cost_without_enough_frames_reads_as_a_dash_in_the_tree_too() {
    let (_, tree) = tree_of("monitor_stale", surface_scenes::monitor_stale);
    assert!(
        tree.nodes().any(|n| n.name == "Frame cost p50: —"),
        "{}",
        tree.dump()
    );
    assert!(
        tree.nodes()
            .any(|n| n.name.starts_with("Stale: Metrics data is stale"))
    );
}

fn tree_names(rig: &mut Rig) -> Vec<String> {
    rig.settle(40);
    rig.frame();
    let map = rig.view.hit_map().lock().clone();
    Tree::from_app(&rig.app, &map)
        .nodes()
        .map(|n| n.name.clone())
        .collect()
}

#[test]
fn the_replay_overlay_is_named_and_says_where_it_is() {
    use thegn_gui::app::Effect;
    let mut rig = Rig::new(1280, 800, 1.0);
    rig.view.set_a11y_names(true);
    let pane = rig.attach_demo("build-7f3a", 14);
    rig.output(pane, b"replay accessibility output\r\n");
    let fx = rig.act(UiAction::EnterReplay);
    let token = fx
        .iter()
        .find_map(|e| match e {
            Effect::LoadReplay { token, .. } => Some(*token),
            _ => None,
        })
        .expect("a load was asked for");
    let cast = thegn_gui::surfaces::replay::Cast::parse(
        "gui_1.cast",
        &[
            r#"{"version":2,"width":8,"height":2}"#,
            r#"[0.5,"o","\u001b[2J\u001b[Hone\r\nrow"]"#,
            r#"[2.0,"o","\u001b[2J\u001b[Htwo\r\nrow"]"#,
        ]
        .join("\n"),
    )
    .unwrap();
    rig.update(UiEvent::ReplayLoaded {
        token,
        result: Ok(Box::new(cast)),
    });
    let names = tree_names(&mut rig);
    assert!(
        names.iter().any(|n| n == "Replay of a GUI recording"),
        "{names:?}"
    );
    assert!(
        names.iter().any(|n| n == "Replay of gui_1.cast"),
        "{names:?}"
    );
    assert!(
        names.iter().any(|n| n.starts_with("⏸ 0:00 / 0:02")),
        "the position and state are readable: {names:?}"
    );
}

#[test]
fn the_pane_search_results_are_a_named_list_of_the_matching_lines() {
    let mut rig = Rig::new(1280, 800, 1.0);
    rig.view.set_a11y_names(true);
    let pane = rig.attach_demo("build-7f3a", 14);
    rig.output(pane, b"zzneedle line here\r\n");
    rig.act(UiAction::SearchGlobal);
    rig.update(UiEvent::Ime("zzneedle".into()));
    for _ in 0..20 {
        let hits = rig.app.palette.as_ref().map_or(0, |p| p.items.len());
        if hits > 0 {
            break;
        }
        let Some(due) = rig.app.next_deadline() else {
            break;
        };
        rig.update(UiEvent::Deadline { now: due });
    }
    let names = tree_names(&mut rig);
    assert!(
        names.iter().any(|n| n == "Pane search results"),
        "{names:?}"
    );
    assert!(
        names.iter().any(|n| n.starts_with("zzneedle line here")),
        "{names:?}"
    );
}

#[test]
fn the_drawer_terminal_is_named_as_a_drawer() {
    use thegn_gui::app::Effect;
    use thegn_gui::net::{NetCmd, NetEvent};
    let mut rig = Rig::new(1280, 800, 1.0);
    rig.view.set_a11y_names(true);
    rig.attach_demo("build-7f3a", 14);
    let fx = rig.act(UiAction::ToggleFilesDrawer);
    let (req, worktree) = fx
        .iter()
        .find_map(|e| match e {
            Effect::Net(NetCmd::ReadSandboxProfile { req, worktree }) => {
                Some((*req, worktree.clone()))
            }
            _ => None,
        })
        .expect("the profile is read first");
    let fx = rig.update(UiEvent::Net(NetEvent::SandboxProfileRead {
        req,
        worktree,
        result: Ok(None),
    }));
    let token = fx
        .iter()
        .find_map(|e| match e {
            Effect::Net(NetCmd::OpenDrawer { token, .. }) => Some(*token),
            _ => None,
        })
        .expect("the daemon is asked to run it");
    rig.update(UiEvent::Net(NetEvent::DrawerOpened {
        token,
        result: Ok("drawer-1".into()),
    }));
    let names = tree_names(&mut rig);
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("Drawer terminal: Files (yazi)")),
        "{names:?}"
    );
}
