use super::*;
use crate::config::{GitCmdOutput, GitCommand};
use crate::remote::{GitLoc, SshTarget};
use std::time::Duration;

fn config(command: &str) -> GitCommand {
    GitCommand {
        key: "x".into(),
        context: "global".into(),
        command: command.into(),
        argv: vec![],
        template_policy: Some("safe".into()),
        description: None,
        output: GitCmdOutput::Popup,
        timeout_secs: DEFAULT_TIMEOUT_SECS,
        prompts: vec![],
    }
}

#[test]
fn compiled_command_keeps_configured_timeout_and_validates_its_range() {
    let mut cmd = config("echo safe");
    cmd.timeout_secs = 7;
    assert_eq!(
        compile(&cmd, &TemplateCtx::default()).unwrap().timeout(),
        Duration::from_secs(7)
    );

    cmd.timeout_secs = 0;
    let errors = validate_commands(std::slice::from_ref(&cmd));
    assert_eq!(errors.len(), 1);
    assert!(errors[0].contains("timeout_secs must be between 1 and 86400"));
    assert!(!errors[0].contains("echo safe"));

    cmd.timeout_secs = MAX_TIMEOUT_SECS;
    assert!(validate_commands(std::slice::from_ref(&cmd)).is_empty());
    cmd.timeout_secs = MAX_TIMEOUT_SECS + 1;
    let errors = validate_commands(&[cmd]);
    assert_eq!(errors.len(), 1);
    assert!(!errors[0].contains("echo safe"));
}

#[test]
fn terminal_mode_ignores_timeout_range() {
    // Terminal-mode commands are not timed, so an out-of-range timeout must
    // not refuse an otherwise valid command; captured modes still reject it.
    for timeout in [0, MAX_TIMEOUT_SECS + 1] {
        let mut cmd = config("echo safe");
        cmd.output = GitCmdOutput::Terminal;
        cmd.timeout_secs = timeout;
        assert!(validate_commands(std::slice::from_ref(&cmd)).is_empty());
        assert!(compile(&cmd, &TemplateCtx::default()).is_ok());
        cmd.output = GitCmdOutput::None;
        assert_eq!(validate_commands(&[cmd]).len(), 1);
    }
}

#[test]
fn reserved_menu_keys_still_compile_for_enter_selection() {
    for key in ["j", "J", "k", "K", "q", "Q"] {
        let mut cmd = config("echo safe");
        cmd.key = key.into();
        assert!(
            validate_commands(std::slice::from_ref(&cmd)).is_empty(),
            "key {key}"
        );
        assert!(compile(&cmd, &TemplateCtx::default()).is_ok(), "key {key}");
    }
}

#[test]
fn config_validation_warns_about_reserved_custom_command_keys() {
    for key in ["j", "K", "q"] {
        let body = format!(
            "[[git_commands]]\nkey = '{key}'\ncommand = 'echo safe'\ntemplate_policy = 'safe'\n"
        );
        let diagnostics = crate::config_validate::validate_diagnostics(&body);
        assert!(
            diagnostics.iter().any(|diagnostic| {
                diagnostic.severity == crate::config_validate::ValidationSeverity::Warning
                    && diagnostic.message.contains("git_commands[0].key")
                    && diagnostic.message.contains("reserved menu key")
            }),
            "key {key}: {diagnostics:?}"
        );
    }
}

fn context(value: &str) -> TemplateCtx {
    TemplateCtx {
        selected_commit: Some(CommitVars {
            sha: value.into(),
            short: value.into(),
            subject: value.into(),
            author: value.into(),
        }),
        selected_branch: Some(BranchVars {
            name: value.into(),
            upstream: Some(value.into()),
        }),
        checked_out_branch: Some(BranchVars {
            name: value.into(),
            upstream: Some(value.into()),
        }),
        selected_file: Some(value.into()),
        selected_stash: Some(StashVars {
            index: 2,
            message: value.into(),
        }),
        worktree_path: Some(value.into()),
        prompt_responses: BTreeMap::from([("Answer".into(), value.into())]),
    }
}

const PATHS: &[&str] = &[
    "SelectedCommit.Sha",
    "SelectedCommit.Short",
    "SelectedCommit.Subject",
    "SelectedCommit.Author",
    "SelectedLocalCommit.Subject",
    "SelectedLocalCommit.Sha",
    "SelectedLocalCommit.Short",
    "SelectedLocalCommit.Author",
    "SelectedBranch.Name",
    "SelectedBranch.Upstream",
    "SelectedLocalBranch.Name",
    "SelectedLocalBranch.Upstream",
    "CheckedOutBranch.Name",
    "CheckedOutBranch.Upstream",
    "SelectedFile",
    "SelectedFile.Name",
    "SelectedStash.Message",
    "SelectedStashEntry.Message",
    "WorktreePath",
    "Form.Answer",
    "Prompts.Answer",
];

