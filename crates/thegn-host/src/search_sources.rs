//! Search source construction and exact jumps into live terminal scrollback.

use thegn_core::history::{HistoryBuffer, UNKNOWN_CAPTURE};
use thegn_core::search::{SearchCommand, SearchScope};

use crate::panes::Panes;

const SEARCH_LABEL_MAX_CHARS: usize = 32;
const SEARCH_HISTORY_MAX_LINES: usize = 10_000;
const SEARCH_JUMP_MISSING: &str = "search: that line is no longer in this pane's scrollback (or came from a full-screen app); Alt r opens replay";

/// Sanitize one user- or pane-provided label component without doing any I/O.
fn clean_part(value: &str) -> String {
    let chars: Vec<_> = value
        .chars()
        .filter(|c| !c.is_control())
        .take(SEARCH_LABEL_MAX_CHARS + 1)
        .collect();
    if chars.len() <= SEARCH_LABEL_MAX_CHARS {
        return chars.into_iter().collect();
    }
    let ellipsis = crate::caps::active_glyphs().ellipsis;
    let prefix_len = SEARCH_LABEL_MAX_CHARS.saturating_sub(ellipsis.chars().count());
    let mut out: String = chars.into_iter().take(prefix_len).collect();
    out.push_str(ellipsis);
    out
}

