//! THE611 real CLI acceptance. No test dispatches an agent/provider or launches a
//! shell. HOME remains absent; private roots are not an OS filesystem sandbox.
mod static_cli_support;
use static_cli_support::{Fixture, Output, success};
use std::fs;
use std::path::Path;
use thegn_core::capability::{CATALOG, Surface, scope_of};

const STATIC: &[&[&str]] = &[
    &["config", "path"],
    &["config", "schema"],
    &["api", "list"],
    &["api", "list", "--json"],
    &["api", "coverage"],
    &["api", "coverage", "--json"],
    &["api", "schema"],
    &["completions", "bash"],
    &["completions", "bash", "--static"],
];

fn check_output(args: &[&str], output: &Output, config: &Path, bin: &str) {
    success(output);
    let text = &output.stdout;
    match (args[0], args[1]) {
        ("config", "path") => assert_eq!(
            text,
            &format!("{}\n", config.display()),
            "config path output must name the selected config file"
        ),
        ("config", "schema") => {
            let schema: serde_json::Value = serde_json::from_str(text).unwrap();
            assert_eq!(
                schema["title"], "Config",
                "config schema title must be Config"
            );
            assert_eq!(
                schema["$schema"], "http://json-schema.org/draft-07/schema#",
                "config schema must use the draft-07 JSON Schema dialect"
            );
            for key in ["sandbox", "merge_queue", "theme", "host"] {
                assert!(
                    schema["properties"].get(key).is_some(),
                    "missing schema field {key}"
                );
            }
            assert!(
                text.ends_with('\n'),
                "config schema output must end with a newline"
            );
        }
        ("api", "schema") => assert_eq!(
            text,
            &format!(
                "{}\n",
                include_str!("../../../docs/api/control-v1.json").trim_end()
            ),
            "API schema output must match the checked-in control schema"
        ),
        ("api", "list") if args.contains(&"--json") => {
            let rows: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
            assert_eq!(
                rows.len(),
                CATALOG.len(),
                "API JSON list must include every capability"
            );
            for (row, cap) in rows.iter().zip(CATALOG) {
                assert_eq!(
                    row["id"],
                    cap.id.as_str(),
                    "API JSON row id must match its catalog entry"
                );
                assert_eq!(
                    row["summary"], cap.summary,
                    "API JSON row summary must match its catalog entry"
                );
                assert_eq!(
                    row["scope"],
                    format!("{:?}", scope_of(cap)).to_lowercase(),
                    "API JSON row scope must match its catalog entry"
                );
                let surfaces: Vec<_> = Surface::ALL
                    .iter()
                    .filter(|s| cap.surfaces().contains(**s))
                    .map(|s| s.as_str())
                    .collect();
                assert_eq!(
                    row["surfaces"],
                    serde_json::json!(surfaces),
                    "API JSON row surfaces must match its catalog entry"
                );
                assert!(
                    row.get("callable").is_some(),
                    "API JSON row must expose callable status"
                );
            }
        }
        ("api", "list") => {
            let rows: Vec<_> = text.lines().collect();
            assert_eq!(
                rows.len(),
                CATALOG.len(),
                "API text list must include every capability"
            );
            for (line, cap) in rows.iter().zip(CATALOG) {
                assert_eq!(
                    line.split_whitespace().next(),
                    Some(cap.id.as_str()),
                    "API text row id must match its catalog entry"
                );
                assert!(
                    line.contains(cap.summary),
                    "API text row must include its catalog summary"
                );
            }
        }
        ("api", "coverage") if args.contains(&"--json") => {
            let value: serde_json::Value = serde_json::from_str(text).unwrap();
            assert!(
                value["revision"]
                    .as_str()
                    .is_some_and(|revision| !revision.is_empty()),
                "API coverage JSON must include a non-empty revision"
            );
            assert!(
                value["schema_version"].as_u64() == Some(2),
                "API coverage JSON schema_version must be 2 once the gRPC row is retired"
            );
            let rows = value["surfaces"].as_array().unwrap();
            assert_eq!(
                rows.len(),
                4,
                "API coverage JSON must report all four surfaces"
            );
            for (row, surface) in rows.iter().zip([
                Surface::Http,
                Surface::Cli,
                Surface::Mcp,
                Surface::Plugin,
            ]) {
                assert_eq!(
                    row["surface"],
                    surface.as_str(),
                    "API coverage row must identify its surface"
                );
                assert_eq!(
                    row["declared"].as_u64().unwrap(),
                    CATALOG
                        .iter()
                        .filter(|c| c.surfaces().contains(surface))
                        .count() as u64,
                    "API coverage declared count must match the catalog for its surface"
                );
                for key in ["implemented", "stub", "excused"] {
                    assert!(
                        row[key].as_u64().is_some(),
                        "API coverage {key} count must be numeric"
                    );
                }
                assert_eq!(
                    row["excused"].as_u64().unwrap(),
                    row["gaps"].as_array().unwrap().len() as u64,
                    "API coverage excused count must match its gap list"
                );
            }
        }
        ("api", "coverage") => {
            assert!(
                text.lines().next().unwrap().starts_with("revision: "),
                "API coverage text must start with its revision"
            );
            assert!(
                text.lines().nth(1).unwrap().starts_with("schema_version: "),
                "API coverage text must report schema_version second"
            );
            assert!(
                text.lines().any(|line| line.contains("implemented")),
                "API coverage text must include implemented counts"
            );
            for name in ["http", "cli", "mcp", "plugin"] {
                assert!(
                    text.lines()
                        .any(|line| line.split_whitespace().next() == Some(name)),
                    "API coverage text must include the {name} surface"
                );
            }
        }
        ("completions", "bash") => {
            assert!(
                text.contains(bin),
                "registration must target invoked executable"
            );
            let registration = text
                .lines()
                .filter(|line| line.trim_start().starts_with("complete "))
                .collect::<Vec<_>>();
            assert!(
                !registration.is_empty(),
                "bash completion output must register at least one command"
            );
            assert!(
                registration
                    .iter()
                    .all(|line| line.split_whitespace().last() == Some(bin)),
                "every bash registration must target the invoked basename"
            );
            if args.contains(&"--static") {
                assert!(
                    text.contains("automations")
                        && text.contains("config")
                        && text.contains("sandbox"),
                    "static bash completions must include core command families"
                );
                assert!(
                    !text.contains("COMPLETE=\"bash\""),
                    "static bash completions must not invoke dynamic completion"
                );
            } else {
                assert!(
                    text.contains("COMPLETE=\"bash\""),
                    "dynamic bash completions must invoke the completion protocol"
                );
            }
        }
        _ => panic!("unclassified output fixture {args:?}"),
    }
}

