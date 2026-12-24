//! Coverage ratchet for public CLI roots and aliases to existing host actions.
//!
//! Clap remains the source of truth for nested verbs, arguments and cfg-gated
//! options. This first inventory slice classifies every visible root and
//! proves that the worktree verbs with existing typed flows are searchable.

/// Current disposition for every public root. Entries name the owning UI
/// parity issue; adding a public Clap command without classifying it fails the
/// inventory test below.
#[cfg(test)]
const ROOT_COVERAGE: &[(&str, &str)] = &[
    ("wt", "THE-2525; wt new/rm mapped"),
    ("info", "THE-2525"),
    ("repo", "THE-2509 / THE-2525"),
    ("program", "THE-2525"),
    ("open", "THE-2509 / THE-2525"),
    ("map", "THE-2525"),
    ("land", "THE-2510 / THE-2525"),
    ("integrate", "THE-2510 / THE-2525"),
    ("merge", "THE-2510 / THE-2525"),
    ("release", "THE-2525"),
    ("search", "THE-2525"),
    ("pr", "THE-2514"),
    ("issue", "THE-2525"),
    ("dispatch", "THE-2525"),
    ("stop", "THE-2975"),
    ("scrub", "THE-2976"),
    ("supervise", "THE-2525"),
    ("kaneo", "THE-2525"),
    ("ci", "THE-2525"),
    ("autopilot", "THE-2525"),
    ("builder", "THE-2756"),
    ("env", "THE-2507 / THE-2525"),
    ("zone", "THE-2525"),
    ("host", "THE-2525"),
    ("placement", "THE-2525"),
    ("fleet", "THE-2525"),
    ("job", "THE-2525"),
    ("sandbox", "THE-2507"),
    ("debug", "THE-2525"),
    ("browser", "THE-2764-S1"),
    ("mcp", "THE-2525"),
    ("plugin", "THE-2520 / THE-2525"),
    ("notify", "THE-2511"),
    ("automations", "THE-2525"),
    ("lead", "THE-2525"),
    ("inbox", "THE-2525"),
    ("logs", "THE-2536"),
    ("share", "THE-2518"),
    ("forward", "THE-2518"),
    ("sandbox-argv", "internal: provider invocation diagnostic"),
    ("events", "internal: event stream transport"),
    (
        "views",
        "internal: view-topic inspection for the native client",
    ),
    ("serve", "THE-2524 Connections"),
    ("session", "THE-2524 Connections"),
    ("attach", "THE-2524 Connections"),
    ("pair", "THE-2524 Connections"),
    ("api", "internal: capability catalog client"),
    ("proxy", "THE-2525"),
    ("agent", "THE-2525"),
    ("voice", "THE-2519"),
    ("config", "THE-2525"),
    ("secret", "THE-2525"),
    ("creds", "THE-2525"),
    ("keys", "THE-2536"),
    ("theme", "THE-2525"),
    ("skills", "THE-2525"),
    ("doctor", "THE-2536"),
    ("usage", "THE-2525"),
    ("worker", "THE-2878"),
    ("db", "internal: state maintenance"),
    ("setup", "THE-2512 / THE-2525"),
    ("completions", "shell integration: completion setup"),
    ("instance", "THE-2525"),
];

#[cfg(test)]
mod tests {
    use super::ROOT_COVERAGE;
    use clap::CommandFactory;
    use std::collections::BTreeSet;

    #[test]
    fn every_public_cli_root_is_classified_for_ui_follow_up() {
        let command = crate::Cli::command();
        let visible: BTreeSet<_> = command
            .get_subcommands()
            .filter(|command| !command.is_hide_set())
            .map(|command| command.get_name())
            .filter(|name| *name != "help")
            .collect();
        let covered: BTreeSet<_> = ROOT_COVERAGE.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            covered, visible,
            "classify new public commands and remove stale entries in ROOT_COVERAGE"
        );
        assert_eq!(
            covered.len(),
            ROOT_COVERAGE.len(),
            "duplicate root inventory entry"
        );
        assert!(
            ROOT_COVERAGE
                .iter()
                .all(|(_, disposition)| !disposition.is_empty())
        );
    }

    #[test]
    fn worktree_cli_task_names_search_to_existing_typed_actions() {
        let config = thegn_core::config::Config::default();
        let items = crate::palette::build_command_palette_items(&config);
        for (query, action) in [
            ("wt new", "new-worktree"),
            ("wt new --from-issue", "branch-from-issue"),
            ("wt rm", "close-worktree"),
        ] {
            let mut session = crate::search_everywhere::PaletteSession::new(items.clone());
            for ch in query.chars() {
                session.push_char(ch);
            }
            assert_eq!(
                session.selected_key().as_deref(),
                Some(action),
                "keyboard palette selection for CLI task {query:?}"
            );
            assert!(
                crate::keymap::Action::from_key(action).is_some(),
                "CLI alias must dispatch through the typed action registry"
            );
        }
    }
}
