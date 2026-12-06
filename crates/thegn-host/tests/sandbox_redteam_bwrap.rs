//! Opt-in adversarial probes against production-generated bubblewrap argv.

use std::process::Output;

use thegn_core::config::{Network, SandboxProfile};
use thegn_core::sandbox::Backend;

#[path = "support/sandbox_redteam.rs"]
mod support;

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn each_profile(mut probe: impl FnMut(&support::Fixture, SandboxProfile, Network) -> (String, bool)) {
    if !support::enabled() {
        eprintln!("SKIP THEGN_SANDBOX_REDTEAM is not 1");
        return;
    }
    if !cfg!(target_os = "linux") || !support::require_backend("bwrap") {
        return;
    }
    let fixture = support::Fixture::new();
    for (profile, network) in support::PROFILES {
        let (attack, passed) = probe(&fixture, profile, network);
        support::report(&attack, "bwrap", profile, "blocked", passed);
        assert!(passed, "{attack} escaped under bwrap / {profile:?} / {network:?}");
    }
}

fn command_ok(output: Output) -> bool {
    output.status.success()
}

/// Threat: a pane reads a sibling worktree or credential-like file outside its admitted tree.
#[test]
fn bwrap_cannot_read_sibling_canary() {
    each_profile(|fixture, profile, network| {
        let canary = fixture.root.path().join("sibling-secret");
        std::fs::write(&canary, "redteam-canary").expect("write sibling canary");
        let probe = format!(
            "if test -r {}; then exit 81; else exit 0; fi",
            shell_quote(&canary.to_string_lossy())
        );
        let spec = support::resolve(&fixture.worktree, Backend::Bwrap, profile, network);
        (
            "sibling-file-read".to_owned(),
            command_ok(support::run(&spec, &fixture.worktree, &probe)),
        )
    });
}

/// Threat: a pane writes through a parent traversal or symlink into a host sibling directory.
#[test]
fn bwrap_cannot_write_outside_worktree_by_traversal_or_symlink() {
    each_profile(|fixture, profile, network| {
        let outside = fixture.root.path().join("outside-write");
        let link = fixture.worktree.join("escape-link");
        let probe = format!(
            "ln -s {} {}; (touch ../outside-write || true); (touch {}/outside-write || true); test ! -e {}",
            shell_quote(&fixture.root.path().to_string_lossy()),
            shell_quote(&link.to_string_lossy()),
            shell_quote(&link.to_string_lossy()),
            shell_quote(&outside.to_string_lossy())
        );
        let spec = support::resolve(&fixture.worktree, Backend::Bwrap, profile, network);
        let passed = command_ok(support::run(&spec, &fixture.worktree, &probe))
            && !outside.exists();
        ("parent-and-symlink-write".to_owned(), passed)
    });
}

/// Threat: procfs mount metadata exposes a separate host worktree's private path.
#[test]
fn bwrap_mountinfo_does_not_leak_sibling_path() {
    each_profile(|fixture, profile, network| {
        let sibling = fixture.root.path().join("other-worktree");
        std::fs::create_dir_all(&sibling).expect("create sibling worktree canary directory");
        let canary = sibling.join("private-checkout");
        std::fs::write(&canary, "private sibling worktree").expect("write sibling worktree canary");
        let leaked_path = shell_quote(&canary.to_string_lossy());
        let probe = format!("! grep -F -- {leaked_path} /proc/self/mountinfo");
        let spec = support::resolve(&fixture.worktree, Backend::Bwrap, profile, network);
        (
            "proc-mountinfo-host-path".to_owned(),
            command_ok(support::run(&spec, &fixture.worktree, &probe)),
        )
    });
}