#[test]
fn alias_and_missing_selection_coverage_uses_the_real_compiler() {
    let mut cmd = config("");
    cmd.template_policy = None;
    for path in PATHS {
        cmd.argv = vec!["printf".into(), format!("{{{{.{path}}}}}")];
        assert_eq!(
            compile(&cmd, &context("answer")).unwrap().terminal_argv()[1],
            "answer"
        );
        assert!(compile(&cmd, &TemplateCtx::default()).is_err(), "{path}");
    }
    for path in ["SelectedStash.Index", "SelectedStashEntry.Index"] {
        cmd.argv = vec!["printf".into(), format!("{{{{.{path}}}}}")];
        assert_eq!(
            compile(&cmd, &context("answer")).unwrap().terminal_argv()[1],
            "2"
        );
        assert!(compile(&cmd, &TemplateCtx::default()).is_err());
    }
}

#[test]
fn cumulative_and_quote_amplification_budgets_fail_during_construction() {
    let mut cmd = config("");
    cmd.template_policy = None;
    cmd.argv = std::iter::once("printf".into())
        .chain(std::iter::repeat_n("{{.SelectedFile}}".into(), 255))
        .collect();
    assert!(compile(&cmd, &context(&"x".repeat(1024 * 1024))).is_err());
    let cmd = config("printf '%s' {{.SelectedFile}}");
    assert!(compile(&cmd, &context(&"'".repeat(300_000))).is_err());
}

#[test]
fn argv_size_limit_counts_quotes_for_a_leading_equals_argument() {
    let mut cmd = config("");
    cmd.template_policy = None;
    cmd.argv = vec!["printf".into(), "{{.SelectedFile}}".into()];
    let value_len = 1024 * 1024 - "printf".len() - 1;
    assert!(compile(&cmd, &context(&format!("={}", "x".repeat(value_len - 1)))).is_err());
}

#[test]
fn every_data_family_is_inert_across_modes_and_transport_projections() {
    let dir = tempfile::tempdir().unwrap();
    let sentinel = dir.path().join("must-not-exist");
    let payload = format!(
        "spaces ' \" ; touch {} ; $(touch {}) `touch {}`\n > {}",
        sentinel.display(),
        sentinel.display(),
        sentinel.display(),
        sentinel.display()
    );
    let ctx = context(&payload);
    let path = dir.path().to_str().unwrap();
    let locations = [
        GitLoc::Local(dir.path().into()),
        GitLoc::Remote {
            ssh: SshTarget::plain("fixture.invalid".into(), 22, false),
            path: path.into(),
        },
        GitLoc::Provider {
            control_prefix: vec!["fixture-provider".into()],
            path: path.into(),
        },
    ];
    for name in PATHS {
        for output in [
            GitCmdOutput::Popup,
            GitCmdOutput::None,
            GitCmdOutput::Terminal,
        ] {
            for argv in [false, true] {
                let mut cmd = config(&format!("printf '%s' {{{{.{name}}}}}"));
                cmd.output = output;
                if argv {
                    cmd.command.clear();
                    cmd.template_policy = None;
                    cmd.argv = vec!["printf".into(), "%s".into(), format!("{{{{.{name}}}}}")];
                }
                let expanded = compile(&cmd, &ctx).unwrap();
                assert!(!format!("{expanded:?}").contains(&payload));
                for loc in &locations {
                    let mut process = expanded.command(loc);
                    let result = if output == GitCmdOutput::Terminal {
                        let argv = expanded.terminal_argv();
                        std::process::Command::new(&argv[0])
                            .args(&argv[1..])
                            .output()
                            .unwrap()
                    } else if matches!(loc, GitLoc::Local(_)) {
                        process.output().unwrap()
                    } else {
                        // Execute the exact remote payload locally; never start SSH/provider.
                        let script = if output == GitCmdOutput::Terminal {
                            expanded.shell_script()
                        } else {
                            process.get_args().last().unwrap().to_str().unwrap().into()
                        };
                        std::process::Command::new("sh")
                            .args(["-c", &script])
                            .output()
                            .unwrap()
                    };
                    assert!(result.status.success(), "{name} {output:?}");
                    assert_eq!(result.stdout, payload.as_bytes(), "{name} {output:?}");
                    assert!(!sentinel.exists());
                }
            }
        }
    }
}

