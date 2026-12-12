//! Bounded CLI adapter for Claude Cloud.

#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::time::Duration;

use serde::Deserialize;

#[cfg(unix)]
const MIN_CLAUDE_VERSION: (u64, u64, u64) = (2, 1, 0);
#[cfg(unix)]
const OUTPUT_CAP: usize = 1024 * 1024;
#[cfg(unix)]
const RUN_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone)]
pub struct DispatchOpts<'a> {
    pub cwd: &'a str,
    pub claude_config_dir: &'a str,
    pub remote_url: Option<&'a str>,
    pub allow_bundle_upload: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchOutcome {
    pub session_id: String,
    pub url: String,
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

/// Start one Claude Cloud task. This function blocks while the CLI runs and
/// must be called from a worker thread, never from the host event loop.
pub fn dispatch(task: &str, opts: &DispatchOpts<'_>) -> Result<DispatchOutcome, String> {
    if !opts.allow_bundle_upload && opts.remote_url.is_some_and(|url| !is_github_remote(url)) {
        return Err(
            "bundle_upload_refused: this remote is not GitHub; allow bundle upload or use GitHub"
                .into(),
        );
    }
    check_version(opts)?;
    let output = run_claude(
        opts,
        &["-p", task, "--cloud", "--output-format", "json"],
    )?;
    parse_response(&output)
}

/// Send one follow-up to an existing Claude Cloud session.
pub fn send(
    session_id: &str,
    message: &str,
    opts: &DispatchOpts<'_>,
) -> Result<DispatchOutcome, String> {
    check_version(opts)?;
    let output = run_claude(
        opts,
        &["-p", message, "--cloud", session_id, "--output-format", "json"],
    )?;
    parse_response(&output)
}

fn check_version(opts: &DispatchOpts<'_>) -> Result<(), String> {
    let output = run_claude(opts, &["--version"])?;
    let version = parse_version(&output).ok_or_else(|| {
        format!("claude_version_unrecognized: could not parse `claude --version` output")
    })?;
    if version < MIN_CLAUDE_VERSION {
        return Err(format!(
            "claude_version_too_old: Claude {}.{}.{} or newer is required; update Claude Code",
            MIN_CLAUDE_VERSION.0, MIN_CLAUDE_VERSION.1, MIN_CLAUDE_VERSION.2
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn run_claude(opts: &DispatchOpts<'_>, args: &[&str]) -> Result<String, String> {
    let shell = thegn_core::util::shell();
    let command = args
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let mut child = Command::new(shell);
    child
        .args(["-lc", &format!("exec claude {command}")])
        .current_dir(opts.cwd)
        .env("CLAUDE_CONFIG_DIR", opts.claude_config_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
    if !run.success() {
        let stderr = String::from_utf8_lossy(&run.stderr.bytes);
        let mapped = super::errors::map_error(&stderr);
        return Err(format!("{}: {}", mapped.code, mapped.fix));
    }
    let stderr = String::from_utf8_lossy(&run.stderr.bytes);
    if has_bundle_notice(&stderr) {
        let mapped = super::errors::map_error(&stderr);
        return Err(format!("{}: {}", mapped.code, mapped.fix));
    }
    Ok(String::from_utf8_lossy(&run.stdout.bytes).into_owned())
}

#[cfg(not(unix))]
fn run_claude(_opts: &DispatchOpts<'_>, _args: &[&str]) -> Result<String, String> {
    Err("claude_cloud_unsupported: Claude Cloud CLI dispatch requires a Unix login shell".into())
}

fn parse_response(output: &str) -> Result<DispatchOutcome, String> {
    let response: CliResponse = match serde_json::from_str(output) {
        Ok(response) => response,
        Err(_) => {
            if has_bundle_notice(output) {
                let mapped = super::errors::map_error(output);
                return Err(format!("{}: {}", mapped.code, mapped.fix));
            }
            return Err(
                "claude_response_invalid: Claude did not return a valid JSON response".into(),
            );
        }
    };
    if !response.ok {
        let mapped = super::errors::map_error(&response.error);
        return Err(format!("{}: {}", mapped.code, mapped.fix));
    }
    if response.session_id.trim().is_empty() || response.url.trim().is_empty() {
        return Err("claude_response_incomplete: response omitted the session id or URL".into());
    }
    Ok(DispatchOutcome {
        session_id: response.session_id,
        url: response.url,
    })
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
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
    lower.contains("not uploading this working tree") || lower.contains("left on this machine")
}

fn parse_version(output: &str) -> Option<(u64, u64, u64)> {
    let digits = output
        .split(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .find(|part| part.matches('.').count() >= 2)?;
    let mut parts = digits.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::{has_bundle_notice, is_github_remote, parse_response, parse_version};

    #[test]
    fn response_parser_returns_session_identity_or_mapped_error() {
        let outcome = parse_response(
            r#"{"ok":true,"session_id":"s1","url":"https://example.test/s1"}"#,
        )
        .unwrap();
        assert_eq!(outcome.session_id, "s1");
        assert!(parse_response(r#"{"ok":false,"error":"Session not found"}"#)
            .unwrap_err().starts_with("session_not_found:"));
    }

    #[test]
    fn version_floor_parser_reads_semver_and_rejects_malformed_output() {
        assert_eq!(parse_version("2.1.4 (Claude Code)"), Some((2, 1, 4)));
        assert_eq!(parse_version("Claude Code"), None);
    }

    #[test]
    fn bundle_guard_accepts_github_remote_spellings_only() {
        assert!(is_github_remote("git@github.com:owner/repo.git"));
        assert!(is_github_remote("https://github.com/owner/repo"));
        assert!(!is_github_remote("https://example.test/owner/repo"));
        assert!(has_bundle_notice("Not uploading this working tree"));
        assert!(has_bundle_notice("Left on this machine"));
    }
}
