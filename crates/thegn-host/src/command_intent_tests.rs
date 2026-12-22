//! Parser-only fixtures: no handler, configuration loader or action is invoked.
use super::*;
use clap::Parser;

fn parse(args: &[&str]) -> crate::Cli {
    crate::Cli::try_parse_from(std::iter::once("thegn").chain(args.iter().copied()))
        .unwrap_or_else(|error| panic!("argv {args:?}: {error}"))
}

/// Run a parser fixture on a larger stack: a debug build keeps every parsed
/// `Cli` and `Config` of a long fixture in one frame, which outgrows the
/// default 2 MiB test-thread stack.
fn on_big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .name("command-intent-fixture".into())
        .stack_size(16 << 20)
        .spawn(move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
            f()
        })
        .expect("spawn fixture thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

#[test]
fn worktree_isolation_args_do_not_consume_the_global_config_profile() {
    let cli = parse(&["sandbox", "profile", "set", "sealed"]);
    assert_eq!(cli.profile, None);
    let cli = parse(&["wt", "new", "x", "--isolation", "sealed"]);
    assert_eq!(cli.profile, None);
    let cli = parse(&["--profile", "work", "wt", "new", "x"]);
    assert_eq!(cli.profile.as_deref(), Some("work"));
}

#[test]
fn instance_commands_are_static_and_exec_preserves_literal_argv() {
    let env = parse(&["instance", "env", "stable", "--json", "--unset"]);
    assert!(matches!(
        classify(env.command.as_ref()),
        CommandIntent::Static(StaticIntent::Instance(_))
    ));

    let literal = "argument; $(must-not-run)";
    let exec = parse(&["instance", "exec", "stable", "--", literal]);
    let Some(Command::Instance {
        action: cmd::instance::Action::Exec { command, .. },
    }) = exec.command
    else {
        panic!("instance exec must parse as an instance command");
    };
    assert_eq!(command, [std::ffi::OsString::from(literal)]);
}

#[test]
fn stop_dry_run_parses_project_and_worktree_targets() {
    assert!(matches!(
        parse(&["stop", "--project", "alpha", "--dry-run", "--json"]).command,
        Some(Command::Stop { .. })
    ));
    assert!(matches!(
        parse(&["stop", "--worktree", "/projects/alpha/wt", "--dry-run"]).command,
        Some(Command::Stop { .. })
    ));
}

#[test]
fn issue_handoff_is_static_and_does_not_need_configured_state() {
    let command = parse(&["issue", "handoff", "THE-3117"]);
    assert!(matches!(
        classify(command.command.as_ref()),
        CommandIntent::Static(StaticIntent::IssueHandoff("THE-3117"))
    ));
}

#[test]
fn every_configured_top_level_variant_parses_without_static_authority() {
    on_big_stack(|| {
        macro_rules! case {
            ($pattern:pat, [$($arg:literal),*]) => {{
                let cli = parse(&[$($arg),*]);
                assert!(matches!(cli.command.as_ref(), Some($pattern)));
                assert_eq!(classify(cli.command.as_ref()), CommandIntent::Configured);
            }};
        }
        case!(Command::Pr { .. }, ["pr", "status"]);
        case!(Command::Voice { .. }, ["voice", "status"]);
        case!(
            Command::Worker { .. },
            ["worker", "status", "--json", "fixture"]
        );
        case!(Command::Issue { .. }, ["issue", "list"]);
        case!(Command::Kaneo { .. }, ["kaneo", "status"]);
        case!(Command::Dispatch { .. }, ["dispatch", "list"]);
        case!(Command::Autopilot { .. }, ["autopilot", "status"]);
        case!(Command::Builder { .. }, ["builder", "list"]);
        case!(Command::Ci { .. }, ["ci", "runs"]);
        case!(Command::Search(..), ["search", "fixture"]);
        case!(Command::Scrub(..), ["scrub", "--check"]);
        case!(Command::Theme { .. }, ["theme", "list"]);
        case!(Command::Share { .. }, ["share", "list"]);
        case!(Command::Forward { .. }, ["forward", "list"]);
        assert_eq!(
            classify(parse(&["wt", "list"]).command.as_ref()),
            CommandIntent::StateReadOnly
        );
        case!(Command::Repo { .. }, ["repo", "list"]);
        case!(
            Command::Open {
                no_launch: true,
                ..
            },
            ["open", "fixture", "--no-launch"]
        );
        case!(Command::Diff { .. }, ["diff"]);
        assert_eq!(
            classify(parse(&["list"]).command.as_ref()),
            CommandIntent::StateReadOnly
        );
        case!(Command::Map { .. }, ["map"]);
        case!(
            Command::Integrate {
                args: cmd::integrate::IntegrateArgs { dry_run: true, .. }
            },
            ["integrate", "--dry-run"]
        );
        case!(Command::Land { .. }, ["land"]);
        case!(Command::Merge { .. }, ["merge", "list"]);
        case!(Command::Disk { .. }, ["disk"]);
        case!(Command::Db { .. }, ["db", "vacuum", "--dry-run"]);
        case!(Command::Clean { .. }, ["clean"]);
        case!(Command::Repos { .. }, ["repos"]);
        case!(Command::Recent { .. }, ["recent"]);
        case!(Command::RepoTrust { .. }, ["repo-trust"]);
        case!(Command::Secret { .. }, ["secret", "list"]);
        case!(Command::Proxy { .. }, ["proxy", "status"]);
        case!(Command::Env { .. }, ["env", "list"]);
        case!(Command::Zone { .. }, ["zone", "list"]);
        case!(Command::Project { .. }, ["program", "list"]);
        case!(Command::Placement { .. }, ["placement", "list"]);
        case!(Command::Fleet { .. }, ["fleet", "list"]);
        case!(Command::Job { .. }, ["job", "run", "cargo-build"]);
        assert_eq!(
            classify(parse(&["info"]).command.as_ref()),
            CommandIntent::StateReadOnly
        );
        case!(Command::Mcp { .. }, ["mcp", "list"]);
        assert_eq!(
            classify(
                parse(&["mcp", "serve", "--scopes", "read"])
                    .command
                    .as_ref()
            ),
            CommandIntent::Configured,
            "without configuration, the flag alone cannot establish the effective ceiling"
        );
        assert_eq!(
            classify(
                parse(&["mcp", "serve", "--scopes", "read,write"])
                    .command
                    .as_ref()
            ),
            CommandIntent::Configured
        );
        case!(Command::Agent { .. }, ["agent", "list"]);
        case!(Command::Skills { .. }, ["skills", "list"]);
        case!(Command::Plugin { .. }, ["plugin", "list"]);
        case!(Command::SandboxArgv { .. }, ["sandbox-argv"]);
        case!(Command::Sandbox { .. }, ["sandbox", "gc"]);
        case!(Command::Keys { .. }, ["keys", "list"]);
        case!(Command::Setup, ["setup"]);
        case!(Command::Serve { .. }, ["serve"]);
        case!(Command::Session { .. }, ["session", "list"]);
        case!(Command::Events { .. }, ["events", "tail"]);
        case!(Command::Views { .. }, ["views", "tail"]);
        case!(Command::Attach { .. }, ["attach"]);
        case!(Command::Pair { .. }, ["pair", "list"]);
        case!(Command::Daemon { .. }, ["daemon"]);
        case!(Command::Host { .. }, ["host", "status", "fixture"]);
        // `debug` installs a toolchain and execs a managed binary: executing, so
        // it must be admitted like any other launch.
        case!(Command::Debug { .. }, ["debug", "path"]);
        case!(Command::SpriteProxy { .. }, ["sprite-proxy"]);
        case!(Command::VpsSsh { .. }, ["vps-ssh", "fixture"]);
        case!(Command::Machine0Ssh { .. }, ["machine0-ssh", "fixture"]);
        case!(Command::SpriteExec { .. }, ["sprite-exec", "fixture"]);
        case!(Command::VercelExec { .. }, ["vercel-exec", "fixture"]);
        case!(Command::Project { .. }, ["project", "list"]);
        assert_eq!(
            classify(parse(&[]).command.as_ref()),
            CommandIntent::Configured
        );
    });
}

#[test]
fn creds_verbs_are_source_inspection() {
    for args in [
        &["creds"][..],
        &["creds", "list"],
        &["creds", "show", "github-app"],
        &["creds", "audit", "--since", "1d"],
    ] {
        assert_eq!(
            classify(parse(args).command.as_ref()),
            CommandIntent::SourceInspection
        );
    }
}

#[test]
fn mcp_serve_default_scope_is_read_only() {
    // Config::default() is large; debug builds overflow the test stack.
    on_big_stack(|| {
        let cfg = thegn_core::config::Config::default();
        assert_eq!(
            classify_with_config(parse(&["mcp", "serve"]).command.as_ref(), &cfg, "default"),
            CommandIntent::StateReadOnly
        );
    });
}

#[test]
fn mcp_serve_scope_respects_global_ceiling() {
    on_big_stack(|| {
        let mut read_ceiling = thegn_core::config::Config::default();
        read_ceiling.mcp.serve.scopes = Some(vec!["read".to_string()]);
        assert_eq!(
            classify_with_config(
                parse(&["mcp", "serve", "--scopes", "read,write"])
                    .command
                    .as_ref(),
                &read_ceiling,
                "default",
            ),
            CommandIntent::StateReadOnly
        );
        let cfg = thegn_core::config::Config::default();
        assert_eq!(
            classify_with_config(
                parse(&["mcp", "serve", "--scopes", "read,write"])
                    .command
                    .as_ref(),
                &cfg,
                "default",
            ),
            CommandIntent::Configured
        );
    });
}

#[test]
fn mcp_serve_scope_respects_profile_ceiling() {
    // Config::default() is large; debug builds overflow the test stack.
    on_big_stack(|| {
        let mut profile_ceiling = thegn_core::config::Config::default();
        let mut profile = thegn_core::config::ProfileConfig::default();
        profile.mcp_serve.scopes = Some(vec!["read".to_string()]);
        profile_ceiling
            .profiles
            .insert("reader".to_string(), profile);
        assert_eq!(
            classify_with_config(
                parse(&["mcp", "serve", "--scopes", "read,write"])
                    .command
                    .as_ref(),
                &profile_ceiling,
                "reader",
            ),
            CommandIntent::StateReadOnly
        );
    });
}

#[test]
fn mcp_serve_read_flag_narrows_write_ceiling() {
    // Config::default() is large; debug builds overflow the test stack.
    on_big_stack(|| {
        let mut write_ceiling = thegn_core::config::Config::default();
        write_ceiling.mcp.serve.scopes = Some(vec!["read".to_string(), "write".to_string()]);
        assert_eq!(
            classify_with_config(
                parse(&["mcp", "serve", "--scopes", "read"])
                    .command
                    .as_ref(),
                &write_ceiling,
                "default",
            ),
            CommandIntent::StateReadOnly,
            "the effective grant is read-only after the flag narrows the configured ceiling"
        );
    });
}

#[test]
fn mcp_serve_alias_workspace_binding_is_read_only_before_admission() {
    struct EmptyEnv;
    impl thegn_core::config::EnvSource for EmptyEnv {
        fn get(&self, _key: &str) -> Option<String> {
            None
        }
    }

    // Config::default() is large; debug builds overflow the test stack.
    on_big_stack(|| {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).expect("real checkout dir");
        let real = std::fs::canonicalize(&real).expect("canonical real checkout");
        assert!(thegn_core::util::git_ok(&real, &["init", "-q"]));
        let alias = dir.path().join("alias");
        if let Err(error) = thegn_core::fsperm::create_symlink(&real, &alias, true) {
            match error.kind() {
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied => return,
                _ => panic!("create alias symlink: {error}"),
            }
        }
        let alias = alias.to_string_lossy().into_owned();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[mcp.serve]
scopes = ["read", "write"]

[workspace.app]
repo_path = {alias:?}

[workspace.app.mcp_serve]
scopes = ["read"]
"#
            ),
        )
        .expect("write config");
        let cfg = crate::cmd::mcp::load_scope_config(&EmptyEnv, &[], Some(path));
        let cli = parse(&["mcp", "serve"]);
        assert_eq!(
            classify_with_config_for_worktree(cli.command.as_ref(), &cfg, "default", &real),
            CommandIntent::StateReadOnly,
            "the alias-bound workspace ceiling must classify startup read-only"
        );
    });
}

