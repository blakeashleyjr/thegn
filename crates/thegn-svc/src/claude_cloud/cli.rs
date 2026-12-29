//! Bounded CLI adapter for Claude Cloud.

use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde::Deserialize;

const MIN_CLAUDE_VERSION: (u64, u64, u64) = (2, 1, 0);
const OUTPUT_CAP: usize = 1024 * 1024;
const RUN_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone)]
pub struct DispatchOpts {
    pub cwd: String,
    pub claude_config_dir: String,
    /// `Some(None)` means discovery succeeded and no remote is configured.
    /// `Some(Some(url))` is the effective remote; `None` means discovery failed.
    pub remote_url: Option<Option<String>>,
    pub allow_bundle_upload: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchOutcome {
    pub session_id: String,
    pub url: String,
    /// A non-fatal CLI notice, such as starting from a fallback branch.
    pub notice: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CliResponse {
    ok: bool,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    error: String,
}

/// Start one Claude Cloud task on a blocking worker thread.
pub async fn dispatch(task: &str, opts: &DispatchOpts) -> Result<DispatchOutcome, String> {
    let task = task.to_string();
    let opts = (*opts).clone();
    tokio::task::spawn_blocking(move || dispatch_blocking(&task, &opts))
        .await
        .map_err(|_| "claude_cloud_worker_failed: dispatch worker stopped".to_string())?
}

/// Send one follow-up to an existing Claude Cloud session on a blocking worker.
pub async fn send(
    session_id: &str,
    message: &str,
    opts: &DispatchOpts,
) -> Result<DispatchOutcome, String> {
    let session_id = session_id.to_string();
    let message = message.to_string();
    let opts = (*opts).clone();
    tokio::task::spawn_blocking(move || send_blocking(&session_id, &message, &opts))
        .await
        .map_err(|_| "claude_cloud_worker_failed: follow-up worker stopped".to_string())?
}

fn dispatch_blocking(task: &str, opts: &DispatchOpts) -> Result<DispatchOutcome, String> {
    dispatch_blocking_with_path(task, opts, None)
}

fn dispatch_blocking_with_path(
    task: &str,
    opts: &DispatchOpts,
    path_override: Option<&str>,
) -> Result<DispatchOutcome, String> {
    if !opts.allow_bundle_upload {
        match opts.remote_url.as_ref() {
            Some(Some(url)) if is_github_remote(url) => {}
            Some(Some(_)) => return Err(bundle_refusal()),
            Some(None) => return Err(bundle_refusal()),
            None => {
                return Err(
                    "bundle_remote_unknown: cannot verify the repository remote; resolve it before dispatching"
                        .into(),
                );
            }
        }
    }
    check_version_with_path(opts, path_override)?;
    let output = run_claude_with_path(
        opts,
        &["-p", task, "--cloud", "--output-format", "json"],
        path_override,
    )?;
    parse_cli_output(output)
}

fn send_blocking(
    session_id: &str,
    message: &str,
    opts: &DispatchOpts,
) -> Result<DispatchOutcome, String> {
    send_blocking_with_path(session_id, message, opts, None)
}

fn send_blocking_with_path(
    session_id: &str,
    message: &str,
    opts: &DispatchOpts,
    path_override: Option<&str>,
) -> Result<DispatchOutcome, String> {
    check_version_with_path(opts, path_override)?;
    let output = run_claude_with_path(
        opts,
        &[
            "-p",
            message,
            "--cloud",
            session_id,
            "--output-format",
            "json",
        ],
        path_override,
    )?;
    parse_cli_output(output)
}

fn bundle_refusal() -> String {
    "bundle_upload_refused: this checkout is not GitHub-backed; allow bundle upload or use GitHub"
        .into()
}

fn check_version_with_path(opts: &DispatchOpts, path_override: Option<&str>) -> Result<(), String> {
    let output = run_claude_with_path(opts, &["--version"], path_override)?;
    if !output.success {
        let mapped = super::errors::map_error(&format!("{}\n{}", output.stdout, output.stderr));
        return Err(format!("{}: {}", mapped.code, mapped.fix));
    }
    let version = parse_version(&output.stdout).ok_or_else(|| {
        "claude_version_unrecognized: could not parse `claude --version` output".to_string()
    })?;
    if version < MIN_CLAUDE_VERSION {
        return Err(format!(
            "claude_version_too_old: Claude {}.{}.{} or newer is required; update Claude Code",
            MIN_CLAUDE_VERSION.0, MIN_CLAUDE_VERSION.1, MIN_CLAUDE_VERSION.2
        ));
    }
    Ok(())
}

struct CliOutput {
    stdout: String,
    stderr: String,
    success: bool,
}

fn run_claude_with_path(
    opts: &DispatchOpts,
    args: &[&str],
    path_override: Option<&str>,
) -> Result<CliOutput, String> {
    if !cfg!(unix) {
        return Err(
            "claude_cloud_unsupported: Claude Cloud CLI dispatch requires a Unix login shell"
                .into(),
        );
    }
    let shell = thegn_core::util::shell();
    let shell_name = std::path::Path::new(&shell)
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default();
    let program = if shell_name == "fish" {
        "exec claude $argv"
    } else {
        "exec claude \"$@\""
    };
    let mut child = Command::new(&shell);
    if shell_name == "fish" {
        child.args(["-l", "-c", program]).args(args);
    } else {
        child.args(["-l", "-c", program, "claude-cloud"]).args(args);
    }
    child
        .current_dir(&opts.cwd)
        .env("CLAUDE_CONFIG_DIR", &opts.claude_config_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = path_override {
        child.env("PATH", path);
    }
    if !opts.allow_bundle_upload {
        child.env_remove("CCR_FORCE_BUNDLE");
    }
    for var in thegn_core::util::GIT_ENV_VARS {
        child.env_remove(var);
    }
    let limits = thegn_proc::Limits {
        timeout: RUN_TIMEOUT,
        quiesce_after_leader: Some(Duration::from_secs(2)),
        term_grace: Duration::from_secs(1),
        kill_settle: Duration::from_secs(2),
        reader_grace: Duration::from_secs(1),
        stdout: thegn_proc::Stream::Tail { cap: OUTPUT_CAP },
        stderr: thegn_proc::Stream::Tail { cap: OUTPUT_CAP },
        aggregate_tail_cap: Some(OUTPUT_CAP),
        idle_output: None,
        ..thegn_proc::Limits::silent(RUN_TIMEOUT)
    };
    let run = thegn_proc::run(&mut child, &limits, &AtomicBool::new(false));
    let output = CliOutput {
        stdout: String::from_utf8_lossy(&run.stdout.bytes).into_owned(),
        stderr: String::from_utf8_lossy(&run.stderr.bytes).into_owned(),
        success: run.success(),
    };
    Ok(output)
}

fn parse_cli_output(output: CliOutput) -> Result<DispatchOutcome, String> {
    let parsed = parse_response(&output.stdout, &output.stderr);
    if output.success || parsed.is_ok() {
        return parsed;
    }
    let diagnostic = format!("{}\n{}", output.stdout, output.stderr);
    let mapped = super::errors::map_error(&diagnostic);
    if mapped.code == "claude_cloud_failed" {
        parsed
    } else {
        Err(format!("{}: {}", mapped.code, mapped.fix))
    }
}

fn parse_response(stdout: &str, stderr: &str) -> Result<DispatchOutcome, String> {
    let response: CliResponse = match serde_json::from_str(stdout) {
        Ok(response) => response,
        Err(_) => {
            let diagnostic = format!("{}\n{}", stdout, stderr);
            let mapped = super::errors::map_error(&diagnostic);
            if mapped.code != "claude_cloud_failed" {
                return Err(format!("{}: {}", mapped.code, mapped.fix));
            }
            return Err(
                "claude_response_invalid: Claude did not return a valid JSON response".into(),
            );
        }
    };
    if !response.ok {
        let diagnostic = if response.error.is_empty() {
            format!("{}\n{}", stdout, stderr)
        } else {
            response.error
        };
        let mapped = super::errors::map_error(&diagnostic);
        return Err(format!("{}: {}", mapped.code, mapped.fix));
    }
    if response.session_id.trim().is_empty() || response.url.trim().is_empty() {
        return Err("claude_response_incomplete: response omitted the session id or URL".into());
    }
    let notice_text = format!("{}\n{}", stdout, stderr);
    let notice = has_bundle_notice(&notice_text).then(|| {
        "Claude reported a repository upload or branch fallback; review the session starting point before relying on local changes.".to_string()
    });
    Ok(DispatchOutcome {
        session_id: response.session_id,
        url: response.url,
        notice,
    })
}

fn is_github_remote(remote: &str) -> bool {
    let remote = remote.trim().to_ascii_lowercase();
    remote == "github.com"
        || remote.starts_with("https://github.com/")
        || remote.starts_with("http://github.com/")
        || remote.starts_with("ssh://git@github.com/")
        || remote.starts_with("git@github.com:")
}

fn has_bundle_notice(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("not uploading this working tree")
        || lower.contains("left on this machine")
        || lower.contains("branch ") && lower.contains(" is not on github")
}

fn parse_version(output: &str) -> Option<(u64, u64, u64)> {
    let digits = output
        .split(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .find(|part| part.matches('.').count() >= 2)?;
    let mut parts = digits.split('.');
    Some((
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        CliOutput, DispatchOpts, bundle_refusal, dispatch_blocking, dispatch_blocking_with_path,
        has_bundle_notice, is_github_remote, parse_cli_output, parse_response, parse_version,
        send_blocking_with_path,
    };
    use std::fs;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn response_parser_preserves_identity_with_safe_notice_or_maps_errors() {
        let outcome = parse_response(
            r#"{"ok":true,"session_id":"s1","url":"https://example.test/s1"}"#,
            "Left on this machine",
        )
        .unwrap();
        assert_eq!(outcome.session_id, "s1");
        assert!(outcome.notice.is_some());
        assert!(
            parse_response(
                r#"{"ok":false,"session_id":"s1","error":"Session not found"}"#,
                ""
            )
            .unwrap_err()
            .starts_with("session_not_found:")
        );
    }

    #[test]
    fn nonzero_cli_result_uses_both_streams_and_preserves_created_session() {
        let success = parse_cli_output(CliOutput {
            stdout: r#"{"ok":true,"session_id":"s2","url":"https://example.test/s2"}"#.into(),
            stderr: "Branch local is not on GitHub".into(),
            success: false,
        })
        .unwrap();
        assert_eq!(success.session_id, "s2");
        assert!(success.notice.is_some());

        assert!(
            parse_cli_output(CliOutput {
                stdout: r#"{"ok":false,"error":"Session not found"}"#.into(),
                stderr: String::new(),
                success: false,
            })
            .unwrap_err()
            .starts_with("session_not_found:")
        );
    }

    #[test]
    fn fake_cli_round_trips_task_and_follow_up_arguments_through_login_shell() {
        if !cfg!(unix) {
            return;
        }
        let config = "/tmp/claude-profile";
        let task = r#"task with 'quotes', \slashes\ and $dollars"#;
        let expected_dispatch = ["-p", task, "--cloud", "--output-format", "json"];
        let fixture = fake_cli_fixture("2.1.0", config, &expected_dispatch);
        let shell = fixture.login_shell();
        let opts = fixture_opts(&fixture, config);
        let outcome = dispatch_blocking_with_path(task, &opts, Some(&fixture.path)).unwrap();
        assert_eq!(outcome.session_id, "fixture-session");
        fs::remove_dir_all(&fixture.directory).unwrap();
        drop(shell);

        let message = "follow-up with 'quotes' and \\";
        let expected_send = [
            "-p",
            message,
            "--cloud",
            "session-existing",
            "--output-format",
            "json",
        ];
        let fixture = fake_cli_fixture("2.1.0", config, &expected_send);
        let _shell = fixture.login_shell();
        let opts = fixture_opts(&fixture, config);
        let outcome =
            send_blocking_with_path("session-existing", message, &opts, Some(&fixture.path))
                .unwrap();
        assert_eq!(outcome.session_id, "fixture-session");
        fs::remove_dir_all(&fixture.directory).unwrap();
    }

    #[test]
    fn fake_cli_version_rejection_stops_before_cloud_invocation() {
        if !cfg!(unix) {
            return;
        }
        let fixture = fake_cli_fixture("2.0.0", "/tmp/claude-profile", &[]);
        let _shell = fixture.login_shell();
        let opts = fixture_opts(&fixture, "/tmp/claude-profile");
        assert!(
            dispatch_blocking_with_path("task", &opts, Some(&fixture.path))
                .unwrap_err()
                .starts_with("claude_version_too_old:")
        );
        fs::remove_dir_all(&fixture.directory).unwrap();
    }

    struct FakeCliFixture {
        directory: std::path::PathBuf,
        path: String,
    }

    impl FakeCliFixture {
        fn login_shell(&self) -> thegn_core::testenv::EnvGuard {
            let shell = self.directory.join("sh").display().to_string();
            thegn_core::testenv::EnvGuard::mutate_pairs(&[("SHELL", Some(&shell))])
        }
    }

    fn fixture_opts(fixture: &FakeCliFixture, config: &str) -> DispatchOpts {
        DispatchOpts {
            cwd: fixture.directory.display().to_string(),
            claude_config_dir: config.to_string(),
            remote_url: Some(Some("https://github.com/example/repo".to_string())),
            allow_bundle_upload: false,
        }
    }

    fn fake_cli_fixture(version: &str, config: &str, expected: &[&str]) -> FakeCliFixture {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory =
            std::env::temp_dir().join(format!("thegn-fake-claude-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let binary = directory.join("claude");
        let mut script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then printf '%s\\n' {}; exit 0; fi\n",
            shell_literal(version)
        );
        script.push_str(&format!("test \"$#\" -eq {} || exit 31\n", expected.len()));
        for (index, argument) in expected.iter().enumerate() {
            script.push_str(&format!(
                "test \"${}\" = {} || exit 32\n",
                index + 1,
                shell_literal(argument)
            ));
        }
        script.push_str(&format!(
            "test \"$CLAUDE_CONFIG_DIR\" = {} || exit 33\nprintf '%s\\n' '{{\"ok\":true,\"session_id\":\"fixture-session\",\"url\":\"https://example.test/fixture-session\"}}'\n",
            shell_literal(config)
        ));
        fs::write(&binary, script).unwrap();
        // Stands in for the user's login shell without reading any profile: a
        // real one may put an installed `claude` first and dispatch for real.
        let shell = directory.join("sh");
        fs::write(
            &shell,
            "#!/bin/sh\n[ \"$1\" = -l ] || exit 34\nshift\nexec /bin/sh \"$@\"\n",
        )
        .unwrap();
        let status = Command::new("chmod")
            .arg("700")
            .arg(&binary)
            .arg(&shell)
            .status()
            .unwrap();
        assert!(status.success());
        FakeCliFixture {
            path: directory.display().to_string(),
            directory,
        }
    }

    fn shell_literal(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }

    #[test]
    fn version_floor_parser_reads_semver_and_rejects_malformed_output() {
        assert_eq!(parse_version("2.1.4 (Claude Code)"), Some((2, 1, 4)));
        assert_eq!(parse_version("Claude Code"), None);
    }

    #[test]
    fn bundle_guard_rejects_absent_and_unknown_remotes_before_spawning() {
        let opts = DispatchOpts {
            cwd: "/missing".into(),
            claude_config_dir: "/missing".into(),
            remote_url: Some(None),
            allow_bundle_upload: false,
        };
        assert_eq!(
            dispatch_blocking("task", &opts).unwrap_err(),
            bundle_refusal()
        );
        let unknown = DispatchOpts {
            remote_url: None,
            ..opts
        };
        assert!(
            dispatch_blocking("task", &unknown)
                .unwrap_err()
                .starts_with("bundle_remote_unknown:")
        );
    }

    #[test]
    fn bundle_guard_accepts_github_remote_spellings_and_recognizes_notices() {
        assert!(is_github_remote("git@github.com:owner/repo.git"));
        assert!(is_github_remote("https://github.com/owner/repo"));
        assert!(!is_github_remote("https://example.test/owner/repo"));
        assert!(has_bundle_notice("Not uploading this working tree"));
        assert!(has_bundle_notice("Left on this machine"));
        assert!(has_bundle_notice("Branch dev is not on GitHub"));
    }
}