#[test]
fn session_fork_rejects_relative_cwd_before_contacting_a_daemon() {
    let mut fixture = Fixture::new();
    for args in [
        &["session", "fork", "s1", "--cwd", "src"][..],
        &["session", "fork", "s1", "--cwd", "src", "--fork-worktree"][..],
    ] {
        let output = fixture.run(args, None, false);
        assert!(!output.status.success(), "unexpected success: {args:?}");
        assert!(
            output.stderr.contains("--cwd must be an absolute path"),
            "expected the pre-connect public refusal for {args:?}: {}",
            output.stderr
        );
        assert!(
            !output.stderr.contains("no daemon") && !output.stderr.contains("could not complete"),
            "the CLI reached daemon connection or hid the refusal for {args:?}: {}",
            output.stderr
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test initializes a Git fixture and probes bwrap"
)]
fn issue_handoff_readonly_mount_and_storage_failure_keep_distinct_diagnostics() {
    let mut fixture = Fixture::new();
    let init = thegn_core::util::git_cmd(&fixture.path("cwd"))
        .args(["init", "--quiet"])
        .status()
        .expect("initialize handoff worktree");
    assert!(init.success(), "git init failed: {init}");

    let state_home = fixture.path("handoff-state");
    let mut provision = fixture.command(
        &fixture.binary(),
        &["issue", "handoff", "THE-3117"],
        None,
        false,
    );
    provision.env("PATH", std::env::var_os("PATH").expect("test PATH is set"));
    provision.env("THEGN_HANDOFF_STATE_HOME", &state_home);
    let provisioned = fixture.run_command(provision);
    assert!(
        provisioned.status.success(),
        "handoff provision failed: {}",
        provisioned.stderr
    );

    let Some(bwrap) = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("bwrap"))
            .find(|path| path.is_file())
    }) else {
        return;
    };
    let probe = std::process::Command::new(&bwrap)
        .args(["--unshare-user", "--ro-bind", "/", "/", "true"])
        .status()
        .expect("probe private read-only bwrap fixture");
    if !thegn_core::testenv::require_or_skip("working user-namespace bwrap", probe.success()) {
        return;
    }
    let mut command = fixture.command(
        &fixture.binary(),
        &["issue", "handoff", "THE-3117"],
        None,
        false,
    );
    command.env("PATH", std::env::var_os("PATH").expect("test PATH is set"));
    command.env("THEGN_SANDBOX", "1");
    command.env("THEGN_HANDOFF_STATE_HOME", &state_home);
    let args = command
        .get_args()
        .map(std::ffi::OsStr::to_owned)
        .collect::<Vec<_>>();
    let envs = command
        .get_envs()
        .map(|(key, value)| (key.to_owned(), value.map(std::ffi::OsStr::to_owned)))
        .collect::<Vec<_>>();
    let cwd = command
        .get_current_dir()
        .expect("fixture command cwd")
        .to_owned();
    let mut sandbox = std::process::Command::new(bwrap);
    sandbox
        .env_clear()
        .args([
            "--unshare-user",
            "--die-with-parent",
            "--ro-bind",
            "/",
            "/",
            // A fresh /dev: the read-only bind of the host /dev is nodev inside
            // the user namespace, so /dev/null (stdio of every child, Git
            // included) would refuse to open.
            "--dev",
            "/dev",
            "--chdir",
        ])
        .arg(cwd)
        // Keep every fixture directory the CLI may write (app, runtime, cache,
        // TMPDIR, state) writable, and make only the handoff mount read-only,
        // so the failure under test is the handoff path and nothing earlier.
        .arg("--bind")
        .arg(fixture.path(""))
        .arg(fixture.path(""))
        .arg("--ro-bind")
        .arg(&state_home)
        .arg(&state_home)
        .arg("--")
        .arg(fixture.binary())
        .args(args);
    for (key, value) in envs {
        if let Some(value) = value {
            sandbox.env(key, value);
        } else {
            sandbox.env_remove(key);
        }
    }
    let handoff = fixture.run_command(sandbox);
    assert!(
        !handoff.status.success(),
        "read-only handoff mount succeeded"
    );
    assert!(
        handoff.stderr.contains("issue handoff path is unavailable")
            && handoff.stderr.contains("writable handoff mount"),
        "missing sandbox recovery guidance: {}",
        handoff.stderr
    );

    let private_state = fixture.path("private-path-sentinel");
    let db_path = private_state.join("thegn/thegn.db");
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    fs::write(&db_path, b"not a SQLite database").unwrap();
    let mut storage_command = fixture.command(&fixture.binary(), &["env", "show"], None, false);
    storage_command.env("PATH", std::env::var_os("PATH").expect("test PATH is set"));
    storage_command.env("XDG_STATE_HOME", &private_state);
    let storage = fixture.run_command(storage_command);
    assert!(
        !storage.status.success(),
        "corrupt state database succeeded"
    );
    assert!(
        !storage.stderr.contains("sandbox restriction")
            && !storage.stderr.contains("writable handoff mount")
            && storage
                .stderr
                .contains("Check the command options and current daemon state"),
        "unrelated storage failure was mislabeled: {}",
        storage.stderr
    );
    assert!(
        !storage.stderr.contains("private-path-sentinel")
            && !storage
                .stderr
                .contains(&private_state.to_string_lossy().to_string()),
        "startup warning exposed private storage details: {}",
        storage.stderr
    );
}

