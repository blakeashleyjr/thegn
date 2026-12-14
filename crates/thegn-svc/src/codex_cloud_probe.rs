//! Bounded local probe for the Codex Cloud exec/resume CLI surface.

use std::ffi::OsStr;
use std::io;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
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
                self.reason.as_deref().unwrap_or("Codex Cloud exec resume is unavailable")
            )
        }
    }
}

/// Probe the `codex` executable on PATH using only local version and help commands.
pub fn probe_codex_cloud_exec() -> CodexCloudExecProbe {
    probe_codex_cloud_exec_at(OsStr::new("codex"), PROBE_TIMEOUT)
}

fn unavailable(version: Option<String>, reason: impl Into<String>) -> CodexCloudExecProbe {
    CodexCloudExecProbe {
        supported: false,
        version,
        reason: Some(reason.into()),
    }
}

fn probe_codex_cloud_exec_at(binary: &OsStr, timeout: Duration) -> CodexCloudExecProbe {
    let version_output = match run_bounded(binary, &["--version"], timeout) {
        Ok(output) => output,
        Err(ProbeError::Missing) => {
            return unavailable(None, "codex executable not found on PATH");
        }
        Err(ProbeError::Timeout(command)) => {
            return unavailable(None, format!("{command} timed out"));
        }
        Err(ProbeError::Start(error)) => {
            return unavailable(None, format!("could not start codex --version: {error}"));
        }
        Err(ProbeError::Exit(command, status)) => {
            return unavailable(None, format!("{command} exited with {status}"));
        }
    };
    let version_text = String::from_utf8_lossy(&version_output.stdout);
    let Some(parsed_version) = parse_version(&version_text) else {
        return unavailable(None, "could not parse Codex CLI version from codex --version");
    };
    if parsed_version.numbers < MIN_VERSION
        || (parsed_version.numbers == MIN_VERSION && parsed_version.prerelease)
    {
        return unavailable(
            Some(parsed_version.text),
            "Codex CLI 0.175.0 or newer is required for Cloud exec resume",
        );
    }

    let version = parsed_version.text;
    let help_output = match run_bounded(binary, &["exec", "resume", "--help"], timeout) {
        Ok(output) => output,
        Err(ProbeError::Missing) => {
            return unavailable(Some(version), "codex executable disappeared during the probe");
        }
        Err(ProbeError::Timeout(command)) => {
            return unavailable(Some(version), format!("{command} timed out"));
        }
        Err(ProbeError::Start(error)) => {
            return unavailable(
                Some(version),
                format!("could not start Codex resume help: {error}"),
            );
        }
        Err(ProbeError::Exit(command, status)) => {
            return unavailable(Some(version), format!("{command} exited with {status}"));
        }
    };
    let help = String::from_utf8_lossy(&help_output.stdout);
    let option_tokens = help
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-')
        .collect::<Vec<_>>();
    let missing = ["--cloud", "--json"]
        .into_iter()
        .filter(|option| !option_tokens.contains(option))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return unavailable(
            Some(version),
            format!("Codex exec resume help is missing required option(s): {}", missing.join(", ")),
        );
    }

    CodexCloudExecProbe {
        supported: true,
        version: Some(version),
        reason: None,
    }
}

struct ProcessOutput {
    stdout: Vec<u8>,
}

enum ProbeError {
    Missing,
    Start(io::Error),
    Timeout(String),
    Exit(String, ExitStatus),
}