#[test]
fn only_environment_show_uses_read_only_state_intent() {
    assert_eq!(
        classify(parse(&["env", "show"]).command.as_ref()),
        CommandIntent::StateReadOnly
    );
    assert_eq!(
        classify(parse(&["env", "list"]).command.as_ref()),
        CommandIntent::Configured
    );
}

#[cfg(feature = "iroh")]
#[test]
fn direct_iroh_serve_and_pair_actions_parse_as_dev_channel_controls() {
    use thegn_core::channel::{Channel, Feature};

    let serve = parse(&["serve", "--iroh-direct", "--no-pair-url"]);
    assert!(matches!(
        serve.command.as_ref(),
        Some(Command::Serve {
            iroh_direct: true,
            no_pair_url: true,
            ..
        })
    ));
    assert_eq!(
        crate::experimental_command(serve.command.as_ref().unwrap()),
        Some(("serve --iroh-direct", Feature::Remote))
    );

    let invite = parse(&[
        "--profile",
        "work",
        "pair",
        "direct",
        "new",
        "--endpoint-id",
        "peer",
        "--address",
        "192.0.2.1:1234",
        "--out",
        "invite.json",
    ]);
    assert_eq!(invite.profile.as_deref(), Some("work"));
    assert!(matches!(
        invite.command.as_ref(),
        Some(Command::Pair {
            action: cmd::pair::PairAction::Direct {
                action: cmd::pair::DirectAction::New { .. }
            }
        })
    ));
    assert_eq!(
        crate::experimental_command(invite.command.as_ref().unwrap()),
        Some(("pair direct", Feature::Remote))
    );
    // Remote offload is stable (THE-2633); the command is still intent-tagged.
    for feature in [Feature::Remote, Feature::Providers, Feature::Placement] {
        assert!(feature.allowed_in(Channel::Stable));
        assert!(feature.allowed_in(Channel::Dev));
    }
    assert!(!Feature::Lead.allowed_in(Channel::Stable));

    assert!(matches!(
        parse(&["pair", "direct", "redeem", "laptop"])
            .command
            .as_ref(),
        Some(Command::Pair {
            action: cmd::pair::PairAction::Direct {
                action: cmd::pair::DirectAction::Redeem { .. }
            }
        })
    ));
    assert!(matches!(
        parse(&["pair", "direct", "me", "laptop"]).command.as_ref(),
        Some(Command::Pair {
            action: cmd::pair::PairAction::Direct {
                action: cmd::pair::DirectAction::Me { .. }
            }
        })
    ));
    assert!(matches!(
        parse(&["pair", "direct", "me", "laptop", "--json"])
            .command
            .as_ref(),
        Some(Command::Pair {
            action: cmd::pair::PairAction::Direct {
                action: cmd::pair::DirectAction::Me { json: true, .. }
            }
        })
    ));
}

