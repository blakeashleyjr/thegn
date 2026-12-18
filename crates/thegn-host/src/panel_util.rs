//! Panel file-open / persistence helpers (extracted from the ratchet-pinned
//! `run.rs`). Pure decisions plus client-preference updates (an in-memory
//! change; the file write is coalesced off the loop).

use crate::chrome::FrameModel;

/// The editor invocation for a worktree-relative `path`, with the universal
/// `+N` line jump when a location is known. Shared by every panel open path
/// (changed files, review threads, failing tests).
/// Plan the editor launch for `path` (at `line`) through the editor seam
/// (`thegn_core::editor`): `[editor] command` → `[[tools]] editor` →
/// `$VISUAL`/`$EDITOR` → `vi`, with the program's own line-jump syntax.
pub(crate) fn editor_launch(
    cfg: &thegn_core::config::Config,
    path: &str,
    line: Option<usize>,
) -> thegn_core::editor::EditorLaunch {
    let req = thegn_core::editor::OpenRequest {
        path,
        line,
        col: None,
    };
    thegn_core::editor::editor_for(cfg)
        .open(&req)
        .unwrap_or_else(|_| thegn_core::editor::launch_line("vi", &req))
}

/// Run an editor shell line as a detached, reaped process (windowed editors
/// and the explicit "open externally" keys).
pub(crate) fn spawn_editor_detached(command: &str, cwd: Option<&std::path::Path>) {
    crate::actions::spawn_detached_reaped(editor_detached_command(command, cwd));
}

fn editor_detached_command(command: &str, cwd: Option<&std::path::Path>) -> std::process::Command {
    editor_detached_command_with_shell(&thegn_core::util::shell(), command, cwd)
}

fn editor_detached_command_with_shell(
    shell: &str,
    command: &str,
    cwd: Option<&std::path::Path>,
) -> std::process::Command {
    let argv = thegn_core::shellinv::run_argv(shell, command);
    let mut c = std::process::Command::new(&argv[0]);
    c.args(&argv[1..]);
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    c.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    c
}

/// Open `path` in the editor the way its placement wants: terminal editors
/// get a center tab (or, with `in_pane`, a split next to `focused`); windowed
/// editors are spawned detached so no dead pane is left behind. Returns
/// whether the editor placement is pane-based (the caller then moves focus to
/// the center).
#[allow(clippy::too_many_arguments)] // mirrors open_command_pane's shape + placement inputs
pub(crate) fn open_editor(
    session: &mut crate::session::Session,
    panes: &mut crate::panes::Panes,
    cfg: &thegn_core::config::Config,
    path: &str,
    line: Option<usize>,
    cwd: Option<&std::path::Path>,
    center: crate::compositor::Rect,
    in_pane: Option<u32>,
) -> bool {
    let launch = editor_launch(cfg, path, line);
    match launch.placement {
        thegn_core::editor::Placement::External => {
            spawn_editor_detached(&launch.command, cwd);
            false
        }
        thegn_core::editor::Placement::Pane => {
            let prior_focus = session.active_tab().map(|tab| tab.focused_pane);
            let prior_count = panes.table.len();
            match in_pane {
                Some(focused) => crate::actions::open_command_pane(
                    session,
                    panes,
                    focused,
                    &launch.command,
                    cwd,
                    center,
                ),
                None => {
                    crate::actions::open_command_tab(session, panes, &launch.command, cwd, center)
                }
            }
            let focused = session.active_tab().map(|tab| tab.focused_pane);
            let opened = focused != prior_focus || panes.table.len() > prior_count;
            if opened {
                let focused = focused.unwrap_or(0);
                let path = cwd.map_or_else(
                    || std::path::PathBuf::from(path),
                    |directory| directory.join(path),
                );
                panes.note_editor_file(focused, path.to_string_lossy().into_owned());
            }
            true
        }
    }
}

/// Compact Tests snapshot navigation target. Display text is deliberately
/// excluded: only a captured source location can open an editor target.
pub(crate) fn compact_test_target(
    tests: &crate::panel::TestsLite,
    index: usize,
) -> Option<(String, usize)> {
    tests
        .failures
        .get(index)
        .and_then(|(_, location, _)| location.as_ref())
        .map(|location| (location.path.clone(), location.line))
}

/// The cursor-th row of the files accordion tree (dir or file), matching the
/// renderer's visible-row order exactly (collapsed subtrees excluded).
pub(crate) fn file_entry_at(
    model: &FrameModel,
    collapsed: &std::collections::HashSet<String>,
    filter: &str,
    cursor: usize,
) -> Option<crate::panel::FileEntry> {
    // Reuse the tree hydration pre-built off-loop (the renderer's source of
    // truth) instead of re-sorting the whole listing per keypress; the
    // changes-only fallback mirrors the renderer's while hydration is
    // in flight.
    let fallback;
    let tree: &[crate::panel::FileEntry] = if !model.panel.file_tree.is_empty() {
        &model.panel.file_tree
    } else {
        let paths: Vec<String> = model.panel.changes.iter().map(|c| c.path.clone()).collect();
        fallback = crate::panel::build_file_tree(&paths);
        &fallback
    };
    crate::panel::file_tree_visible_filtered(tree, collapsed, filter)
        .into_iter()
        .nth(cursor)
        .map(|(_, e)| e.clone())
}