fn run_bounded(
    binary: &OsStr,
    args: &[&str],
    timeout: Duration,
) -> Result<ProcessOutput, ProbeError> {
    let command = format!("codex {}", args.join(" "));
    let mut child = Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                ProbeError::Missing
            } else {
                ProbeError::Start(error)
            }
        })?;
    let started = Instant::now();
    loop {
        match child.try_wait().map_err(ProbeError::Start)? {
            Some(status) => {
                let output = child.wait_with_output().map_err(ProbeError::Start)?;
                if status.success() {
                    return Ok(ProcessOutput {
                        stdout: output.stdout,
                    });
                }
                return Err(ProbeError::Exit(command, status));
            }
            None if started.elapsed() >= timeout => {
                if let Err(error) = child.kill()
                    && error.kind() != io::ErrorKind::InvalidInput
                {
                    return Err(ProbeError::Start(error));
                }
                child.wait().map_err(ProbeError::Start)?;
                return Err(ProbeError::Timeout(command));
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
}

struct ParsedVersion {
    text: String,
    numbers: (u64, u64, u64),
    prerelease: bool,
}

fn parse_version(output: &str) -> Option<ParsedVersion> {
    output.split_whitespace().find_map(|part| {
        let start = part.find(|ch: char| ch.is_ascii_digit())?;
        let token = &part[start..];
        let mut numbers = token.splitn(3, '.');
        let major = numbers.next()?.parse().ok()?;
        let minor_part = numbers.next()?;
        let minor_end = minor_part
            .find(|ch: char| !ch.is_ascii_digit())
            .unwrap_or(minor_part.len());
        let minor = minor_part[..minor_end].parse().ok()?;
        let patch_part = numbers.next()?;
        let patch_end = patch_part
            .find(|ch: char| !ch.is_ascii_digit())
            .unwrap_or(patch_part.len());
        let patch = patch_part[..patch_end].parse().ok()?;
        let parsed = (major, minor, patch);
        let prerelease = token
            .split('+')
            .next()
            .is_some_and(|version| version.contains('-'));
        Some(ParsedVersion {
            text: format!("{major}.{minor}.{patch}"),
            numbers: parsed,
            prerelease,
        })
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::{probe_codex_cloud_exec_at, CodexCloudExecProbe};
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    fn fake_codex(script: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("codex");
        fs::write(&binary, format!("#!/bin/sh\n{script}\n")).unwrap();
        let mut permissions = fs::metadata(&binary).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&binary, permissions).unwrap();
        (dir, binary)
    }

    fn run(binary: &OsStr) -> CodexCloudExecProbe {
        probe_codex_cloud_exec_at(binary, Duration::from_millis(250))
    }

    #[test]
    fn rejects_codex_0174() {
        let (_dir, binary) = fake_codex(
            r#"if [ "$1" = "--version" ]; then
                echo 'codex-cli 0.174.9'
            else
                echo '--cloud --json'
            fi"#,
        );
        let probe = run(binary.as_os_str());
        assert!(!probe.supported);
        assert!(probe.reason.as_deref().unwrap().contains("0.175.0"));
    }

    #[test]
    fn accepts_codex_0175_with_cloud_and_json_options() {
        let (_dir, binary) = fake_codex(
            r#"if [ "$1" = "--version" ]; then
                echo 'codex-cli 0.175.0'
            else
                echo '--cloud --json'
            fi"#,
        );
        let probe = run(binary.as_os_str());
        assert!(probe.supported);
        assert_eq!(probe.version.as_deref(), Some("0.175.0"));
        assert_eq!(probe.reason, None);
    }

    #[test]
    fn rejects_newer_codex_when_a_required_option_is_missing() {
        let (_dir, binary) = fake_codex(
            r#"if [ "$1" = "--version" ]; then
                echo 'codex-cli 0.176.1'
            else
                echo '--cloud'
            fi"#,
        );
        let probe = run(binary.as_os_str());
        assert!(!probe.supported);
        assert!(probe.reason.as_deref().unwrap().contains("--json"));
    }

    #[test]
    fn reports_missing_executable() {
        let dir = tempfile::tempdir().unwrap();
        let probe = run(dir.path().join("missing-codex").as_os_str());
        assert!(!probe.supported);
        assert!(probe.reason.as_deref().unwrap().contains("not found"));
    }

    #[test]
    fn times_out_a_hung_version_command() {
        let (_dir, binary) = fake_codex("exec sleep 2");
        let probe = probe_codex_cloud_exec_at(binary.as_os_str(), Duration::from_millis(20));
        assert!(!probe.supported);
        assert!(probe.reason.as_deref().unwrap().contains("timed out"));
    }
}