/// "worktree · tab · program", skipping whichever parts are empty. Pure.
pub(crate) fn source_label(worktree: Option<&str>, tab_title: &str, pane_name: &str) -> String {
    let worktree = worktree.map(clean_part).filter(|s| !s.is_empty());
    let tab = clean_part(tab_title);
    let tab = if !tab.is_empty() && tab.chars().all(|c| c.is_ascii_digit()) {
        format!("tab {tab}")
    } else {
        tab
    };
    let pane = clean_part(pane_name);

    [
        worktree.as_deref().unwrap_or(""),
        tab.as_str(),
        pane.as_str(),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ")
}

/// OSC title when set, else `Pane::program()`; control chars removed, cut to
/// 32 chars with the seg ellipsis glyph. This deliberately never reads `/proc`.
pub(crate) fn pane_display_name(title: Option<String>, program: &str) -> String {
    let title = title.as_deref().map(clean_part).filter(|s| !s.is_empty());
    title.unwrap_or_else(|| clean_part(program))
}

/// The live `(worktree group, tab)` that owns `pane_id`. A pane can briefly
/// outlive its tab during teardown, hence the `Option`.
fn owner(
    session: &crate::session::Session,
    pane_id: u32,
) -> Option<(&crate::session::WorktreeGroup, &crate::session::Tab)> {
    session.worktrees.iter().find_map(|group| {
        group
            .tabs
            .iter()
            .find(|tab| tab.center.pane_ids().contains(&pane_id))
            .map(|tab| (group, tab))
    })
}

/// Build owned `(pane_id, label, HistoryBuffer)` sources from rendered
/// emulator text. The scope determines which live panes from `session`
/// contribute; every row is labelled with its worktree, tab and program so a
/// result is never just a bare line (THE-2241).
pub(crate) fn build_search_sources(
    scope: thegn_core::search::SearchScope,
    session: &crate::session::Session,
    panes: &Panes,
    _focused: u32,
) -> Vec<(u32, String, HistoryBuffer)> {
    let mut out = Vec::new();
    let mut push = |pane_id: u32, worktree: Option<&str>, tab_title: &str| {
        if let Some(pane) = panes.table.get(&pane_id) {
            let pane_name = pane_display_name(pane.emulator().title(), pane.program());
            let label = source_label(worktree, tab_title, &pane_name);
            let emulator = pane.emulator();
            let lines = emulator
                .search_text(SEARCH_HISTORY_MAX_LINES)
                .unwrap_or_else(|| {
                    let Some(grid) = emulator.grid_snapshot() else {
                        return Vec::new();
                    };
                    let mut lines = grid
                        .into_iter()
                        .map(|row| {
                            let mut line = String::new();
                            for cell in row {
                                line.push_str(&cell.text);
                            }
                            line.trim_end().to_owned()
                        })
                        .collect::<Vec<_>>();
                    while lines.last().is_some_and(String::is_empty) {
                        lines.pop();
                    }
                    lines
                });
            let mut history = HistoryBuffer::new(lines.len().max(1));
            for line in lines {
                history.push_line_at(line, UNKNOWN_CAPTURE);
            }
            out.push((pane_id, label, history));
        }
    };

    match scope {
        // A pane-scoped search can still be read a day later (the overlay
        // restores its query), so the row says where it came from too.
        SearchScope::Pane(id) => match owner(session, id) {
            Some((group, tab)) => push(id, Some(group.name.as_str()), &tab.title),
            // Mid-teardown: name the pane alone rather than invent a scope.
            None => push(id, None, ""),
        },
        SearchScope::Tab => {
            if let Some(tab) = session.active_tab() {
                let worktree = session.active_group().map(|g| g.name.as_str());
                for pane_id in tab.center.pane_ids() {
                    push(pane_id, worktree, &tab.title);
                }
            }
        }
        SearchScope::Worktree => {
            if let Some(group) = session.active_group() {
                for tab in &group.tabs {
                    for pane_id in tab.center.pane_ids() {
                        push(pane_id, Some(group.name.as_str()), &tab.title);
                    }
                }
            }
        }
        // A workspace search spans groups, so the worktree name is the
        // part that cannot be guessed: two tabs can share a title.
        SearchScope::Workspace => {
            for group in &session.worktrees {
                for tab in &group.tabs {
                    for pane_id in tab.center.pane_ids() {
                        push(pane_id, Some(group.name.as_str()), &tab.title);
                    }
                }
            }
        }
        // A closed pane has no live emulator history to snapshot here.
        SearchScope::Past => {}
    }
    out
}

/// Build captured command sources from panes included by the live search scope.
pub(crate) fn build_command_sources(
    scope: SearchScope,
    session: &crate::session::Session,
    panes: &Panes,
) -> Vec<SearchCommand> {
    let pane_ids: Vec<u32> = match scope {
        SearchScope::Pane(id) => vec![id],
        SearchScope::Tab => session
            .active_tab()
            .map(|tab| tab.center.pane_ids())
            .unwrap_or_default(),
        SearchScope::Worktree => session
            .active_group()
            .map(|group| {
                group
                    .tabs
                    .iter()
                    .flat_map(|tab| tab.center.pane_ids())
                    .collect()
            })
            .unwrap_or_default(),
        SearchScope::Workspace => session
            .worktrees
            .iter()
            .flat_map(|group| group.tabs.iter())
            .flat_map(|tab| tab.center.pane_ids())
            .collect(),
        SearchScope::Past => Vec::new(),
    };
    let mut commands = Vec::new();
    for pane_id in pane_ids {
        let Some(pane) = panes.table.get(&pane_id) else {
            continue;
        };
        let pane_instance = pane.instance_id();
        let history = &pane.history;
        let oldest = history.oldest_line_position();
        let len = history.len();
        if !pane.command_capture_available() {
            continue;
        }
        let label = owner(session, pane_id)
            .map(|(group, tab)| {
                let name = pane_display_name(pane.emulator().title(), pane.program());
                source_label(Some(&group.name), &tab.title, &name)
            })
            .unwrap_or_else(|| pane_display_name(pane.emulator().title(), pane.program()));
        for record in pane.command_history() {
            let Some(position) = record.history_position.checked_sub(oldest) else {
                continue;
            };
            let Ok(line_idx) = usize::try_from(position) else {
                continue;
            };
            if line_idx > len {
                continue;
            }
            let anchored_line_idx = (line_idx < len).then_some(line_idx);
            commands.push(SearchCommand {
                pane_id,
                pane_instance,
                run_id: record.run_id,
                line_idx: anchored_line_idx,
                from_tail: anchored_line_idx.map(|idx| len - 1 - idx),
                command: record.command.clone(),
                pane_label: label.clone(),
                captured_at: history
                    .captured_at(line_idx)
                    .unwrap_or_else(std::time::SystemTime::now),
            });
        }
    }
    commands
}

pub(crate) fn command_capture_available(
    scope: SearchScope,
    session: &crate::session::Session,
    panes: &Panes,
) -> bool {
    let pane_ids: Vec<u32> = match scope {
        SearchScope::Pane(id) => vec![id],
        SearchScope::Tab => session
            .active_tab()
            .map(|tab| tab.center.pane_ids())
            .unwrap_or_default(),
        SearchScope::Worktree => session
            .active_group()
            .map(|group| {
                group
                    .tabs
                    .iter()
                    .flat_map(|tab| tab.center.pane_ids())
                    .collect()
            })
            .unwrap_or_default(),
        SearchScope::Workspace => session
            .worktrees
            .iter()
            .flat_map(|group| group.tabs.iter())
            .flat_map(|tab| tab.center.pane_ids())
            .collect(),
        SearchScope::Past => Vec::new(),
    };
    pane_ids.iter().any(|id| {
        panes
            .table
            .get(id)
            .is_some_and(|pane| pane.command_capture_available())
    })
}

/// Pane ids classified as agent CLI panes for the search overlay. This uses
/// the same configurable program predicate as agent activity detection.
pub(crate) fn agent_pane_ids(
    sources: &[(u32, String, HistoryBuffer)],
    panes: &Panes,
    config: &thegn_core::config::Config,
) -> Vec<u32> {
    sources
        .iter()
        .filter_map(|(id, _, _)| {
            panes
                .table
                .get(id)
                .filter(|pane| is_agent_cli(pane.program(), config))
                .map(|_| *id)
        })
        .collect()
}

/// Keep search's definition of an agent CLI aligned with the daemon's pane
/// classification, including configured agent commands and real agent CLIs.
fn is_agent_cli(program: &str, config: &thegn_core::config::Config) -> bool {
    if program.is_empty() || config.tool_command(program).is_some() {
        return false;
    }
    config.activity.is_agent_program(program)
        || config
            .agents
            .iter()
            .any(|agent| crate::pane::agent_program_name(&agent.command, &agent.name) == program)
        || (thegn_core::activity::is_real_agent(program)
            && !crate::pane::is_interactive_shell(program))
}

/// What a search jump did: the line to select and whether it switched worktree group.
pub(crate) struct SearchJump {
    /// The found line as a selection in absolute lines (copymode::Selection).
    pub(crate) highlight: Option<(u32, crate::copymode::Selection)>,
    /// The jump changed the active worktree group.
    pub(crate) switched_group: bool,
}

/// Jump to the matched line: switch tab if needed, scroll the pane so the
/// matched line is visible, and focus the center terminal.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_search_jump(
    m: thegn_core::search::SearchMatch,
    session: &mut crate::session::Session,
    panes: &mut Panes,
    focus: &mut crate::focus::FocusState,
    model: &mut crate::chrome::FrameModel,
    sb: &mut crate::run::SidebarState,
    need_relayout: &mut bool,
) -> SearchJump {
    use crate::focus::Zone;

    if m.command_run.is_some() {
        model.status = "search: command result has no rendered-line anchor".into();
        return SearchJump {
            highlight: None,
            switched_group: false,
        };
    }

    let mut switched = false;
    let mut switched_group = false;
    'outer: for (gi, group) in session.worktrees.iter().enumerate() {
        for (ti, tab) in group.tabs.iter().enumerate() {
            if tab.center.pane_ids().contains(&m.pane_id) {
                if gi != session.active {
                    session.switch_to(gi);
                    switched = true;
                    switched_group = true;
                }
                if gi == session.active {
                    let group = &mut session.worktrees[gi];
                    if group.active_tab != ti {
                        group.active_tab = ti;
                        switched = true;
                    }
                }
                break 'outer;
            }
        }
    }
    if switched {
        crate::handlers::switch::refresh_tab_model(model, session, sb);
        *need_relayout = true;
    }

    focus.zone = Zone::Center;
    if let Some(tab) = session.active_tab_mut() {
        tab.focus_pane(m.pane_id);
    }

    let mut highlight = None;
    match panes.table.get_mut(&m.pane_id) {
        Some(pane) => {
            if let Some((offset, top, rows)) =
                pane.emulator().locate_line_span(&m.line, m.from_tail)
            {
                let (_, cols) = pane.emulator().size();
                highlight = Some((
                    m.pane_id,
                    crate::copymode::Selection {
                        anchor: (top, 0),
                        cursor: (top + rows as i32 - 1, cols.saturating_sub(1)),
                    },
                ));
                pane.scroll_down(usize::MAX / 2);
                pane.scroll_up(offset);
            } else {
                model.status = SEARCH_JUMP_MISSING.into();
            }
        }
        None => model.status = SEARCH_JUMP_MISSING.into(),
    }

    SearchJump {
        highlight,
        switched_group,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::center::CenterTree;
    use crate::session::{GroupKind, Session, Tab, WorktreeGroup};
    use thegn_core::search::{SearchEngine, SearchFilter};

    #[test]
    fn agent_cli_classification_includes_configured_commands_and_excludes_shells() {
        let config: thegn_core::config::Config =
            toml::from_str("[[agents]]\nname = 'custom'\ncommand = 'my-agent --flag'\n")
                .expect("minimal configured agent is valid");

        assert!(is_agent_cli("my-agent", &config));
        assert!(is_agent_cli("claude", &config));
        assert!(!is_agent_cli("bash", &config));
        assert!(!is_agent_cli("", &config));
    }

    fn fixture() -> (Session, Panes) {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = Panes::new(tx);
        panes.insert_test_pane(1);
        panes.insert_test_pane(2);
        panes.insert_test_pane(3);

        let mut group = WorktreeGroup::new("app/feat", GroupKind::Branch, "/wt/app");
        group.tabs = vec![tab("home", 1), tab("review", 2)];
        let mut other = WorktreeGroup::new("app/main", GroupKind::Home, "/wt/main");
        other.tabs = vec![tab("home", 3)];

        let mut session = Session::default();
        session.add_group(group);
        session.add_group(other);
        session.active = 0;
        (session, panes)
    }

    fn tab(title: &str, pane: u32) -> Tab {
        let mut tab = Tab::new(title);
        tab.center = CenterTree::Leaf(pane);
        tab.focused_pane = pane;
        tab
    }

    fn rows(scope: SearchScope, session: &Session, panes: &Panes) -> Vec<(u32, String)> {
        build_search_sources(scope, session, panes, 1)
            .into_iter()
            .map(|(id, label, _)| (id, label))
            .collect()
    }

    #[test]
    fn worktree_scope_names_each_tabs_worktree_tab_and_program() {
        let (session, mut panes) = fixture();
        // The second tab runs something other than a plain shell.
        if let Some(pane) = panes.table.get_mut(&2) {
            pane.feed(b"\x1b]0;claude\x07");
        }
        assert_eq!(
            rows(SearchScope::Worktree, &session, &panes),
            [
                (1, "app/feat · home · shell".to_string()),
                (2, "app/feat · review · claude".to_string()),
            ]
        );
    }

    #[test]
    fn workspace_scope_disambiguates_equal_tab_titles_by_worktree() {
        let (session, panes) = fixture();
        let labels = rows(SearchScope::Workspace, &session, &panes);
        let home: Vec<_> = labels
            .iter()
            .filter(|(_, label)| label.contains("· home ·"))
            .map(|(_, label)| label.to_string())
            .collect();
        assert_eq!(
            home,
            [
                "app/feat · home · shell".to_string(),
                "app/main · home · shell".to_string(),
            ],
            "two tabs share the title `home`; the worktree part must separate them"
        );
    }

    #[test]
    fn pane_and_tab_scopes_still_say_where_the_line_came_from() {
        let (session, panes) = fixture();
        assert_eq!(
            rows(SearchScope::Pane(2), &session, &panes),
            [(2, "app/feat · review · shell".to_string())]
        );
        assert_eq!(
            rows(SearchScope::Tab, &session, &panes),
            [(1, "app/feat · home · shell".to_string())]
        );
    }

    #[test]
    fn pane_scope_names_a_pane_outside_the_active_group() {
        let (session, panes) = fixture();
        // 3 lives in the non-active group: a pane-scoped row still names it.
        assert_eq!(
            rows(SearchScope::Pane(3), &session, &panes),
            [(3, "app/main · home · shell".to_string())]
        );
        // A pane that is no longer live contributes no source at all, so the
        // overlay never shows a row it cannot jump to.
        assert_eq!(rows(SearchScope::Pane(99), &session, &panes), []);
    }

    #[test]
    fn search_sources_follow_rendered_cursor_overwrites() {
        let (session, mut panes) = fixture();
        panes
            .table
            .get_mut(&1)
            .expect("fixture pane")
            .feed(b"ssh\x1b[3Dgit\r\n");

        let sources = build_search_sources(SearchScope::Pane(1), &session, &panes, 1);
        let history = &sources[0].2;
        let lines: Vec<_> = history.iter().collect();
        assert!(lines.iter().any(|line| line.contains("git")), "{lines:?}");
        assert!(!lines.iter().any(|line| line.contains("ssh")), "{lines:?}");

        let source_refs = [(sources[0].0, sources[0].1.as_str(), history)];
        let mut engine = thegn_core::search::SearchEngine::new(SearchScope::Pane(1), 20);
        engine.set_query("git", &source_refs);
        assert!(
            engine
                .matches()
                .iter()
                .any(|item| item.line.contains("git"))
        );
        engine.set_query("ssh", &source_refs);
        assert!(
            !engine
                .matches()
                .iter()
                .any(|item| item.line.contains("ssh"))
        );
    }

    #[test]
    fn fresh_pane_search_jumps_to_newest_duplicate_wrapped_line() {
        let (session, mut panes) = fixture();
        let text = format!("{}needle{}", "x".repeat(77), "z".repeat(20));
        let output = format!("{text}\r\n{text}");
        panes
            .table
            .get_mut(&1)
            .expect("fixture pane")
            .feed(output.as_bytes());

        let sources = build_search_sources(SearchScope::Pane(1), &session, &panes, 1);
        let history = &sources[0].2;
        let lines: Vec<_> = history.iter().collect();
        assert!(lines.iter().any(|line| line == &text), "{lines:?}");

        let source_refs = [(sources[0].0, sources[0].1.as_str(), history)];
        let mut engine = thegn_core::search::SearchEngine::new(SearchScope::Pane(1), 20);
        engine.set_query("needle", &source_refs);
        let hit = engine
            .matches()
            .first()
            .expect("query spans a physical wrap");
        assert_eq!(
            hit.from_tail, 0,
            "the rendered source's newest copy was selected"
        );
        let (_, top, rows) = panes.table[&1]
            .emulator()
            .locate_line_span(&hit.line, hit.from_tail)
            .expect("the rendered line remains on screen");
        assert_eq!(top, 2, "jump selects the newest copy's top row");
        assert_eq!(
            rows, 2,
            "jump selects both physical rows in the wrapped line"
        );
    }

    #[test]
    fn jump_hint_from_rendered_sources_selects_the_ranked_duplicate() {
        // Two adjacent copies of a line with an unterminated prompt on the
        // cursor row. The rendered source holds the prompt too, so each
        // match's `from_tail` must resolve to *its* copy, not the neighbour.
        let (session, mut panes) = fixture();
        let mut bytes = Vec::new();
        for i in 0..40 {
            bytes.extend_from_slice(format!("filler {i}\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"needle\r\nneedle\r\n$ ");
        panes.table.get_mut(&1).expect("fixture pane").feed(&bytes);

        let sources = build_search_sources(SearchScope::Pane(1), &session, &panes, 1);
        let history = &sources[0].2;
        let n = history.len();
        let tails: Vec<usize> = (0..n)
            .filter(|&i| history.get(i) == Some("needle"))
            .map(|i| n - 1 - i)
            .collect();
        assert_eq!(tails.len(), 2, "fixture: two copies");
        let (older_tail, newer_tail) = (tails[0], tails[1]);

        let emulator = panes.table.get(&1).expect("fixture pane").emulator();
        let older = emulator
            .locate_line_span("needle", older_tail)
            .expect("older copy");
        let newer = emulator
            .locate_line_span("needle", newer_tail)
            .expect("newer copy");
        assert_eq!(
            newer.1,
            older.1 + 1,
            "the newer copy is the row below the older one"
        );
    }

    #[test]
    fn source_label_by_scope_table() {
        assert_eq!(source_label(None, "", "bash"), "bash");
        assert_eq!(source_label(None, "dev", "bash"), "dev · bash");
        assert_eq!(
            source_label(Some("repo"), "dev", "bash"),
            "repo · dev · bash"
        );
    }

    #[test]
    fn pane_display_name_strips_controls_and_truncates() {
        let title = format!("title\u{1b}[31m{}", "x".repeat(40));
        let name = pane_display_name(Some(title), "bash");
        assert_eq!(
            name.chars().count(),
            31 + crate::caps::active_glyphs().ellipsis.chars().count()
        );
        assert!(!name.chars().any(char::is_control));
        assert!(name.ends_with(crate::caps::active_glyphs().ellipsis));
    }

    #[test]
    fn pane_display_name_keeps_a_title_that_fits_in_32_chars() {
        for level in [
            thegn_core::termcaps::UnicodeLevel::Full,
            thegn_core::termcaps::UnicodeLevel::Ascii,
        ] {
            crate::caps::test_override::with_unicode(level, || {
                let exact = "y".repeat(SEARCH_LABEL_MAX_CHARS);
                assert_eq!(pane_display_name(Some(exact.clone()), "bash"), exact);
                let over = "y".repeat(SEARCH_LABEL_MAX_CHARS + 1);
                let name = pane_display_name(Some(over), "bash");
                assert!(name.chars().count() <= SEARCH_LABEL_MAX_CHARS);
                assert!(name.ends_with(crate::caps::active_glyphs().ellipsis));
            });
        }
    }

    #[test]
    fn numeric_tab_title_reads_tab_n() {
        assert_eq!(source_label(None, "7", "zsh"), "tab 7 · zsh");
        assert_eq!(source_label(None, "main", "zsh"), "main · zsh");
    }

    #[test]
    fn captured_commands_include_each_run_and_ignore_matching_output() {
        let (session, mut panes) = fixture();
        let pane = panes.table.get_mut(&1).expect("fixture pane exists");
        pane.feed(b"cargo test printed by a tool\r\n");
        pane.feed(b"\x1b]133;A\x07\x1b]133;B\x07cargo test\x1b]133;C\x07");
        pane.feed(b"\r\x1b[2K\x1b]133;A\x07\x1b]133;B\x07cargo test\x1b]133;C\x07");

        let commands = build_command_sources(SearchScope::Pane(1), &session, &panes);
        assert!(command_capture_available(
            SearchScope::Pane(1),
            &session,
            &panes
        ));
        assert_eq!(commands.len(), 2);
        assert!(
            commands
                .iter()
                .all(|command| command.command == "cargo test")
        );
        assert_eq!(
            commands
                .iter()
                .map(|command| command.pane_id)
                .collect::<Vec<_>>(),
            [1, 1]
        );
        assert_ne!(commands[0].run_id, commands[1].run_id);
        let records = panes
            .table
            .get(&1)
            .expect("fixture pane exists")
            .command_history();
        assert_eq!(records[0].history_position, records[1].history_position);
        assert!(commands.iter().all(|command| command.line_idx.is_none()));

        let sources = build_search_sources(SearchScope::Pane(1), &session, &panes, 1);
        let source_refs: Vec<_> = sources
            .iter()
            .map(|(id, label, history)| (*id, label.as_str(), history))
            .collect();
        let mut search = SearchEngine::new(SearchScope::Pane(1), 20);
        search.queue_commands(&commands);
        search.set_filter(SearchFilter::Commands, &[], &source_refs);
        search.set_query("cargo test", &source_refs);
        assert_eq!(search.matches().len(), 2);
        assert!(search.matches().iter().all(|hit| hit.repeat == 1));
        assert_eq!(
            search
                .matches()
                .iter()
                .map(|hit| hit.command_run)
                .collect::<Vec<_>>(),
            [Some(commands[0].run_id), Some(commands[1].run_id)]
        );
    }

    #[test]
    fn completed_command_without_newline_has_an_unresolved_row_anchor() {
        let (session, mut panes) = fixture();
        panes
            .table
            .get_mut(&1)
            .expect("fixture pane exists")
            .feed(b"\x1b]133;B\x07printf x\x1b]133;C\x07");

        let commands = build_command_sources(SearchScope::Pane(1), &session, &panes);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].command, "printf x");
        assert_eq!(commands[0].line_idx, None);

        let sources = build_search_sources(SearchScope::Pane(1), &session, &panes, 1);
        let source_refs: Vec<_> = sources
            .iter()
            .map(|(id, label, history)| (*id, label.as_str(), history))
            .collect();
        let mut search = SearchEngine::new(SearchScope::Pane(1), 20);
        search.queue_commands(&commands);
        search.set_filter(SearchFilter::Commands, &[], &source_refs);
        search.set_query("printf x", &source_refs);
        assert_eq!(search.matches().len(), 1);
        assert_eq!(search.matches()[0].command_run, Some(commands[0].run_id));
    }

    #[test]
    fn command_result_does_not_jump_to_an_exact_output_echo() {
        let (mut session, mut panes) = fixture();
        panes
            .table
            .get_mut(&1)
            .expect("fixture pane exists")
            .feed(b"$ cargo test\r\ncargo test\r\n");
        let mut focus = crate::focus::FocusState::default();
        let mut model = crate::chrome::FrameModel::default();
        let mut sidebar = crate::run::SidebarState::default();
        let mut need_relayout = false;
        let outcome = apply_search_jump(
            thegn_core::search::SearchMatch {
                pane_id: 1,
                pane_instance: 0,
                line_idx: 1,
                line: "cargo test".into(),
                score: 10,
                pane_label: "shell".into(),
                span: Some((0, 10)),
                from_tail: 0,
                captured_at: std::time::UNIX_EPOCH,
                repeat: 1,
                command_run: Some(1),
            },
            &mut session,
            &mut panes,
            &mut focus,
            &mut model,
            &mut sidebar,
            &mut need_relayout,
        );

        assert!(outcome.highlight.is_none());
        assert!(!outcome.switched_group);
        assert_eq!(
            model.status,
            "search: command result has no rendered-line anchor"
        );
        assert!(!need_relayout);
    }

    #[test]
    fn commands_report_missing_integration_for_the_scope() {
        let (session, panes) = fixture();
        assert!(!command_capture_available(
            SearchScope::Pane(1),
            &session,
            &panes
        ));
        assert!(build_command_sources(SearchScope::Pane(1), &session, &panes).is_empty());
    }
}