/// Toggle a directory's collapsed state in `panel_ui.files_collapsed` and
/// remember it in the client preferences.
pub(crate) fn toggle_files_collapse(panel_ui: &mut crate::panel::PanelUi, dir: &str) {
    let collapsed = if panel_ui.files_collapsed.remove(dir) {
        false
    } else {
        panel_ui.files_collapsed.insert(dir.to_string());
        true
    };
    crate::client_prefs::update(|prefs| prefs.panel.set_files_collapsed(dir, collapsed));
}

/// Remember the accordion's open section + wide mode + active tab, and the
/// width class of the open section, in the client preferences (a coalesced
/// off-loop file write; the loop does no I/O here).
pub(crate) fn persist_panel_state(panel_ui: &crate::panel::PanelUi) {
    let (open, width, tab) = (
        panel_ui.open.as_key(),
        panel_ui.width.as_key(),
        panel_ui.tab.as_key(),
    );
    crate::client_prefs::update(|prefs| {
        let panel = &mut prefs.panel;
        panel.open = Some(open.to_string());
        panel.width = Some(width.to_string());
        panel.tab = Some(tab.to_string());
        // Per-section width memory, so each section reopens at the width it
        // was last used at.
        panel.set_section_width(open, width);
    });
}

/// Persist an explicit plain-terminal panel toggle under its cwd context.
pub(crate) fn persist_plain_panel_visibility(path: &std::path::Path, visible: bool) {
    let key = path.to_string_lossy().into_owned();
    let value = if visible { "1" } else { "0" };
    crate::db_task::persist(move |db| {
        use thegn_core::store::WorkspaceStore as _;
        let _ = db.set_ui_state("panel.plain", &key, value); // best-effort: UI preference cache
    });
}

pub(crate) fn persist_help_state(page: &str, scroll: usize) {
    crate::client_prefs::update(|prefs| {
        prefs.panel.help_page = Some(page.to_string());
        prefs.panel.help_scroll = u32::try_from(scroll).ok();
    });
}

/// What [`restore_panel_state`] hands back to the loop.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RestoredPanel {
    /// The separator-dragged Normal width, which wins over `[panel] width`.
    pub(crate) cols_pref: Option<usize>,
    /// The Help page and scroll as last persisted, so an unchanged view is not
    /// rewritten. Only set when the panel restored onto the Help section.
    pub(crate) help_persisted: Option<(String, usize)>,
}

/// Apply the persisted panel state to a fresh [`crate::panel::PanelUi`]. Unknown
/// section, tab or width keys (a newer or hand-edited file) are ignored.
pub(crate) fn restore_panel_state(
    saved: &thegn_ui_core::prefs::PanelPrefs,
    panel_ui: &mut crate::panel::PanelUi,
) -> RestoredPanel {
    use crate::layout::PanelWidth;
    let mut restored = RestoredPanel::default();
    if let Some(section) = saved
        .open
        .as_deref()
        .and_then(crate::panel::Section::from_key)
    {
        panel_ui.open = section;
    }
    restored.cols_pref = saved.cols.and_then(|c| usize::try_from(c).ok());
    if let Some(width) = saved.width.as_deref() {
        panel_ui.width = PanelWidth::from_key(width);
    }
    if let Some(tab) = saved
        .tab
        .as_deref()
        .and_then(crate::panel::PanelTab::from_key)
    {
        panel_ui.tab = tab;
    }
    panel_ui
        .files_collapsed
        .extend(saved.files_collapsed.iter().cloned());
    if let Some(page) = &saved.help_page {
        panel_ui.help.page.clone_from(page);
    }
    if panel_ui.open == crate::panel::Section::Help
        && let Some(scroll) = saved.help_scroll.and_then(|s| usize::try_from(s).ok())
    {
        panel_ui.scroll = scroll;
        restored.help_persisted = Some((
            if panel_ui.help.page.is_empty() {
                "index".to_string()
            } else {
                panel_ui.help.page.clone()
            },
            scroll,
        ));
    }
    // The per-section width memory; the restored global width is authoritative
    // for the restored OPEN section (it was written by the same persist), so
    // seed it last for coherence.
    for (key, width) in &saved.section_widths {
        if let Some(section) = crate::panel::Section::from_key(key) {
            panel_ui
                .section_widths
                .insert(section, PanelWidth::from_key(width));
        }
    }
    panel_ui
        .section_widths
        .insert(panel_ui.open, panel_ui.width);
    restored
}

