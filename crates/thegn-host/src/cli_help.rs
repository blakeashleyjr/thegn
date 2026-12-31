//! Grouped top-level `--help` for the thegn CLI.
//!
//! clap 4.x cannot group subcommands under headings (clap-rs/clap#1553), so
//! the top-level help installs a custom `help_template` whose commands block
//! is rendered here at runtime from the **live** `clap::Command` tree: names
//! and about-strings come from clap (they cannot drift from the definitions),
//! only the grouping below is ours — and a unit test fails when a visible
//! command is missing from it (or listed twice), so "add a command, forget
//! the group" is a CI failure, not a silent omission.

/// Command-name → help-group table. Hidden commands are never rendered and
/// must NOT be listed here. The built-in `help` subcommand is deliberately
/// omitted from the rendering (it is visible to clap but noise here); the
/// drift test accounts for it.
pub const GROUPS: &[(&str, &[&str])] = &[
    (
        "Projects & worktrees",
        &[
            "wt",
            "info",
            "repo",
            "program",
            "open",
            "map",
            "land",
            "integrate",
            "merge",
            "release",
            "search",
            "scrub",
            "stop",
        ],
    ),
    (
        "Forge",
        &[
            "pr",
            "issue",
            "dispatch",
            "supervise",
            "kaneo",
            "ci",
            "autopilot",
        ],
    ),
    (
        "Environments",
        &[
            "env",
            "zone",
            "host",
            "builder",
            "placement",
            "fleet",
            "job",
            "sandbox",
            "debug",
            "browser",
            "mcp",
            "plugin",
        ],
    ),
    (
        "Session",
        &[
            "notify",
            "automations",
            "lead",
            "inbox",
            "logs",
            "share",
            "forward",
            "sandbox-argv",
            "events",
            "views",
        ],
    ),
    (
        "Control plane",
        &[
            "serve", "session", "attach", "pair", "api", "proxy", "agent", "worker",
        ],
    ),
    (
        "Meta",
        &[
            "instance",
            "voice",
            "config",
            "secret",
            "creds",
            "keys",
            "theme",
            "skills",
            "doctor",
            "usage",
            "db",
            "setup",
            "completions",
        ],
    ),
];

/// Render the grouped Commands block from the live clap command tree.
fn grouped_commands(cmd: &clap::Command) -> String {
    use std::fmt::Write;
    let about = |name: &str| -> Option<String> {
        cmd.get_subcommands()
            .find(|c| !c.is_hide_set() && c.get_name() == name)
            .map(|c| {
                c.get_about()
                    .map(|s| s.to_string())
                    .unwrap_or_default()
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_string()
            })
    };
    let width = GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|n| n.len())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for (heading, names) in GROUPS {
        let mut body = String::new();
        for name in *names {
            if let Some(a) = about(name) {
                let _ = writeln!(body, "  {name:<width$}  {a}"); // best-effort: String formatting cannot fail
            }
        }
        if !body.is_empty() {
            let _ = writeln!(out, "{heading}:"); // best-effort: String formatting cannot fail
            out.push_str(&body);
            out.push('\n');
        }
    }
    out.truncate(out.trim_end().len());
    out
}