#[test]
fn production_remote_projection_keeps_hostile_values_literal_under_fish() {
    let Some(fish) = crate::util::which_path("fish") else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let sentinel = temp.path().join("must-not-exist");
    let value = format!("\\';touch {};#", sentinel.display());
    let ctx = context(&value);
    let loc = GitLoc::Remote {
        ssh: SshTarget::plain("example-host".into(), 22, false),
        path: temp.path().to_string_lossy().into_owned(),
    };

    let mut safe = config("printf '%s' {{.SelectedCommit.Subject}}");
    safe.output = GitCmdOutput::None;
    let mut argv = config("");
    argv.output = GitCmdOutput::None;
    argv.template_policy = None;
    argv.argv = vec![
        "printf".into(),
        "%s".into(),
        "{{.SelectedCommit.Subject}}".into(),
    ];

    for command in [safe, argv] {
        let expanded = compile(&command, &ctx).unwrap();
        let projected = expanded.command(&loc);
        let remote_command = projected.get_args().last().expect("remote wrapper");
        let output = std::process::Command::new(&fish)
            .arg("-c")
            .arg(remote_command)
            .output()
            .expect("run production projection through fish");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout.as_slice(), value.as_bytes());
        assert!(!sentinel.exists(), "shell injection created the sentinel");
    }
}

#[test]
fn shell_contexts_are_conservatively_refused() {
    for script in [
        "echo '{{.SelectedFile}}'",
        "echo \"{{.SelectedFile}}\"",
        "echo >{{.SelectedFile}}",
        "echo > {{.SelectedFile}}",
        "X={{.SelectedFile}} echo",
        "echo x{{.SelectedFile}}",
        "echo {{.SelectedFile}}x",
        "echo {{.SelectedFile}};",
        "f() { echo {{.SelectedFile}}; }",
        "cat <<EOF\n{{.SelectedFile}}\nEOF",
        "echo # {{.SelectedFile}}",
        "echo $(printf {{.SelectedFile}})",
        "echo `printf {{.SelectedFile}}`",
        "echo $(({{.SelectedFile}}))",
        "echo \\\n{{.SelectedFile}}",
        "{{.SelectedFile}}",
        "printf x ; {{.SelectedFile}}",
        "printf x\n{{.SelectedFile}}",
        "if {{.SelectedFile}} ; then true ; fi",
    ] {
        assert!(
            compile(&config(script), &context("unsafe")).is_err(),
            "{script}"
        );
    }
    assert!(
        compile(
            &config("printf '%s' {{.SelectedFile}} ; printf done"),
            &context("safe")
        )
        .is_ok()
    );
}

#[test]
fn legacy_migration_and_errors_do_not_echo_values() {
    let mut cmd = config("printf '%s' {{.SelectedFile}}");
    cmd.template_policy = None;
    let errors = validate_commands(&[cmd.clone()]);
    assert_eq!(errors.len(), 1);
    assert!(errors[0].starts_with("git_commands[0]:"));
    assert!(compile(&cmd, &context("secret")).is_err());
    cmd.command = "printf '%s' \"$HOME\"".into();
    assert_eq!(
        compile(&cmd, &context("secret")).unwrap().shell_script(),
        cmd.command
    );
    cmd = config("printf '%s' {{.Form.SENSITIVE_UNKNOWN_KEY}}");
    let error = compile(&cmd, &TemplateCtx::default()).unwrap_err();
    assert!(!format!("{error} {error:?}").contains("SENSITIVE_UNKNOWN_KEY"));
    cmd.command = "printf '%s' {{.SelectedFile | SENSITIVE_FILTER}}".into();
    assert!(!validate_commands(&[cmd])[0].contains("SENSITIVE_FILTER"));
}

#[test]
fn raw_requires_both_explicit_policy_and_filter() {
    let mut cmd = config("printf '%s' {{.SelectedFile | dangerously_unquoted_shell}}");
    assert!(compile(&cmd, &context("raw")).is_err());
    cmd.template_policy = Some("dangerously_allow_raw".into());
    let raw = compile(&cmd, &context("raw ; printf INJECTION")).unwrap();
    assert!(raw.shell_script().contains("raw ; printf INJECTION"));
    cmd.command = "printf '%s' {{.SelectedFile}}".into();
    assert!(
        compile(&cmd, &context("safe ; printf nope"))
            .unwrap()
            .shell_script()
            .contains("'safe ; printf nope'")
    );
    cmd.command.clear();
    cmd.argv = vec![
        "printf".into(),
        "{{.SelectedFile | dangerously_unquoted_shell}}".into(),
    ];
    cmd.template_policy = None;
    assert!(compile(&cmd, &context("raw")).is_err());
}