#[cfg(target_os = "linux")]
#[test]
fn wt_rm_without_tty_or_yes_names_the_yes_flag() {
    let mut fixture = Fixture::new();
    let repo = fixture.path("cwd");
    let init = thegn_core::util::git_cmd(&repo)
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "init",
            "-q",
        ])
        .status()
        .expect("initialize worktree removal fixture");
    assert!(init.success(), "git init failed: {init}");
    let commit = thegn_core::util::git_cmd(&repo)
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ])
        .status()
        .expect("create initial worktree removal commit");
    assert!(commit.success(), "git commit failed: {commit}");

    let feat_path = fixture.path("feat");
    let feat_path_str = feat_path.to_string_lossy();
    let add = thegn_core::util::git_cmd(&repo)
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "worktree",
            "add",
            "-q",
            "-b",
            "feat",
            feat_path_str.as_ref(),
        ])
        .status()
        .expect("create feature worktree fixture");
    assert!(add.success(), "git worktree add failed: {add}");

    let mut command = fixture.command(
        &fixture.binary(),
        &["wt", "rm", feat_path_str.as_ref()],
        None,
        false,
    );
    command.env("PATH", std::env::var_os("PATH").expect("test PATH is set"));
    let output = fixture.run_command(command);
    assert!(!output.status.success(), "wt rm unexpectedly succeeded");
    assert!(
        output.stderr.contains("pass --yes to confirm"),
        "expected confirmation refusal: {}",
        output.stderr
    );
    assert!(
        !output.stderr.contains("could not complete"),
        "public refusal was hidden: {}",
        output.stderr
    );
    assert!(feat_path.is_dir(), "refused worktree was removed");
    fixture.close();
}

#[cfg(target_os = "linux")]
#[test]
fn wt_new_in_empty_repo_reports_no_commits() {
    let mut fixture = Fixture::new();
    let repo = fixture.path("cwd");
    let init = thegn_core::util::git_cmd(&repo)
        .args(["init", "-q"])
        .status()
        .expect("initialize empty worktree fixture");
    assert!(init.success(), "git init failed: {init}");

    let mut command = fixture.command(&fixture.binary(), &["wt", "new", "feat"], None, false);
    command.env("PATH", std::env::var_os("PATH").expect("test PATH is set"));
    let output = fixture.run_command(command);
    assert!(!output.status.success(), "wt new unexpectedly succeeded");
    assert!(
        output.stderr.contains("has no commits yet"),
        "expected unborn repository refusal: {}",
        output.stderr
    );
    assert!(
        !output.stderr.contains("could not complete"),
        "public refusal was hidden: {}",
        output.stderr
    );
    fixture.close();
}

