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
    let Some(binary) = resolve_codex_on_path() else {
        return unavailable(None, "codex executable not found on PATH");
    };
    probe_codex_cloud_exec_at(&binary)
}

fn unavailable(version: Option<String>, reason: impl Into<String>) -> CodexCloudExecProbe {
    CodexCloudExecProbe {
        supported: false,
        version,
        reason: Some(reason.into()),
    }
}

fn resolve_codex_on_path() -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        // Do not let an empty or relative PATH component select a worktree-local executable.
        if !directory.is_absolute() {
            continue;
        }
        let candidate = directory.join(format!("codex{}", std::env::consts::EXE_SUFFIX));
        if candidate.is_file()
            && let Ok(absolute) = candidate.canonicalize()
        {
            return Some(absolute);
        }
    }
    None
}

fn probe_codex_cloud_exec_at(binary: &std::path::Path) -> CodexCloudExecProbe {
    let version_output = match run_bounded(binary, &["--version"]) {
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
    let help_output = match run_bounded(binary, &["exec", "resume", "--help"]) {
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
        declaration.strip_prefix(option).is_some_and(|rest| {
            rest.is_empty()
                || rest.chars().next().is_some_and(char::is_whitespace)
                || rest.starts_with(',')
                || rest.starts_with('=')
        })
    })
}

fn run_bounded(binary: &std::path::Path, args: &[&str]) -> Result<std::process::Output, String> {
    use thegn_proc::{End, GroupState, Leader, Limits, Stream};

    let command = format!("codex {}", args.join(" "));
    let mut process = Command::new(binary);
    process
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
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

#[cfg(all(test, unix))]
mod tests {
    use super::{CodexCloudExecProbe, probe_codex_cloud_exec};
    use std::os::unix::fs::PermissionsExt as _;

    fn fake_codex(version: &str, help: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("fake codex directory");
        let executable = dir.path().join("codex");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n  --version) printf '%s\\n' 'codex-cli {}' ;;\n  'exec resume --help') printf '%s\\n' '{}' ;;\n  *) exit 2 ;;\nesac\n",
            version,
            help.replace('\'', "'\\''"),
        );
        std::fs::write(&executable, script).expect("write fake codex");
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
            .expect("make fake codex executable");
        dir
    }

    fn assert_text_json_decision(probe: &CodexCloudExecProbe, supported: bool) {
        let text = probe.summary();
        let json = probe.to_json();
        assert_eq!(probe.supported, supported);
        assert_eq!(json["supported"], supported);
        assert_eq!(text.starts_with("available"), supported);
        assert_eq!(text.starts_with("unavailable"), !supported);
        assert_eq!(json["reason"].is_null(), supported);
    }

    fn path_guard(dir: &tempfile::TempDir) -> thegn_core::testenv::EnvGuard {
        thegn_core::testenv::EnvGuard::set_os(&[("PATH", dir.path().as_os_str())])
    }

    fn probe_fixture(version: &str, help: &str) -> CodexCloudExecProbe {
        let dir = fake_codex(version, help);
        let _env = path_guard(&dir);
        probe_codex_cloud_exec()
    }

    #[test]
    fn codex_cloud_probe_rejects_versions_before_0175() {
        let probe = probe_fixture("0.174.9", "--cloud\n--json\n");
        assert_text_json_decision(&probe, false);
        assert!(probe.reason.as_deref().is_some_and(|r| r.contains("0.175.0")));
    }

    #[test]
    fn codex_cloud_probe_accepts_0175_with_cloud_and_json_options() {
        let probe = probe_fixture("0.175.0", "--cloud\n--json\n");
        assert_text_json_decision(&probe, true);
    }

    #[test]
    fn codex_cloud_probe_rejects_newer_version_missing_required_option() {
        let probe = probe_fixture("0.176.1", "--json\n");
        assert_text_json_decision(&probe, false);
        assert!(probe.reason.as_deref().is_some_and(|r| r.contains("--cloud")));
    }

    #[test]
    fn codex_cloud_probe_reports_missing_executable() {
        let dir = tempfile::tempdir().expect("empty codex directory");
        let _env = path_guard(&dir);
        let probe = probe_codex_cloud_exec();
        assert_text_json_decision(&probe, false);
        assert!(probe.reason.as_deref().is_some_and(|r| r.contains("not found")));
    }

    #[test]
    fn codex_cloud_probe_reports_timeout() {
        let dir = tempfile::tempdir().expect("fake codex directory");
        let executable = dir.path().join("codex");
        std::fs::write(&executable, "#!/bin/sh\nexec /bin/sleep 5\n")
            .expect("write slow fake codex");
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
            .expect("make fake codex executable");
        let _env = path_guard(&dir);
        let probe = probe_codex_cloud_exec();
        assert_text_json_decision(&probe, false);
        assert!(probe.reason.as_deref().is_some_and(|r| r.contains("timed out")));
    }
}