#[test]
fn every_config_api_and_automation_action_uses_its_exact_intent() {
    macro_rules! case {
        ($pattern:pat, $intent:expr, [$($arg:literal),*]) => {{
            let cli = parse(&[$($arg),*]);
            assert!(matches!(cli.command.as_ref(), Some($pattern)));
            assert_eq!(classify(cli.command.as_ref()), $intent);
        }};
    }
    use CommandIntent::{Configured, Recovery, SourceInspection, Static};
    case!(
        Command::Config {
            action: cmd::config::Action::Path
        },
        Static(StaticIntent::ConfigPath),
        ["config", "path"]
    );
    case!(
        Command::Config {
            action: cmd::config::Action::Schema
        },
        Static(StaticIntent::ConfigSchema),
        ["config", "schema"]
    );
    case!(
        Command::Config {
            action: cmd::config::Action::Show { .. }
        },
        SourceInspection,
        ["config", "show"]
    );
    case!(
        Command::Config {
            action: cmd::config::Action::Get { .. }
        },
        SourceInspection,
        ["config", "get", "theme.accent"]
    );
    case!(
        Command::Config {
            action: cmd::config::Action::Validate { .. }
        },
        SourceInspection,
        ["config", "validate"]
    );
    case!(
        Command::Config {
            action: cmd::config::Action::Explain { .. }
        },
        SourceInspection,
        ["config", "explain", "theme.accent"]
    );
    case!(
        Command::Config {
            action: cmd::config::Action::Edit
        },
        Recovery,
        ["config", "edit"]
    );
    case!(
        Command::Config {
            action: cmd::config::Action::Set { .. }
        },
        Recovery,
        ["config", "set", "theme.accent", "cyan"]
    );
    case!(
        Command::Api {
            action: cmd::api::Action::Call { .. }
        },
        Configured,
        ["api", "call", "worktrees.list"]
    );
    case!(
        Command::Api {
            action: cmd::api::Action::Schema
        },
        Static(StaticIntent::ApiSchema),
        ["api", "schema"]
    );
    case!(
        Command::Automations {
            action: cmd::automations::Action::List { .. }
        },
        Configured,
        ["automations", "list"]
    );
    case!(
        Command::Automations {
            action: cmd::automations::Action::Test { .. }
        },
        SourceInspection,
        ["automations", "test", "missing", "--event", "{}"]
    );
    for json in [false, true] {
        for action in ["list", "coverage"] {
            let mut args = vec!["api", action];
            if json {
                args.push("--json");
            }
            let cli = parse(&args);
            let expected = if action == "list" {
                assert!(
                    matches!(cli.command, Some(Command::Api { action: cmd::api::Action::List { json: actual } }) if actual == json)
                );
                StaticIntent::ApiList { json }
            } else {
                assert!(
                    matches!(cli.command, Some(Command::Api { action: cmd::api::Action::Coverage { json: actual } }) if actual == json)
                );
                StaticIntent::ApiCoverage { json }
            };
            assert_eq!(classify(cli.command.as_ref()), Static(expected));
        }
    }
}