#[test]
fn mcp_notify_push_reports_an_unreachable_daemon_as_jsonrpc_unavailable() {
    let mut fixture = Fixture::new();
    let config = fixture.path("config").join("mcp-write.toml");
    fs::write(&config, "[mcp.serve]\nscopes = [\"read\", \"write\"]\n").unwrap();
    let mut command = fixture.command(
        &fixture.binary(),
        &["mcp", "serve", "--scopes", "write"],
        Some(&config),
        false,
    );
    let private_endpoint = "127.0.0.1:1";
    command.env("THEGN_CONTROL_ADDR", private_endpoint);
    command.env("THEGN_CONTROL_TOKEN", "fixture-private-token");
    command.env("THEGN_SANDBOX", "1");
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{},\"clientInfo\":{\"name\":\"fixture\",\"version\":\"1\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"notify_push\",\"arguments\":{\"title\":\"fixture\"}}}\n"
    );
    let output = fixture.run_command_with_stdin(command, input.as_bytes());
    assert!(
        output.status.success(),
        "MCP process failed: {}",
        output.stderr
    );
    let responses = output
        .stdout
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    let response = responses.iter().find(|value| value["id"] == 2).unwrap();
    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(response["error"]["code"], -32003);
    assert!(
        response["error"]["message"]
            .as_str()
            .is_some_and(|message| {
                message.contains("sandbox cannot reach the daemon notification endpoint")
                    && message.contains("allowed host")
                    && message.contains("thegn daemon")
                    && !message.contains(private_endpoint)
                    && !message.contains("fixture-private-token")
            }),
        "missing MCP recovery guidance: {response}"
    );
}

#[test]
fn static_output_ignores_missing_malformed_config_and_invalid_overrides() {
    for malformed in [false, true] {
        let mut fixture = Fixture::new();
        let config = fixture.path("input.toml");
        if malformed {
            fs::write(&config, b"[broken TOML\n").unwrap();
        }
        let before = fixture.snapshot();
        for args in STATIC {
            let mut with_override = args.to_vec();
            with_override.extend(["--set", "this-is-not-a-config-override"]);
            let output = fixture.run(&with_override, Some(&config), false);
            check_output(args, &output, &config, "thegn");
            assert_eq!(
                fixture.snapshot(),
                before,
                "static argv {args:?} changed private state"
            );
        }
        fixture.close();
    }
}

#[test]
fn static_output_precedes_legacy_migration_and_both_profile_selectors() {
    for env_profile in [false, true] {
        let mut fixture = Fixture::new();
        fixture.legacy();
        let config = fixture.path("input.toml");
        fs::write(&config, b"[broken TOML\n").unwrap();
        let before = fixture.snapshot();
        for args in STATIC {
            let mut selected = args.to_vec();
            if !env_profile {
                selected.extend(["--profile", "fixture-profile"]);
            }
            let output = fixture.run(&selected, Some(&config), env_profile);
            check_output(args, &output, &config, "thegn");
            assert_eq!(
                fixture.snapshot(),
                before,
                "startup side effect from {args:?}"
            );
            assert!(!fixture.path("app").exists());
            assert!(!fixture.path("config/thegn").exists());
            assert!(!fixture.path("state/thegn").exists());
        }
        fixture.close();
    }
}

#[test]
fn config_set_redacts_signed_calendar_url_in_array_confirmation() {
    let mut fixture = Fixture::new();
    let config = fixture.path("calendar.toml");
    let sentinel = "SIGNED_SUBSCRIPTION_SENTINEL";
    let value = format!(
        r#"[{{ name = "work", provider = "ics_url", url = "https://example.test/feed?sig={sentinel}" }}]"#
    );
    let output = fixture.run(
        &["config", "set", "calendar.accounts", &value],
        Some(&config),
        false,
    );
    assert!(
        output.status.success(),
        "config set failed: {}",
        output.stderr
    );
    assert!(config.exists(), "config set did not write the file");
    assert!(
        !output.stdout.contains(sentinel),
        "confirmation leaked the signed URL: {}",
        output.stdout
    );
    fixture.close();
}

#[test]
fn config_validate_omits_absent_main_layer_and_reports_admission_refusal() {
    let mut fixture = Fixture::new();
    let config = fixture.path("missing-config.toml");
    let mut command = fixture.command(
        &fixture.binary(),
        &["config", "validate"],
        Some(&config),
        false,
    );
    command.env("THEGN_SANDBOX_ENABLED", "not-a-bool");
    let output = fixture.run_command(command);
    assert!(
        !output.status.success(),
        "invalid environment value was accepted"
    );
    assert!(
        output
            .stderr
            .contains("startup would refuse this configuration"),
        "missing admission diagnostic: {}",
        output.stderr
    );
    assert!(
        !output.stdout.contains("no config file") && !output.stderr.contains("no config file"),
        "absent main layer was summarized: stdout={} stderr={}",
        output.stdout,
        output.stderr
    );
    fixture.close();
}

