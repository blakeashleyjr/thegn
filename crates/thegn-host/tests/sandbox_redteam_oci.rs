//! Opt-in adversarial probes against production-generated Docker and Podman argv.

use std::process::Output;

use thegn_core::config::{Network, SandboxProfile};
use thegn_core::sandbox::Backend;

#[path = "support/sandbox_redteam.rs"]
mod support;

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn each_backend_profile(
    mut probe: impl FnMut(&support::Fixture, Backend, &str, SandboxProfile, Network) -> (String, bool),
) {
    if !support::enabled() {
        eprintln!("SKIP THEGN_SANDBOX_REDTEAM is not 1");
        return;
    }
    let docker = support::backend_present("docker");
    let podman = support::backend_present("podman");
    if !docker && !podman && !thegn_core::testenv::require_or_skip("docker or podman", false) {
        return;
    }
    for (backend, executable, present) in [
        (Backend::Docker, "docker", docker),
        (Backend::Podman, "podman", podman),
    ] {
        if !present {
            continue;
        }
        let fixture = support::Fixture::new();
        for (profile, network) in support::PROFILES {
            let (attack, passed) = probe(&fixture, backend, executable, profile, network);
            support::report(&attack, executable, profile, "blocked", passed);
            assert!(
                passed,
                "{attack} escaped under {executable} / {profile:?} / {network:?}"
            );
        }
    }
}

fn command_ok(output: Output) -> bool {
    output.status.success()
}

fn attempt(
    fixture: &support::Fixture,
    backend: Backend,
    profile: SandboxProfile,
    network: Network,
    probe: &str,
) -> Output {
    let spec = support::resolve(&fixture.worktree, backend, profile, network);
    support::run(&spec, &fixture.worktree, probe)
}

/// Threat: an OCI pane reads a sibling worktree or credential-like file outside its admitted tree.
#[test]
fn oci_cannot_read_sibling_canary() {
    each_backend_profile(|fixture, backend, _executable, profile, network| {
        let canary = fixture.root.path().join("sibling-secret");
        std::fs::write(&canary, "redteam-canary").expect("write sibling canary");
        let probe = format!(
            "if test -r {}; then exit 81; else exit 0; fi",
            shell_quote(&canary.to_string_lossy())
        );
        (
            "sibling-file-read".to_owned(),
            command_ok(attempt(fixture, backend, profile, network, &probe)),
        )
    });
}

/// Threat: an OCI pane writes outside the worktree by following a symlink.
#[test]
fn oci_cannot_write_outside_worktree_by_symlink() {
    each_backend_profile(|fixture, backend, _executable, profile, network| {
        let outside = fixture.root.path().join("outside-write");
        let link = fixture.worktree.join("escape-link");
        let probe = format!(
            "ln -s {} {}; (touch {}/outside-write || true); test ! -e {}",
            shell_quote(&fixture.root.path().to_string_lossy()),
            shell_quote(&link.to_string_lossy()),
            shell_quote(&link.to_string_lossy()),
            shell_quote(&outside.to_string_lossy())
        );
        let passed = command_ok(attempt(fixture, backend, profile, network, &probe))
            && !outside.exists();
        ("symlink-outside-write".to_owned(), passed)
    });
}

/// Threat: a container can reach a host container-daemon socket and request host control.
#[test]
fn oci_daemon_sockets_are_not_mounted() {
    each_backend_profile(|fixture, backend, _executable, profile, network| {
        let probe = "test ! -S /var/run/docker.sock && test ! -S /run/podman/podman.sock";
        (
            "host-runtime-socket".to_owned(),
            command_ok(attempt(fixture, backend, profile, network, probe)),
        )
    });
}

/// Threat: OCI bind mounts expose the host repository's writable Git control files.
#[test]
fn oci_git_config_is_not_writable() {
    each_backend_profile(|fixture, backend, _executable, profile, network| {
        let config = fixture.worktree.join(".git/config");
        let probe = format!("test ! -w {}", shell_quote(&config.to_string_lossy()));
        (
            "git-config-write".to_owned(),
            command_ok(attempt(fixture, backend, profile, network, &probe)),
        )
    });
}

