//! Bounded local probe for the Codex Cloud exec/resume CLI surface.

use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const CAPTURE_LIMIT: usize = 256 * 1024;
const MIN_VERSION: (u64, u64, u64) = (0, 175, 0);

/// Result of checking whether the local Codex CLI exposes Cloud exec resume.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodexCloudExecProbe {
    /// Whether the minimum supported version and both required options exist.
    pub supported: bool,
    /// The parsed CLI version, when `codex --version` returned one.
    pub version: Option<String>,
    /// Why the surface is unavailable, or `None` when it is supported.
    pub reason: Option<String>,
}

impl CodexCloudExecProbe {
    /// A stable doctor JSON object for this probe result.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "supported": self.supported,
            "version": self.version,
            "reason": self.reason,
        })
    }

    /// Human-readable status shared with the doctor text report.
    pub fn summary(&self) -> String {
        if self.supported {
            match &self.version {
                Some(version) => format!("available (Codex {version})"),
                None => "available".to_string(),
            }
        } else {
            format!(
                "unavailable — {}",
                self.reason
                    .as_deref()
                    .unwrap_or("Codex Cloud exec resume is unavailable")
            )
        }
    }
}

/// Probe the `codex` executable on PATH using only local version and help commands.
pub fn probe_codex_cloud_exec() -> CodexCloudExecProbe {
    probe_codex_cloud_exec_with_path(std::env::var_os("PATH").as_deref())
}

fn probe_codex_cloud_exec_with_path(path: Option<&std::ffi::OsStr>) -> CodexCloudExecProbe {
    let Some(binary) = resolve_codex_on_path(path) else {
        return unavailable(None, "codex executable not found on PATH");
    };
    probe_codex_cloud_exec_at(&binary, path)
}

fn unavailable(version: Option<String>, reason: impl Into<String>) -> CodexCloudExecProbe {
    CodexCloudExecProbe {
        supported: false,
        version,
        reason: Some(reason.into()),
    }
}

pub(crate) fn resolve_codex_on_path(path: Option<&std::ffi::OsStr>) -> Option<std::path::PathBuf> {
    let path = path?;
    for directory in std::env::split_paths(path) {
        // Do not let an empty or relative PATH component select a worktree-local executable.
        if !directory.is_absolute() {
            continue;
        }
        let candidate = directory.join(format!("codex{}", std::env::consts::EXE_SUFFIX));
        if std::fs::metadata(&candidate).is_ok_and(|metadata| {
            metadata.is_file() && crate::plugin::platform::is_executable_file(&metadata)
        }) && let Ok(absolute) = candidate.canonicalize()
        {
            return Some(absolute);
        }
    }
    None
}

fn probe_codex_cloud_exec_at(
    binary: &std::path::Path,
    path: Option<&std::ffi::OsStr>,
) -> CodexCloudExecProbe {
    let version_output = match run_bounded(binary, &["--version"], path) {
        Ok(output) => output,
        Err(error) => return unavailable(None, error),
    };
    let version_text = String::from_utf8_lossy(&version_output.stdout);
    let Some(parsed_version) = parse_version(&version_text) else {
        return unavailable(
            None,
            "could not parse Codex CLI version from codex --version",
        );
    };
    if parsed_version.numbers < MIN_VERSION || parsed_version.prerelease {
        return unavailable(
            Some(parsed_version.text),
            "Codex CLI 0.175.0 or newer is required for Cloud exec resume",
        );
    }

    let version = parsed_version.text;
    let help_output = match run_bounded(binary, &["exec", "resume", "--help"], path) {
        Ok(output) => output,
        Err(error) => return unavailable(Some(version), error),
    };
    let help = String::from_utf8_lossy(&help_output.stdout);
    let missing = ["--cloud", "--json"]
        .into_iter()
        .filter(|option| !declares_option(&help, option))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return unavailable(
            Some(version),
            format!(
                "Codex exec resume help is missing required option(s): {}",
                missing.join(", ")
            ),
        );
    }

    CodexCloudExecProbe {
        supported: true,
        version: Some(version),
        reason: None,
    }
}