#[test]
fn paths_alias_registration_help_and_version_keep_their_output_contract() {
    let mut fixture = Fixture::new();
    fixture.legacy();
    let before = fixture.snapshot();
    for path in [
        Path::new("relative/missing.toml").to_path_buf(),
        fixture.path("absolute.toml"),
    ] {
        let output = fixture.run(
            &["config", "path", "--profile", "fixture-profile"],
            Some(&path),
            false,
        );
        check_output(&["config", "path"], &output, &path, "thegn");
    }
    let output = fixture.run(&["config", "path"], None, true);
    check_output(
        &["config", "path"],
        &output,
        &fixture.path("config/thegn/config.toml"),
        "thegn",
    );
    let bad_config = fixture.path("missing.toml");
    for args in [&["--help"][..], &["--version"][..]] {
        let output = fixture.run(args, Some(&bad_config), true);
        success(&output);
        if args[0] == "--help" {
            assert!(output.stdout.contains("config") && output.stdout.contains("completions"));
        } else {
            assert!(output.stdout.starts_with("thegn "));
        }
    }
    assert_eq!(fixture.snapshot(), before);
    // Keep the copied executable under outputs, excluded from state canaries.
    let alias = fixture.path(if cfg!(windows) {
        "outputs/tg.exe"
    } else {
        "outputs/tg"
    });
    fs::copy(fixture.binary(), &alias).unwrap();
    for args in [
        &["completions", "bash"][..],
        &["completions", "bash", "--static"][..],
    ] {
        let output = fixture.run_binary(&alias, args, Some(&bad_config), true, None);
        check_output(
            args,
            &output,
            &bad_config,
            if cfg!(windows) { "tg.exe" } else { "tg" },
        );
        assert_eq!(fixture.snapshot(), before);
    }
    fixture.close();
}

#[cfg(unix)]
#[test]
fn completions_accept_a_non_utf8_argv0() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::process::CommandExt;

    let mut fixture = Fixture::new();
    let arg0 = OsString::from_vec(b"/opt/caf\xe9/tg\xe9".to_vec());
    for args in [
        &["completions", "bash"][..],
        &["completions", "bash", "--static"][..],
    ] {
        let mut command = fixture.command(&fixture.binary(), args, None, false);
        command.arg0(&arg0);
        let output = fixture.run_command(command);
        success(&output);
        assert!(
            output.stdout.contains("tg\u{fffd}"),
            "registration must target the lossy argv[0] basename: {}",
            output.stdout
        );
        if args.contains(&"--static") {
            assert!(output.stdout.contains("automations"), "{}", output.stdout);
        } else {
            assert!(
                output.stdout.contains("COMPLETE=\"bash\""),
                "{}",
                output.stdout
            );
        }
    }
    fixture.close();
}

#[test]
fn configured_get_still_loads_file_and_runs_legacy_profile_startup() {
    let mut fixture = Fixture::new();
    fixture.legacy();
    let config = fixture.path("input.toml");
    fs::write(&config, b"[drawer]\nheight = \"17\"\n").unwrap();
    let output = fixture.run(
        &[
            "config",
            "get",
            "drawer.height",
            "--json",
            "--profile",
            "fixture-profile",
        ],
        Some(&config),
        false,
    );
    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output.stdout).unwrap(),
        serde_json::json!("17")
    );
    assert_eq!(
        fs::read(fixture.path("config/thegn/sentinel")).unwrap(),
        b"private legacy bytes\n"
    );
    #[cfg(not(windows))]
    assert_eq!(
        fs::read(fixture.path("state/thegn/sentinel")).unwrap(),
        b"private legacy bytes\n"
    );
    #[cfg(windows)]
    assert_eq!(
        fs::read(fixture.path("local/thegn/sentinel")).unwrap(),
        b"private legacy bytes\n"
    );
    assert!(!fixture.path("config/superzej").exists());
    assert!(fixture.path("app/profiles/fixture-profile/state").is_dir());
    fixture.close();
}

#[test]
fn logs_tail_run_prints_daemon_record_when_only_daemon_log_exists() {
    let mut fixture = Fixture::new();
    let log_dir = fixture.path("state/thegn/logs");
    fs::create_dir_all(&log_dir).unwrap();
    fs::write(
        log_dir.join("thegn-daemon.log"),
        b"2026-12-12T10:00:00  INFO  thegn::daemon  run=d-only  daemon up\n",
    )
    .unwrap();

    let output = fixture.run(&["logs", "tail", "--run", "d-only"], None, false);
    success(&output);
    assert!(output.stdout.contains("daemon up"), "{}", output.stdout);
    fixture.close();
}

#[test]

