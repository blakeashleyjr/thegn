#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use thegn_core::testenv::EnvGuard;
use thegn_svc::codex_cloud_probe::{CodexCloudExecProbe, probe_codex_cloud_exec};

struct FakeCodex {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl FakeCodex {
    fn new(script: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codex");
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&path, permissions).unwrap();
        Self { _dir: dir, path }
    }

    fn on_path(&self) -> EnvGuard {
        EnvGuard::set(&[("PATH", self.path.parent().unwrap().to_str().unwrap())])
    }
}

fn fixture(version: &str, help: &str) -> FakeCodex {
    FakeCodex::new(&format!(
        r#"if [ "$#" -eq 1 ] && [ "$1" = "--version" ]; then
            printf '%s\n' '{version}'
        elif [ "$#" -eq 3 ] && [ "$1" = "exec" ] && [ "$2" = "resume" ] && [ "$3" = "--help" ]; then
            {help}
        else
            exit 64
        fi"#
    ))
}

fn supported_help() -> &'static str {
    "printf '%s\\n' '  --cloud  Resume a Cloud task' '  --json   Emit JSONL'"
}

fn probe_with(fake: &FakeCodex) -> CodexCloudExecProbe {
    let _path = fake.on_path();
    probe_codex_cloud_exec()
}

#[test]
fn rejects_codex_0174_and_accepts_0175() {
    let old = fixture("codex-cli 0.174.9", supported_help());
    let probe = probe_with(&old);
    assert!(!probe.supported);
    assert!(probe.reason.as_deref().unwrap().contains("0.175.0"));

    let current = fixture("codex-cli 0.175.0", supported_help());
    let probe = probe_with(&current);
    assert!(probe.supported);
    assert_eq!(probe.version.as_deref(), Some("0.175.0"));
}

#[test]
fn requires_option_declarations_and_rejects_cloud_prefix_matches() {
    let fake = fixture(
        "codex-cli 0.176.1",
        "printf '%s\\n' '  --cloud_task  A different switch' '  --json is replaced by --output'",
    );
    let probe = probe_with(&fake);
    assert!(!probe.supported);
    let reason = probe.reason.unwrap();
    assert!(reason.contains("--cloud"));
    assert!(reason.contains("--json"));
}

#[test]
fn drains_help_larger_than_a_pipe_buffer_within_capture_limit() {
    let fake = fixture(
        "codex-cli 0.176.1",
        "i=0; printf '%s\\n' '  --cloud' '  --json'; while [ \"$i\" -lt 2500 ]; do printf 'filler line for bounded pipe draining\\n'; i=$((i + 1)); done",
    );
    assert!(probe_with(&fake).supported);
}

#[test]
fn exits_wrapper_with_stdout_descendant_without_waiting_for_eof() {
    let fake = FakeCodex::new(
        r#"if [ "$#" -eq 1 ] && [ "$1" = "--version" ]; then
            printf '%s\\n' 'codex-cli 0.176.1'
        elif [ "$#" -eq 3 ] && [ "$1" = "exec" ] && [ "$2" = "resume" ] && [ "$3" = "--help" ]; then
            (/bin/sleep 5) &
            exit 0
        else
            exit 64
        fi"#,
    );
    let started = std::time::Instant::now();
    let probe = probe_with(&fake);
    assert!(!probe.supported);
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn preserves_prerelease_and_rejects_malformed_or_misleading_version_lines() {
    let prerelease = fixture("codex-cli 0.175.0-alpha.1", supported_help());
    let probe = probe_with(&prerelease);
    assert!(!probe.supported);
    assert_eq!(probe.version.as_deref(), Some("0.175.0-alpha.1"));

    let malformed = fixture("codex-cli 0.175preview.0", supported_help());
    assert!(!probe_with(&malformed).supported);

    let misleading = FakeCodex::new(&format!(
        "if [ \"$#\" -eq 1 ] && [ \"$1\" = \"--version\" ]; then printf '%s\\n' 'wrapper 9.9.9' 'codex-cli 0.174.9'; elif [ \"$#\" -eq 3 ] && [ \"$1\" = \"exec\" ] && [ \"$2\" = \"resume\" ] && [ \"$3\" = \"--help\" ]; then {}; else exit 64; fi",
        supported_help()
    ));
    let probe = probe_with(&misleading);
    assert!(!probe.supported);
    assert_eq!(probe.version.as_deref(), Some("0.174.9"));
}

#[test]
fn resolves_an_absolute_path_candidate_and_reports_missing_executable() {
    let fake = fixture("codex-cli 0.176.1", supported_help());
    assert!(fake.path.is_absolute());
    assert!(probe_with(&fake).supported);

    let relative_first = format!(".:{}", fake.path.parent().unwrap().display());
    {
        let _path = EnvGuard::set(&[("PATH", &relative_first)]);
        assert!(probe_codex_cloud_exec().supported);
    }

    let dir = tempfile::tempdir().unwrap();
    let probe = {
        let _path = EnvGuard::set(&[("PATH", dir.path().to_str().unwrap())]);
        probe_codex_cloud_exec()
    };
    assert!(!probe.supported);
    assert!(probe.reason.as_deref().unwrap().contains("not found"));
}

#[test]
fn reports_timeout_for_a_hung_version_command() {
    let fake = FakeCodex::new("exec /bin/sleep 5");
    let probe = probe_with(&fake);
    assert!(!probe.supported);
    assert!(probe.reason.as_deref().unwrap().contains("timed out"));
}