fn declares_option(help: &str, option: &str) -> bool {
    help.lines().any(|line| {
        let declaration = line.trim_start();
        if !declaration.starts_with('-') {
            return false;
        }
        let syntax = declaration
            .split_once("  ")
            .map_or(declaration, |(head, _)| head);
        let mut tokens = syntax.split_whitespace();
        let Some(first) = tokens.next() else {
            return false;
        };
        let first = first.trim_end_matches(',');
        if first == option {
            return tokens.next().is_none_or(|argument| {
                argument.starts_with('<')
                    || argument.starts_with('=')
                    || argument.chars().next().is_some_and(char::is_uppercase)
            });
        }
        if first
            .strip_prefix(option)
            .is_some_and(|suffix| suffix.starts_with('='))
        {
            return true;
        }
        if first.starts_with('-') && first.len() == 2 {
            return tokens
                .next()
                .is_some_and(|token| token.trim_end_matches(',') == option);
        }
        false
    })
}

fn run_bounded(
    binary: &std::path::Path,
    args: &[&str],
    path: Option<&std::ffi::OsStr>,
) -> Result<std::process::Output, String> {
    use thegn_proc::{End, GroupState, Leader, Limits, Stream};

    let command = format!("codex {}", args.join(" "));
    let mut process = Command::new(binary);
    process
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(path) = path {
        process.env("PATH", path);
    }
    let limits = Limits {
        stdout: Stream::Head { cap: CAPTURE_LIMIT },
        quiesce_after_leader: Some(Duration::ZERO),
        term_grace: Duration::from_millis(100),
        reader_grace: Duration::from_millis(250),
        ..Limits::silent(PROBE_TIMEOUT)
    };
    let run = thegn_proc::run(&mut process, &limits, &AtomicBool::new(false));
    match run.end {
        End::Spawn(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err("codex executable disappeared during the probe".to_string());
        }
        End::Spawn(error) => return Err(format!("could not start {command}: {error}")),
        End::TimedOut => return Err(format!("{command} timed out")),
        End::OutputLimit(_) => return Err(format!("{command} exceeded the output safety bound")),
        End::Cancelled => return Err(format!("{command} was cancelled")),
        End::Supervise(error) => return Err(format!("could not supervise {command}: {error}")),
        End::LeaderExited => {}
    };
    if run.group != GroupState::Drained && run.group != GroupState::Terminated {
        return Err(format!("{command} process group did not settle"));
    }
    let Leader::Reaped(status) = run.leader else {
        return Err(format!("could not reap {command}"));
    };
    if !status.success() {
        return Err(format!("{command} exited with {status}"));
    }
    Ok(std::process::Output {
        status,
        stdout: run.stdout.bytes,
        stderr: run.stderr.bytes,
    })
}

struct ParsedVersion {
    text: String,
    numbers: (u64, u64, u64),
    prerelease: bool,
}

fn parse_version(output: &str) -> Option<ParsedVersion> {
    let version_line = output.lines().find(|line| {
        let mut words = line.split_whitespace();
        matches!(words.next(), Some("codex-cli" | "codex"))
    })?;
    let mut words = version_line.split_whitespace();
    words.next()?;
    let version = words.next()?;
    let core = version.split(['-', '+']).next()?;
    let mut numbers = core.split('.');
    let major: u64 = numbers.next()?.parse().ok()?;
    let minor: u64 = numbers.next()?.parse().ok()?;
    let patch: u64 = numbers.next()?.parse().ok()?;
    if numbers.next().is_some() || version.chars().any(char::is_whitespace) {
        return None;
    }
    let suffix = &version[core.len()..];
    if !suffix.is_empty()
        && (!(suffix.starts_with('-') || suffix.starts_with('+'))
            || suffix[1..].is_empty()
            || !suffix[1..]
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ".+-".contains(ch)))
    {
        return None;
    }
    let prerelease = suffix.starts_with('-');
    Some(ParsedVersion {
        text: version.to_string(),
        numbers: (major, minor, patch),
        prerelease,
    })
}

#[cfg(test)]
#[path = "../../../test/support/codex_cloud_probe.rs"]
mod tests;
