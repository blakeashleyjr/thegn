#![cfg(unix)]

use super::{CodexCloudExecProbe, probe_codex_cloud_exec_with_path};
use std::os::unix::fs::PermissionsExt as _;

fn fake_codex_in(dir: &std::path::Path, version: &str, help: &str) -> std::path::PathBuf {
    let executable = dir.join("codex");
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in\n  --version) printf '%s\\n' 'codex-cli {}' ;;\n  'exec resume --help') printf '%s\\n' '{}' ;;\n  *) exit 2 ;;\nesac\n",
        version,
        help.replace('\'', "'\\''"),
    );
    std::fs::write(&executable, script).expect("write fake codex");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("make fake codex executable");
    executable
}

fn fixture_path(dirs: &[&std::path::Path]) -> std::ffi::OsString {
    std::env::join_paths(dirs.iter().map(|directory| directory.as_os_str())).expect("fixture PATH")
}

fn probe_fixture(version: &str, help: &str) -> CodexCloudExecProbe {
    let dir = tempfile::tempdir().expect("fake codex directory");
    fake_codex_in(dir.path(), version, help);
    let path = fixture_path(&[dir.path()]);
    probe_codex_cloud_exec_with_path(Some(&path))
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

fn executable_in_path(name: &str) -> std::path::PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").expect("host PATH"))
        .map(|directory| directory.join(name))
        .find(|candidate| {
            std::fs::metadata(candidate).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .expect("required fixture command on host PATH")
}

#[test]
fn codex_cloud_probe_rejects_versions_before_0175() {
    let probe = probe_fixture("0.174.9", "--cloud\n--json\n");
    assert_text_json_decision(&probe, false);
    assert!(
        probe
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("0.175.0"))
    );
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
    assert!(
        probe
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("--cloud"))
    );
}

#[test]
fn codex_cloud_probe_requires_option_declarations_and_rejects_prefix_matches() {
    for (help, missing) in [
        ("--cloudish\n--json\n", "--cloud"),
        ("--cloud\n--json is replaced by --output\n", "--json"),
    ] {
        let probe = probe_fixture("0.176.1", help);
        assert_text_json_decision(&probe, false);
        assert!(probe.reason.as_deref().is_some_and(|r| r.contains(missing)));
    }
}

#[test]
fn codex_cloud_probe_skips_non_executable_candidate() {
    let first = tempfile::tempdir().expect("first fake codex directory");
    std::fs::write(first.path().join("codex"), "not executable").expect("write non executable");
    let second = tempfile::tempdir().expect("second fake codex directory");
    fake_codex_in(second.path(), "0.176.1", "--cloud\n--json\n");
    let path = fixture_path(&[first.path(), second.path()]);

    let probe = probe_codex_cloud_exec_with_path(Some(&path));
    assert_text_json_decision(&probe, true);
}

#[test]
fn codex_cloud_probe_reports_missing_executable() {
    let dir = tempfile::tempdir().expect("empty codex directory");
    let path = fixture_path(&[dir.path()]);
    let probe = probe_codex_cloud_exec_with_path(Some(&path));
    assert_text_json_decision(&probe, false);
    assert!(
        probe
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("not found"))
    );
}

#[test]
fn codex_cloud_probe_reports_timeout() {
    let dir = tempfile::tempdir().expect("fake codex directory");
    let sleep = executable_in_path("sleep");
    let executable = dir.path().join("codex");
    std::fs::write(
        &executable,
        format!("#!/bin/sh\nexec '{}' 5\n", sleep.display()),
    )
    .expect("write slow fake codex");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
        .expect("make fake codex executable");
    let path = fixture_path(&[dir.path()]);

    let probe = probe_codex_cloud_exec_with_path(Some(&path));
    assert_text_json_decision(&probe, false);
    assert!(
        probe
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("timed out"))
    );
}