#[test]
fn all_completion_shells_modes_and_global_positions_preserve_borrowed_intent() {
    use clap_complete::Shell;
    for (name, expected) in [
        ("bash", Shell::Bash),
        ("zsh", Shell::Zsh),
        ("fish", Shell::Fish),
        ("elvish", Shell::Elvish),
        ("powershell", Shell::PowerShell),
    ] {
        for static_ in [false, true] {
            for globals_first in [false, true] {
                let globals = [
                    "--config",
                    "relative.toml",
                    "--profile",
                    "private",
                    "--set",
                    "invalid-override",
                ];
                let mut args = Vec::new();
                if globals_first {
                    args.extend(globals);
                }
                args.extend(["completions", name]);
                if static_ {
                    args.push("--static");
                }
                if !globals_first {
                    args.extend(globals);
                }
                let cli = parse(&args);
                let Some(Command::Completions {
                    shell,
                    static_: parsed,
                }) = cli.command.as_ref()
                else {
                    panic!("completion identity");
                };
                assert_eq!((*shell, *parsed), (expected, static_));
                assert_eq!(
                    classify(cli.command.as_ref()),
                    CommandIntent::Static(StaticIntent::Completions { shell, static_ })
                );
                assert_eq!(cli.config.as_deref(), Some(Path::new("relative.toml")));
                assert_eq!(cli.profile.as_deref(), Some("private"));
                assert_eq!(cli.overrides, ["invalid-override"]);
            }
        }
    }
}

/// Diagnostic and recovery verbs are never gated on admission: they must run
/// when the config or the state store is exactly what is broken.
#[test]
fn diagnostic_and_recovery_verbs_are_recovery() {
    for args in [
        &["doctor"][..],
        &["logs", "tail"],
        &["notify", "list"],
        &["bridge"],
        &["bridge-revtunnel", "12345"],
        &["host", "list"],
        &["host", "rm", "fixture"],
    ] {
        let cli = parse(args);
        assert_eq!(
            classify(cli.command.as_ref()),
            CommandIntent::Recovery,
            "{args:?}"
        );
    }
}