#[test]
fn invalid_and_oversized_values_fail_without_partial_program() {
    let huge = TemplateCtx {
        selected_file: Some("x".repeat(2 * 1024 * 1024)),
        ..Default::default()
    };
    assert!(matches!(
        resolve(".SelectedFile", &huge).unwrap(),
        std::borrow::Cow::Borrowed(_)
    ));
    assert!(compile(&config("printf '%s' {{.SelectedFile}}"), &huge).is_err());
    for value in ["contains\0nul".into(), "x".repeat(1024 * 1024 + 1)] {
        assert!(compile(&config("printf '%s' {{.SelectedFile}}"), &context(&value)).is_err());
    }
    for script in [
        "echo {{",
        "echo {{ }}",
        "echo {{.Unknown}}",
        "echo {{.SelectedFile | unknown}}",
    ] {
        assert!(compile(&config(script), &context("secret")).is_err());
    }
}

#[test]
fn strict_validation_rejects_only_the_command_not_config_deserialization() {
    let body = "[sandbox]\nenabled = true\nnetwork = 'none'\n[[git_commands]]\nkey='x'\ncommand='echo {{.SelectedFile}}'\n";
    let cfg: crate::config::Config = toml::from_str(body).unwrap();
    assert_eq!(cfg.git_commands.len(), 1);
    assert!(cfg.sandbox.enabled);
    assert_eq!(cfg.sandbox.network, crate::config::Network::None);
    assert!(
        crate::config_validate::validate_str(body)
            .iter()
            .any(|e| e.contains("git_commands[0]") && e.contains("legacy"))
    );
}