fn config_get_exposes_omitted_placement_preferences_with_and_without_preset() {
    let mut fixture = Fixture::new();
    let default_config = fixture.path("placement-default.toml");
    fs::write(&default_config, "").unwrap();
    let preset_config = fixture.path("placement-preset.toml");
    fs::write(&preset_config, "[placement]\npreset = \"isolated\"\n").unwrap();

    for (config, expected) in [
        (&default_config, ["auto", "bin-pack", "queue"]),
        (&preset_config, ["dedicated", "spread", "error"]),
    ] {
        for (key, value) in [
            ("placement.mode", expected[0]),
            ("placement.pack_strategy", expected[1]),
            ("placement.on_exhaustion", expected[2]),
        ] {
            let plain = fixture.run(&["config", "get", key], Some(config), false);
            success(&plain);
            assert_eq!(plain.stdout.trim(), value, "plain config get for {key}");

            let json = fixture.run(&["config", "get", key, "--json"], Some(config), false);
            success(&json);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&json.stdout).unwrap(),
                serde_json::json!(value),
                "JSON config get for {key}"
            );
        }
    }
    fixture.close();
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test initializes an isolated Git fixture"
)]
fn wt_list_json_schema() {
    let mut fixture = Fixture::new();
    let repo = fixture.path("repo");
    fs::create_dir(&repo).unwrap();
    let init = thegn_core::util::git_cmd(&repo)
        .args(["init", "--quiet"])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "git init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    fs::write(repo.join("README"), "fixture\n").unwrap();
    let commit = thegn_core::util::git_cmd(&repo)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "add",
            "README",
        ])
        .output()
        .unwrap();
    assert!(
        commit.status.success(),
        "git add failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let commit = thegn_core::util::git_cmd(&repo)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "fixture",
        ])
        .output()
        .unwrap();
    assert!(
        commit.status.success(),
        "git commit failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let config = fixture.path("wt.toml");
    fs::write(&config, "[update]\ncheck = false\n").unwrap();

    let git_path = thegn_core::util::which_path("git").expect("git on test PATH");
    let git_dir = Path::new(&git_path).parent().unwrap();
    let mut create = fixture.command(
        &fixture.binary(),
        &["wt", "new", "schema-probe", "--repo"],
        Some(&config),
        false,
    );
    create.arg(&repo).env("PATH", git_dir);
    let created = fixture.run_command(create);
    success(&created);
    let checkout = Path::new(created.stdout.trim());
    assert!(
        checkout.join(".git").exists(),
        "wt new must create a live checkout"
    );

    let mut list = fixture.command(
        &fixture.binary(),
        &["wt", "list", "--json"],
        Some(&config),
        false,
    );
    list.env("PATH", git_dir);
    let output = fixture.run_command(list);
    success(&output);
    let rows: Vec<serde_json::Value> = serde_json::from_str(&output.stdout).unwrap();
    let row = rows
        .iter()
        .find(|row| row["path"] == checkout.to_string_lossy().as_ref())
        .expect("new checkout must appear in wt list --json")
        .as_object()
        .unwrap();
    assert_eq!(
        row.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "workspace",
            "repo",
            "path",
            "branch",
            "agent",
            "dirty",
            "ahead",
            "behind",
            "created_at",
            "exists",
            "folder_gone",
        ]
    );
    for key in ["workspace", "repo", "path", "branch", "agent"] {
        assert!(row[key].is_string(), "{key} must be a string");
    }
    for key in ["dirty", "ahead", "behind", "created_at"] {
        assert!(row[key].is_i64(), "{key} must be an integer");
    }
    assert!(row["created_at"].as_i64().unwrap() > 0);
    assert!(row["exists"].is_boolean());
    assert!(row["folder_gone"].is_boolean());
    fixture.close();
}

#[test]
fn env_list_json_schema() {
    let mut fixture = Fixture::new();
    let config = fixture.path("envs.toml");
    fs::write(&config, "[env.dev]\nplacement = \"local\"\n").unwrap();

    let output = fixture.run(&["env", "list", "--json"], Some(&config), false);
    success(&output);
    let rows: Vec<serde_json::Value> = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(rows.len(), 1);
    let row = rows[0].as_object().unwrap();
    let mut keys: Vec<_> = row.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["backend", "data", "default", "name", "placement"]);
    assert!(row["name"].is_string());
    assert!(row["placement"].is_string());
    assert!(row["data"].is_string());
    assert!(row["backend"].is_null() || row["backend"].is_string());
    assert!(row["default"].is_boolean());
    fixture.close();
}