/// Install the grouped help template on the TOP-LEVEL command only
/// (`help_template` does not propagate; subcommand help keeps clap's default
/// rendering). `{options}` renders the flag list without a heading, so the
/// template carries the literal `Options:` line; `{subcommands}`/`{all-args}`
/// are deliberately absent — the grouped block replaces the flat list.
pub fn attach(cmd: clap::Command) -> clap::Command {
    let mut built = cmd;
    built.build();
    let block = grouped_commands(&built);
    built.help_template(format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{block}\n\nOptions:\n{{options}}{{after-help}}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn built() -> clap::Command {
        let mut cmd = crate::Cli::command();
        cmd.build();
        cmd
    }

    /// Every visible top-level command appears in exactly one group, and every
    /// grouped name exists as a visible command — adding a Command variant
    /// without grouping it (or hiding it) fails here.
    #[test]
    fn groups_cover_visible_commands_exactly() {
        let cmd = built();
        let visible: std::collections::BTreeSet<String> = cmd
            .get_subcommands()
            .filter(|c| !c.is_hide_set())
            .map(|c| c.get_name().to_string())
            // The built-in `help` subcommand is rendered by clap, not us.
            .filter(|n| n != "help")
            .collect();
        let mut grouped = std::collections::BTreeSet::new();
        for (heading, names) in GROUPS {
            for name in *names {
                assert!(
                    grouped.insert(name.to_string()),
                    "'{name}' listed twice in GROUPS (under {heading})"
                );
            }
        }
        assert_eq!(
            grouped, visible,
            "GROUPS and the visible command set must match exactly \
             (left = grouped, right = visible)"
        );
    }

    /// The grouped block is spliced into clap's `help_template`, which
    /// substitutes `{name}`, `{bin}`, `{usage}` … anywhere in it and drops
    /// text after an unclosed `{`; clap has no escape for a literal brace. An
    /// about-string with a brace would therefore render wrongly.
    #[test]
    fn grouped_about_lines_contain_no_template_braces() {
        let block = grouped_commands(&built());
        let offending: Vec<&str> = block
            .lines()
            .filter(|line| line.contains('{') || line.contains('}'))
            .collect();
        assert!(
            offending.is_empty(),
            "top-level about-strings must not contain braces (clap's help \
             template would interpret them): {offending:?}"
        );
    }

    #[test]
    fn grouped_help_renders_headings_not_hidden_commands() {
        let mut cmd = attach(crate::Cli::command());
        let help = cmd.render_long_help().to_string();
        for (heading, _) in GROUPS {
            assert!(
                help.contains(&format!("{heading}:")),
                "help must contain the '{heading}:' heading\n{help}"
            );
        }
        // Hidden/legacy spellings never render as command rows.
        for legacy in ["\n  list ", "\n  repos ", "\n  recent ", "\n  bridge "] {
            assert!(
                !help.contains(legacy),
                "hidden command leaked into help: {legacy:?}\n{help}"
            );
        }
    }
}

#[cfg(test)]
mod doc_drift {
    use clap::CommandFactory;

    /// docs/cli.md is the public CLI contract (also compiled into the MCP resource).
    const CLI_DOC: &str = include_str!("../../../docs/cli.md");
    /// The in-app CLI help page is a second public command inventory.
    const HELP_DOC: &str = include_str!("../../../docs/help/cli.md");
    /// Debugger setup has its own in-app help page.
    const DEBUGGING_DOC: &str = include_str!("../../../docs/help/debugging.md");

    /// True when `doc` names `verb` as a command token: the verb is immediately
    /// preceded by a backtick or by `thegn ` and is not followed by an
    /// identifier character, `-` or `_` (so `sandbox` is not satisfied by
    /// `sandbox-argv`, nor `host` by `hosts`).
    fn documented(doc: &str, verb: &str) -> bool {
        doc.match_indices(verb).any(|(start, _)| {
            let bytes = doc.as_bytes();
            let backticked = start > 0 && bytes[start - 1] == b'`';
            let thegn_prefixed = start >= 6 && bytes.get(start - 6..start) == Some(&b"thegn "[..]);
            let end = start + verb.len();
            let followed_by_identifier = doc[end..]
                .chars()
                .next()
                .is_some_and(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_'));
            (backticked || thegn_prefixed) && !followed_by_identifier
        })
    }

    fn visible_top_level_verbs() -> Vec<String> {
        let mut cmd = crate::Cli::command();
        cmd.build();
        cmd.get_subcommands()
            .filter(|subcommand| !subcommand.is_hide_set() && subcommand.get_name() != "help")
            .map(|subcommand| subcommand.get_name().to_string())
            .collect()
    }

    fn visible_children(cmd: &clap::Command, parent: &str) -> std::collections::BTreeSet<String> {
        cmd.get_subcommands()
            .find(|subcommand| subcommand.get_name() == parent)
            .unwrap_or_else(|| panic!("missing top-level command `{parent}`"))
            .get_subcommands()
            .filter(|subcommand| !subcommand.is_hide_set() && subcommand.get_name() != "help")
            .map(|subcommand| subcommand.get_name().to_string())
            .collect()
    }

    #[test]
    fn documented_matches_backticked_and_thegn_prefixed_tokens() {
        assert!(documented("| `wt list` |", "wt"));
        assert!(documented("thegn host list", "host"));
        assert!(!documented("`sandbox-argv`", "sandbox"));
        assert!(!documented("hosts", "host"));
        assert!(!documented("`dbx`", "db"));
    }

    #[test]
    fn managed_installer_cache_limitations_are_documented() {
        assert!(HELP_DOC.contains("fresh private home and empty npm/Cargo caches"));
        assert!(HELP_DOC.contains(
            "A registry-backed install\ntherefore fails in contained mode even when the package is cached on the host.\nFor `thegn mcp install`, use `--unsafe-host-install`"
        ));
        assert!(HELP_DOC.contains("thegn debug\nsetup` has no unsafe-install option"));
        assert!(DEBUGGING_DOC.contains("no seeded registry cache"));
        assert!(DEBUGGING_DOC.contains(
            "so a fresh setup cannot fetch\nBugStalker from crates.io. Install `bs` separately and use `path`, `run`, or\n`attach` to resolve it from PATH instead."
        ));
        assert!(DEBUGGING_DOC.contains("debug setup` has no unsafe-host-install option"));
    }

    #[test]
    fn every_visible_top_level_verb_is_documented_in_both_cli_pages() {
        for (path, doc) in [("docs/cli.md", CLI_DOC), ("docs/help/cli.md", HELP_DOC)] {
            let missing: Vec<String> = visible_top_level_verbs()
                .into_iter()
                .filter(|verb| !documented(doc, verb))
                .collect();
            assert!(
                missing.is_empty(),
                "{path} does not mention these top-level verbs: {missing:?}; add them to the Grammar table"
            );
        }
    }

    #[test]
    fn audited_subcommand_inventories_match_clap_and_both_grammar_tables() {
        let cmd = {
            let mut cmd = crate::Cli::command();
            cmd.build();
            cmd
        };
        let expected: [(&str, &[&str]); 6] = [
            (
                "wt",
                &[
                    "claim", "clean", "diff", "disk", "folder", "list", "new", "prune", "reopen",
                    "rm",
                ],
            ),
            (
                "env",
                &[
                    "adopt",
                    "clear",
                    "create",
                    "deprovision",
                    "disown",
                    "down",
                    "forward",
                    "image-bake",
                    "list",
                    "pool-fill",
                    "provision",
                    "pull",
                    "reap",
                    "restore",
                    "rm",
                    "set",
                    "show",
                    "snapshot",
                    "snapshots",
                    "status",
                    "sync-retry",
                    "test",
                    "up",
                ],
            ),
            (
                "session",
                &[
                    "attach", "close", "fork", "leases", "list", "move", "open", "record",
                    "search", "send", "snapshot", "split", "wait",
                ],
            ),
            ("api", &["call", "coverage", "list", "schema"]),
            ("agent", &["backends", "list", "result", "run", "sessions"]),
            ("builder", &["admit", "list", "status"]),
        ];
        for (parent, children) in expected {
            let expected_children: std::collections::BTreeSet<String> =
                children.iter().map(|child| (*child).to_string()).collect();
            assert_eq!(
                visible_children(&cmd, parent),
                expected_children,
                "visible `{parent}` subcommands changed; update both CLI grammar tables"
            );
        }

        let grammar_forms = [
            "wt list\\|new\\|rm\\|folder\\|reopen\\|prune\\|diff\\|disk\\|clean",
            "env list\\|show\\|status\\|set\\|clear\\|up\\|down\\|forward\\|provision\\|deprovision\\|snapshot\\|snapshots\\|restore\\|image-bake\\|create\\|rm\\|test\\|pull\\|reap\\|adopt\\|disown\\|sync-retry\\|pool-fill",
            "session move\\|list\\|search\\|open\\|fork\\|close\\|send\\|snapshot\\|attach\\|wait\\|split\\|record\\|leases",
            "api list\\|coverage\\|schema\\|call",
            "agent list\\|backends\\|sessions\\|run\\|result",
            "builder status\\|list\\|admit",
        ];
        for (path, doc) in [("docs/cli.md", CLI_DOC), ("docs/help/cli.md", HELP_DOC)] {
            for form in grammar_forms {
                assert!(
                    doc.contains(form),
                    "{path} grammar table is missing or changed `{form}`"
                );
            }
            for form in [
                "wt folder <worktree> (<name>",
                "autopilot status [--repo PATH] [--json]",
                "usage [--json] [--tokens]",
                "api call <cap>",
                "JSON object",
                "provide exactly\none target: positional `SESSION` or `--session SESSION`",
                "`session list --live`",
                "`session record <session>` starts recording",
                "requires `--wait`",
                "worktree's environment pin",
            ] {
                assert!(
                    doc.contains(form),
                    "{path} is missing audited form `{form}`"
                );
            }
        }

        assert!(
            crate::Cli::command()
                .try_get_matches_from(["thegn", "session", "snapshot"])
                .is_err(),
            "session snapshot requires one selector"
        );
        assert!(
            crate::Cli::command()
                .try_get_matches_from(["thegn", "session", "snapshot", "SESSION"])
                .is_ok()
        );
        assert!(
            crate::Cli::command()
                .try_get_matches_from(["thegn", "session", "snapshot", "--session", "SESSION",])
                .is_ok()
        );
        assert!(
            crate::Cli::command()
                .try_get_matches_from([
                    "thegn",
                    "agent",
                    "run",
                    "--agent",
                    "codex",
                    "--worktree",
                    "/tmp/worktree",
                    "--prompt",
                    "task",
                    "--timeout",
                    "10",
                ])
                .is_err(),
            "an explicit agent-run timeout requires --wait"
        );
        assert!(
            crate::Cli::command()
                .try_get_matches_from([
                    "thegn",
                    "agent",
                    "run",
                    "--agent",
                    "codex",
                    "--worktree",
                    "/tmp/worktree",
                    "--prompt",
                    "task",
                    "--wait",
                    "--timeout",
                    "10",
                ])
                .is_ok()
        );
    }

    /// Split a command as a shell would, for the quoting the docs use: words
    /// separated by whitespace, with single- or double-quoted parts.
    fn shell_words(command: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut word: Option<String> = None;
        let mut quote = None;
        for ch in command.chars() {
            match quote {
                Some(open) if ch == open => quote = None,
                Some(_) => word.get_or_insert_default().push(ch),
                None if matches!(ch, '\'' | '"') => {
                    quote = Some(ch);
                    word.get_or_insert_default();
                }
                None if ch.is_whitespace() => words.extend(word.take()),
                None => word.get_or_insert_default().push(ch),
            }
        }
        assert!(quote.is_none(), "unclosed quote in `{command}`");
        words.extend(word);
        words
    }

    /// Every full `thegn … api call <id> …` command in `text`: inline code
    /// spans (which may wrap) and lines of fenced blocks. Bare mentions and the
    /// `<cap>` grammar form are not examples.
    fn api_call_examples(text: &str) -> Vec<String> {
        let mut commands = Vec::new();
        let mut inline = String::new();
        let mut fenced = false;
        let joined = text.replace("\\\n", " ");
        for line in joined.lines() {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
            } else if fenced {
                commands.push(line.trim().trim_start_matches("$ ").to_string());
            } else {
                inline.push_str(line);
                inline.push('\n');
            }
        }
        // A span never crosses a blank line, so an unbalanced backtick can only
        // affect its own paragraph.
        for paragraph in inline.split("\n\n") {
            commands.extend(paragraph.split('`').skip(1).step_by(2).map(str::to_string));
        }
        commands.retain(|command| {
            command.starts_with("thegn ")
                && command
                    .split_whitespace()
                    .skip_while(|word| *word != "api")
                    .nth(2)
                    .is_some_and(|cap| cap != "<cap>")
                && command.contains("api call")
        });
        commands
    }

    fn markdown_files(dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read a docs directory") {
            let path = entry.expect("read a docs entry").path();
            if path.is_dir() {
                markdown_files(&path, found);
            } else if path.extension().is_some_and(|ext| ext == "md") {
                found.push(path);
            }
        }
    }

    #[test]
    fn api_call_examples_are_found_inline_wrapped_and_fenced() {
        let text = "Run `thegn api call a.b --params\n'{\"k\": \"v w\"}'` or `thegn api call`,\n\
                    or `thegn api call <cap> [--json]`.\n\n```sh\n$ thegn api call c.d \\\n  --json\n```\n";
        let words: Vec<_> = api_call_examples(text)
            .iter()
            .map(|command| shell_words(command))
            .collect();
        assert_eq!(
            words,
            [
                vec!["thegn", "api", "call", "c.d", "--json"],
                vec!["thegn", "api", "call", "a.b", "--params", r#"{"k": "v w"}"#],
            ]
        );
    }

    #[test]
    fn every_documented_api_call_example_parses() {
        let docs = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
        let mut files = Vec::new();
        markdown_files(&docs, &mut files);
        let mut with_params = 0;
        let mut refused = Vec::new();
        for file in files {
            let text = std::fs::read_to_string(&file).expect("read a docs page");
            for example in api_call_examples(&text) {
                let words = shell_words(&example);
                with_params += usize::from(words.iter().any(|word| word == "--params"));
                // `--help` comes back as an error that prints to stdout.
                if let Err(error) = crate::Cli::command().try_get_matches_from(&words)
                    && error.use_stderr()
                {
                    refused.push(format!("{}: `{example}`\n{error}", file.display()));
                }
            }
        }
        assert!(refused.is_empty(), "{}", refused.join("\n"));
        // issues.list, approvals.resolve, merge.drain and automations.put.
        assert!(with_params >= 4, "the scan found only {with_params}");
    }

    #[test]
    fn api_call_help_has_working_examples_and_exit_codes() {
        let mut cmd = crate::Cli::command();
        cmd.build();
        let help = cmd
            .find_subcommand_mut("api")
            .and_then(|api| api.find_subcommand_mut("call"))
            .expect("`api call` exists")
            .render_long_help()
            .to_string();
        for text in [
            "Exit codes:\n  0 ",
            "\n  1 ",
            "\n  2 ",
            "`thegn api schema`",
            "`error`, `code`",
            "Reuse a key only to retry",
        ] {
            assert!(help.contains(text), "help is missing {text:?}\n{help}");
        }

        let mut methods = Vec::new();
        for line in help.lines().map(str::trim) {
            if !line.starts_with("thegn api call ") {
                continue;
            }
            let words = shell_words(line);
            let matches = crate::Cli::command()
                .try_get_matches_from(&words)
                .unwrap_or_else(|error| panic!("`{line}`: {error}"));
            let (_, api) = matches.subcommand().expect("api");
            let (_, call) = api.subcommand().expect("call");
            let params = call.get_one::<String>("params").expect("--params");
            let params = serde_json::from_str(params).expect("example params are JSON");
            let cap = call.get_one::<String>("cap").expect("a capability id");
            let (method, _, _) = thegn_svc::control::routes::build_call(cap, params)
                .unwrap_or_else(|error| panic!("`{line}`: {error}"));
            methods.push(method);
        }
        assert_eq!(methods, ["GET", "POST"], "one read and one write example");
    }

    #[test]
    fn hidden_legacy_verbs_are_not_required_in_cli_md() {
        let mut cmd = crate::Cli::command();
        cmd.build();
        let hidden: Vec<String> = cmd
            .get_subcommands()
            .filter(|subcommand| subcommand.is_hide_set())
            .map(|subcommand| subcommand.get_name().to_string())
            .collect();
        let visible = visible_top_level_verbs();
        assert!(!hidden.is_empty());
        assert!(hidden.iter().any(|name| name == "daemon"));
        assert!(hidden.iter().any(|name| name == "repos"));
        assert!(hidden.iter().all(|name| !visible.contains(name)));
    }

    #[test]
    fn remote_offload_verbs_are_listed_in_cli_md() {
        // Remote offload is stable (THE-2633): the rows exist and carry no dev tag.
        for verb in ["host", "placement", "fleet"] {
            let token = format!("`{verb}`");
            let row = CLI_DOC
                .lines()
                .find(|line| line.contains(token.as_str()))
                .unwrap_or_else(|| panic!("Grammar table has no row for `{verb}`"));
            assert!(
                !row.contains("(dev)"),
                "Grammar table row for `{verb}` must not tag it dev-only: {row}"
            );
        }
    }
}