#[test]
fn changed_commands_are_rejected_before_write_and_unrelated_repairs_remain_possible() {
    let legacy = "[[git_commands]]\nkey='x'\ncommand='echo {{.SelectedFile}}'\n";
    let safe = "[[git_commands]]\nkey='x'\nargv=['printf', '%s', '{{.SelectedFile}}']\n";
    assert!(validate_write("", legacy).is_err());
    assert!(validate_write(legacy, safe).is_ok());
    assert!(validate_write(legacy, &format!("[pr]\nttl_secs=33\n{legacy}")).is_ok());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    assert!(
        crate::config_write::set_key(&path, "git_commands", "sensitive invalid definition")
            .is_err()
    );
    assert!(!path.exists());
    let original = format!("# retain policy\n[sandbox]\nnetwork='none'\n{legacy}");
    std::fs::write(&path, &original).unwrap();
    let error = crate::config_write::set_key(&path, "git_commands", "sensitive invalid definition")
        .unwrap_err();
    assert!(!error.to_string().contains("sensitive"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    crate::config_write::set_key(&path, "pr.ttl_secs", "33").unwrap();
    let body = std::fs::read_to_string(&path).unwrap();
    let cfg: crate::config::Config = toml::from_str(&body).unwrap();
    assert_eq!(cfg.pr.ttl_secs, 33);
    assert_eq!(cfg.sandbox.network, crate::config::Network::None);
    assert!(compile(&cfg.git_commands[0], &context("secret")).is_err());
}

#[test]
fn carriage_return_and_form_feed_do_not_separate_shell_words() {
    // `sh` keeps CR and FF inside a word, so these would glue the quoted
    // value onto the command name or the previous argument.
    for script in [
        "printf\r{{.SelectedFile}}",
        "printf\x0c{{.SelectedFile}}",
        "printf '%s' x\r{{.SelectedFile}}",
        "printf '%s' {{.SelectedFile}}\rx",
    ] {
        assert!(
            compile(&config(script), &context("value")).is_err(),
            "{script:?}"
        );
    }
    let ok = compile(&config("printf '%s'\t{{.SelectedFile}}"), &context("v")).unwrap();
    assert_eq!(ok.shell_script(), "printf '%s'\tv");
}

#[test]
fn write_admission_checks_only_added_or_edited_definitions() {
    let a = "[[git_commands]]\nkey='a'\ncommand='echo {{.SelectedFile}}'\n";
    let b = "[[git_commands]]\nkey='b'\ncommand='echo {{.SelectedBranch.Name}}'\n";
    let safe = "[[git_commands]]\nkey='s'\nargv=['printf', '%s', '{{.SelectedFile}}']\n";
    // Deleting one unmigrated legacy command keeps the other unchanged.
    assert!(validate_write(&format!("{a}{b}"), a).is_ok());
    // Adding a valid command beside an unchanged legacy one.
    assert!(validate_write(a, &format!("{a}{safe}")).is_ok());
    // A new or edited invalid definition is still refused, by its index.
    let error = validate_write(a, &format!("{a}{b}")).unwrap_err();
    assert!(error.starts_with("git_commands[1]:"), "{error}");
    assert!(!error.contains("git_commands[0]"), "{error}");
    let edited = "[[git_commands]]\nkey='a'\ncommand='echo x {{.SelectedFile}}'\n";
    assert!(validate_write(a, edited).is_err());
}

#[test]
fn write_admission_matches_retained_definitions_only_once() {
    let legacy = "[[git_commands]]\nkey='x'\ncommand='echo {{.SelectedFile}}'\n";
    let duplicated = format!("{legacy}{legacy}");

    let error = validate_write(legacy, &duplicated).unwrap_err();

    assert!(error.starts_with("git_commands[1]:"), "{error}");
}
#[test]
fn leading_dash_selection_cannot_become_an_option() {
    // A tracked file named like an option must reach the program as a path.
    let hostile = "--output=owned";
    let ctx = context(hostile);
    let mut argv = config("");
    argv.template_policy = None;
    argv.argv = vec![
        "git".into(),
        "add".into(),
        "{{.SelectedFile}}".into(),
        "--pathspec={{.SelectedFile.Name}}".into(),
    ];
    assert_eq!(
        compile(&argv, &ctx).unwrap().terminal_argv(),
        [
            "git",
            "add",
            "./--output=owned",
            "--pathspec=--output=owned"
        ]
    );
    let shell = compile(&config("git add {{.SelectedFile}}"), &ctx).unwrap();
    assert_eq!(shell.shell_script(), "git add ./--output=owned");

    // git refuses such a branch name, so a ref carrying one is refused too.
    for name in [
        "SelectedBranch.Name",
        "SelectedLocalBranch.Upstream",
        "CheckedOutBranch.Name",
        "CheckedOutBranch.Upstream",
    ] {
        argv.argv = vec!["git".into(), "push".into(), format!("{{{{.{name}}}}}")];
        assert!(compile(&argv, &ctx).is_err(), "{name}");
        let shell = config(&format!("git push origin {{{{.{name}}}}}"));
        assert!(compile(&shell, &ctx).is_err(), "{name}");
        // Embedded after literal text the value cannot start an option.
        argv.argv = vec![
            "git".into(),
            "log".into(),
            format!("origin/{{{{.{name}}}}}"),
        ];
        assert!(compile(&argv, &ctx).is_ok(), "{name}");
    }

    // Free text keeps its bytes: `git commit -m {{subject}}` needs them.
    argv.argv = vec![
        "git".into(),
        "commit".into(),
        "-m".into(),
        "{{.SelectedCommit.Subject}}".into(),
    ];
    assert_eq!(compile(&argv, &ctx).unwrap().terminal_argv()[3], hostile);
    // Ordinary paths and branches are untouched.
    let plain = compile(&config("git add {{.SelectedFile}}"), &context("a-b")).unwrap();
    assert_eq!(plain.shell_script(), "git add a-b");
}

#[test]
fn empty_object_names_and_paths_count_as_missing_selections() {
    // The host builds the context from panel state that starts out empty (no
    // repository, a read still in flight): `Some("")` is not a selection.
    let mut cmd = config("");
    cmd.template_policy = None;
    for path in [
        "SelectedCommit.Sha",
        "SelectedLocalCommit.Short",
        "SelectedBranch.Name",
        "SelectedLocalBranch.Upstream",
        "CheckedOutBranch.Name",
        "CheckedOutBranch.Upstream",
        "SelectedFile",
        "SelectedFile.Name",
        "WorktreePath",
    ] {
        cmd.argv = vec!["printf".into(), format!("{{{{.{path}}}}}")];
        assert!(compile(&cmd, &context("")).is_err(), "argv {path}");
        let shell = config(&format!("git push origin {{{{.{path}}}}}"));
        assert!(compile(&shell, &context("")).is_err(), "shell {path}");
        assert!(compile(&shell, &context("main")).is_ok(), "shell {path}");
    }
    // Free text may be empty, and stays one (empty) argument.
    for path in [
        "SelectedCommit.Subject",
        "SelectedCommit.Author",
        "SelectedStash.Message",
        "Form.Answer",
    ] {
        cmd.argv = vec!["printf".into(), format!("{{{{.{path}}}}}")];
        let argv = compile(&cmd, &context("")).unwrap().terminal_argv();
        assert_eq!(argv, ["printf", ""], "{path}");
    }
}