#[test]
fn doctor_json_schema() {
    let mut fixture = Fixture::new();
    let config = fixture.path("doctor.toml");
    fs::write(&config, "[update]\ncheck = false\n").unwrap();
    let output = fixture.run(&["doctor", "--json"], Some(&config), false);
    success(&output);
    let report: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
    let report = report.as_object().unwrap();

    let mut keys: Vec<_> = report.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "agents",
            "batteries",
            "builders",
            "calendar_diagnostics",
            "channel",
            "codex_cloud_exec",
            "compiler_cache",
            "completions",
            "config",
            "config_health",
            "control_surface_coverage",
            "core_deps",
            "detected",
            "devcontainer",
            "dumbpipe",
            "env",
            "execution_placement",
            "harnesses",
            "headless_agent_handoff",
            "host_execution",
            "identification",
            "instance",
            "keyboard",
            "lead_readiness",
            "lifecycle_hooks",
            "local_control",
            "lsp",
            "managed_tools",
            "mcp_serve",
            "mcp_servers",
            "merge_gate_quarantines",
            "merge_guard",
            "mobile_access",
            "model_proxy",
            "monitor_collectors",
            "network",
            "network_path",
            "path_setting_warnings",
            "plugins",
            "preview_renderers",
            "probe",
            "provider_cache",
            "providers",
            "reaper_holds",
            "remote_control",
            "remote_live",
            "remote_sandbox",
            "replay",
            "resident_bridge",
            "resolved",
            "resolved_with_probe",
            "runtime_exposure",
            "sandbox",
            "share_teardowns",
            "skills",
            "sound",
            "source_control",
            "ssh_persistence",
            "stage_worker",
            "system_metrics",
            "toolchain",
            "update",
            "update_check",
            "usage_gauge",
            "vercel",
            "voice",
            "warm_pool",
            "worker_readiness",
            "workers",
            "worktree_identity",
            "worktree_registry_cleanup",
            "worktree_sandbox_pins",
        ]
    );

    for key in [
        "agents",
        "completions",
        "harnesses",
        "managed_tools",
        "mcp_servers",
        "merge_gate_quarantines",
        "path_setting_warnings",
        "plugins",
        "providers",
        "reaper_holds",
        "remote_live",
        "worktree_sandbox_pins",
    ] {
        assert!(report[key].is_array(), "{key} must be an array");
    }
    assert!(report["host_execution"].is_array());
    for key in [
        "batteries",
        "calendar_diagnostics",
        "channel",
        "codex_cloud_exec",
        "compiler_cache",
        "config",
        "config_health",
        "control_surface_coverage",
        "core_deps",
        "detected",
        "devcontainer",
        "env",
        "headless_agent_handoff",
        "identification",
        "instance",
        "keyboard",
        "lead_readiness",
        "lifecycle_hooks",
        "local_control",
        "lsp",
        "mcp_serve",
        "merge_guard",
        "mobile_access",
        "model_proxy",
        "monitor_collectors",
        "network",
        "network_path",
        "preview_renderers",
        "provider_cache",
        "remote_control",
        "remote_sandbox",
        "replay",
        "resolved",
        "resolved_with_probe",
        "resident_bridge",
        "runtime_exposure",
        "sandbox",
        "share_teardowns",
        "skills",
        "sound",
        "source_control",
        "stage_worker",
        "system_metrics",
        "toolchain",
        "update_check",
        "usage_gauge",
        "vercel",
        "voice",
        "warm_pool",
        "workers",
        "worktree_identity",
    ] {
        assert!(report[key].is_object(), "{key} must be an object");
    }
    // One row per SSH host, SSH env and remote sandbox placement.
    assert!(
        report["ssh_persistence"].is_array(),
        "ssh_persistence must be an array"
    );
    assert!(report["update"].is_null() || report["update"].is_object());
    assert!(report["dumbpipe"].is_null() || report["dumbpipe"].is_string());
    assert!(report["codex_cloud_exec"]["supported"].is_boolean());
    assert!(
        report["codex_cloud_exec"]["reason"].is_null()
            || report["codex_cloud_exec"]["reason"].is_string()
    );
    assert!(
        report["codex_cloud_exec"]["version"].is_null()
            || report["codex_cloud_exec"]["version"].is_string()
    );
    assert!(report["probe"].is_null() || report["probe"].is_object());
    assert!(report["replay"]["enabled"].is_boolean());
    assert!(report["replay"]["max_bytes_per_pane"].is_number());
    assert!(report["replay"]["max_duration_secs"].is_number());
    assert!(report["replay"]["persist"].is_boolean());
    for caps in [
        &report["detected"],
        &report["resolved"],
        &report["resolved_with_probe"],
    ] {
        for key in ["color", "glyphs"] {
            assert!(caps[key].is_string(), "{key} must be a string");
        }
        assert!(
            caps["undercurl"].is_boolean(),
            "undercurl must be a boolean"
        );
    }
    assert!(report["agents"].as_array().unwrap().iter().all(|row| {
        row["name"].is_string()
            && (row["error"].is_string()
                || (row["harness"].is_string()
                    && (row["model"].is_string() || row["model"].is_null())
                    && row["env_keys"].is_array()
                    && row["permissions"].is_array()))
    }));
    fixture.close();
}