pub(crate) fn help_persist_due(
    open: crate::panel::Section,
    page: &str,
    scroll: usize,
    last: Option<(&str, usize)>,
) -> bool {
    open == crate::panel::Section::Help && last != Some((page, scroll))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_command_goes_through_the_seam() {
        // A concrete `[editor] command` template is honoured verbatim (and is
        // environment-independent, so this test is hermetic).
        let mut cfg = thegn_core::config::Config::default();
        cfg.editor.command = "ed {path} +{line}".into();
        assert_eq!(
            editor_launch(&cfg, "src/main.rs", None).command,
            "ed src/main.rs +"
        );
        assert_eq!(
            editor_launch(&cfg, "src/main.rs", Some(42)).command,
            "ed src/main.rs +42"
        );
        // Quoting: a single quote in the path is shell-escaped as '\''.
        assert_eq!(
            editor_launch(&cfg, "a'b.rs", None).command,
            r"ed 'a'\''b.rs' +"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test-only: runs a harmless shell command to check detached stdio"
    )]
    fn detached_editor_command_discards_terminal_stdio() {
        let Some(shell) = crate::platform::known_test_shell() else {
            return;
        };
        let mut command = editor_detached_command_with_shell(shell, "echo out; echo err >&2", None);
        let output = command.output().expect("run detached editor command");
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn help_persist_is_due_only_for_a_changed_open_help_view() {
        assert!(!help_persist_due(
            crate::panel::Section::Help,
            "index",
            0,
            Some(("index", 0))
        ));
        assert!(help_persist_due(
            crate::panel::Section::Help,
            "panel",
            4,
            Some(("index", 0))
        ));
        assert!(!help_persist_due(
            crate::panel::Section::Keys,
            "index",
            0,
            None
        ));
    }

    #[test]
    fn restore_applies_every_persisted_field() {
        let mut saved = thegn_ui_core::prefs::PanelPrefs {
            open: Some("help".into()),
            width: Some("half".into()),
            cols: Some(72),
            tab: Some("work".into()),
            help_page: Some("sidebar".into()),
            help_scroll: Some(9),
            ..Default::default()
        };
        saved.set_files_collapsed("src/a", true);
        saved.set_section_width("files", "full");
        let mut ui = crate::panel::PanelUi::default();
        let restored = restore_panel_state(&saved, &mut ui);

        assert_eq!(ui.open, crate::panel::Section::Help);
        assert_eq!(ui.width, crate::layout::PanelWidth::Half);
        assert_eq!(ui.tab, crate::panel::PanelTab::from_key("work").unwrap());
        assert!(ui.files_collapsed.contains("src/a"));
        assert_eq!(ui.help.page, "sidebar");
        assert_eq!(ui.scroll, 9);
        assert_eq!(restored.cols_pref, Some(72));
        assert_eq!(restored.help_persisted, Some(("sidebar".to_string(), 9)));
        assert_eq!(
            ui.section_widths.get(&crate::panel::Section::Files),
            Some(&crate::layout::PanelWidth::Full)
        );
        assert_eq!(
            ui.section_widths.get(&crate::panel::Section::Help),
            Some(&crate::layout::PanelWidth::Half),
            "the open section's width is seeded last"
        );
    }

    #[test]
    fn restore_ignores_unknown_keys_and_a_stale_help_scroll() {
        let saved = thegn_ui_core::prefs::PanelPrefs {
            open: Some("no-such-section".into()),
            tab: Some("no-such-tab".into()),
            help_scroll: Some(4),
            ..Default::default()
        };
        let mut ui = crate::panel::PanelUi::default();
        let before_open = ui.open;
        let restored = restore_panel_state(&saved, &mut ui);
        assert_eq!(ui.open, before_open);
        assert_eq!(restored, RestoredPanel::default());
        assert_eq!(ui.scroll, 0, "scroll only restores onto the Help section");
    }

    #[test]
    fn panel_persistence_round_trips_through_the_client_prefs() {
        crate::client_prefs::reset_for_test();
        let mut ui = crate::panel::PanelUi {
            open: crate::panel::Section::Files,
            width: crate::layout::PanelWidth::Full,
            ..Default::default()
        };
        persist_panel_state(&ui);
        toggle_files_collapse(&mut ui, "src/b");
        persist_help_state("index", 3);

        let saved = crate::client_prefs::snapshot().panel;
        assert_eq!(saved.open.as_deref(), Some("files"));
        assert_eq!(saved.section_widths["files"], "full");
        assert!(saved.files_collapsed.contains("src/b"));
        assert_eq!(saved.help_scroll, Some(3));

        let mut fresh = crate::panel::PanelUi::default();
        restore_panel_state(&saved, &mut fresh);
        assert_eq!(fresh.open, crate::panel::Section::Files);
        assert!(fresh.files_collapsed.contains("src/b"));

        toggle_files_collapse(&mut ui, "src/b");
        assert!(
            crate::client_prefs::snapshot()
                .panel
                .files_collapsed
                .is_empty()
        );
        crate::client_prefs::reset_for_test();
    }
}