#[cfg(unix)]
#[test]
fn doctor_text_and_json_share_codex_cloud_exec_decision() {
    use std::os::unix::fs::PermissionsExt as _;

    let mut fixture = Fixture::new();
    let config = fixture.path("doctor-cloud.toml");
    fs::write(&config, "[update]\ncheck = false\n").unwrap();

    for (case, help, expected_supported) in [
        ("supported", "--cloud\n--json\n", true),
        ("missing-cloud", "--json\n", false),
        ("missing-json", "--cloud\n", false),
    ] {
        let path = fixture.path(case);
        fs::create_dir(&path).unwrap();
        let codex = path.join("codex");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n  --version) printf '%s\\n' 'codex-cli 0.176.1' ;;\n  'exec resume --help') printf '%s\\n' '{}' ;;\n  *) exit 2 ;;\nesac\n",
            help
        );
        fs::write(&codex, script).unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o700)).unwrap();

        let mut text_command =
            fixture.command(&fixture.binary(), &["doctor"], Some(&config), false);
        text_command.env("PATH", &path);
        let text = fixture.run_command(text_command);
        success(&text);
        let cloud_section = text
            .stdout
            .split("Codex Cloud exec resume\n")
            .nth(1)
            .and_then(|section| section.lines().next())
            .expect("doctor text Codex Cloud section");
        let text_status = cloud_section
            .strip_prefix("  support       ")
            .expect("doctor text Codex Cloud support row");
        assert_eq!(
            text_status.starts_with("available"),
            expected_supported,
            "text support decision for {case}"
        );

        let mut json_command = fixture.command(
            &fixture.binary(),
            &["doctor", "--json"],
            Some(&config),
            false,
        );
        json_command.env("PATH", &path);
        let json = fixture.run_command(json_command);
        success(&json);
        let report: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
        let probe = &report["codex_cloud_exec"];
        assert_eq!(probe["supported"], expected_supported);
        if expected_supported {
            assert!(text_status.starts_with("available (Codex 0.176.1)"));
            assert!(probe["reason"].is_null());
        } else {
            let text_reason = text_status
                .strip_prefix("unavailable — ")
                .expect("unavailable text reason");
            assert_eq!(probe["reason"].as_str(), Some(text_reason));
        }
    }
    fixture.close();
}

#[test]
fn json_has_no_ansi_or_color() {
    let mut fixture = Fixture::new();
    let env_config = fixture.path("envs.toml");
    fs::write(
        &env_config,
        "[update]\ncheck = false\n\n[env.dev]\nplacement = \"local\"\n",
    )
    .unwrap();

    for (args, config) in [
        (&["wt", "list", "--json"][..], None),
        (&["env", "list", "--json"][..], Some(env_config.as_path())),
        (&["doctor", "--json"][..], Some(env_config.as_path())),
    ] {
        let output = fixture.run(args, config, false);
        success(&output);
        assert!(
            !output.stdout.contains('\u{1b}') && !output.stderr.contains('\u{1b}'),
            "JSON command {args:?} emitted an ANSI escape"
        );
    }
    fixture.close();
}

#[test]
fn search_apply_refusal_reaches_stderr_and_preserves_contents() {
    let mut fixture = Fixture::new();
    let root = fixture.path("cwd/search-root");
    fs::create_dir_all(&root).unwrap();
    let file = root.join("matches.txt");
    fs::write(&file, "foo\nfoo\n").unwrap();
    let config = fixture.path("search.toml");
    fs::write(&config, "[search]\nmax_results = 1\n").unwrap();

    let root_arg = root.to_string_lossy().into_owned();
    let output = fixture.run(
        &[
            "search",
            "foo",
            "--replace",
            "bar",
            "--apply",
            "--max",
            "1",
            "--path",
            &root_arg,
        ],
        Some(&config),
        false,
    );
    assert!(!output.status.success());
    assert!(output.stderr.contains("capped at 1"), "{}", output.stderr);
    assert!(output.stderr.contains("--max 0"), "{}", output.stderr);
    assert_eq!(fs::read_to_string(file).unwrap(), "foo\nfoo\n");
    fixture.close();
}

#[test]
fn theme_set_writes_the_selected_config_file() {
    let mut fixture = Fixture::new();
    let config = fixture.path("custom.toml");
    fs::write(&config, "[theme]\npreset = \"storm\"\n").unwrap();

    let output = fixture.run(&["theme", "set", "prism"], Some(&config), false);
    assert!(output.status.success(), "stderr: {}", output.stderr);
    let selected = fs::read_to_string(&config).unwrap();
    assert!(selected.contains("preset = \"prism\""), "{selected}");
    let default_config = fixture.path("config").join("thegn").join("config.toml");
    assert!(
        !default_config.exists(),
        "theme set wrote {} instead of the selected --config file",
        default_config.display()
    );
    fixture.close();
}

#[test]
fn json_verb_stderr_is_empty_for_a_config_with_soft_warnings() {
    let mut fixture = Fixture::new();
    let config = fixture.path("soft-warnings.toml");
    // An orphaned second stage is a soft warning (THE-4045).
    fs::write(
        &config,
        r#"
[[agents]]
name = "worker"
command = "worker --run"

[[pipeline.stages]]
name = "first"
agent = "worker"
prompt = "do {stage}"

[[pipeline.stages]]
name = "orphan"
agent = "worker"
prompt = "do {stage}"
"#,
    )
    .unwrap();
    let output = fixture.run(&["api", "list", "--json"], Some(&config), false);
    success(&output);
    assert!(
        output.stderr.is_empty(),
        "soft config warnings must not reach stderr: {}",
        output.stderr
    );
}

#[cfg(unix)]
#[path = "static_cli_support/unix.rs"]
mod unix;
