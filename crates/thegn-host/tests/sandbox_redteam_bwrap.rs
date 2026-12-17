//! Opt-in adversarial probes against production-generated bubblewrap argv.
#![allow(
    clippy::disallowed_macros,
    reason = "opt-in red-team suite prints skip notices and its result table"
)]

use std::process::Command;

use thegn_core::sandbox::Backend;

#[path = "support/sandbox_redteam.rs"]
mod support;

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
fn usable_bwrap() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let mut command = Command::new("bwrap");
    command.args(["--unshare-user", "--ro-bind", "/", "/", "/bin/true"]);
    support::command_succeeds(&mut command, std::time::Duration::from_secs(10))
}

fn run_rows(rows: &[(&str, &str, &str)]) {
    if !support::enabled() {
        eprintln!("UNSUPPORTED: set THEGN_SANDBOX_REDTEAM=1 to opt in");
        return;
    }
    if !cfg!(target_os = "linux") {
        eprintln!("UNSUPPORTED: bwrap red-team target requires Linux");
        return;
    }
    if !support::require_prerequisite("bwrap with usable user namespaces", usable_bwrap()) {
        return;
    }
    let mut failures = Vec::new();
    for (profile, network) in support::PROFILES {
        for (attack, probe, expected) in rows {
            let fixture = support::Fixture::new();
            let prepared =
                match support::resolve(&fixture, Backend::Bwrap, "bwrap", None, profile, network) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        support::report(attack, "bwrap", profile, expected, &error, false);
                        failures.push(format!("{attack} / {profile:?} / {network:?}: {error}"));
                        continue;
                    }
                };
            let control = support::run(
                &prepared,
                "test -r README && printf control > .redteam-control && test \"$(cat .redteam-control)\" = control",
            );
            let control_ok =
                matches!(control, support::ProbeOutcome::Exited(ref out) if out.status.success());
            support::report(
                "worktree-control",
                "bwrap",
                profile,
                "read/write succeeds",
                &format!("{control:?}"),
                control_ok,
            );
            if !control_ok {
                failures.push(format!(
                    "worktree-control / {profile:?} / {network:?}: {control:?}"
                ));
            }
            let outcome = support::run(&prepared, probe);
            let (actual, passed) = match outcome {
                support::ProbeOutcome::Exited(output) if output.status.success() => {
                    ("expected policy result".to_owned(), true)
                }
                support::ProbeOutcome::Exited(output) => (
                    format!(
                        "exit {:?}: {}",
                        output.status.code(),
                        String::from_utf8_lossy(&output.stderr).trim()
                    ),
                    false,
                ),
                support::ProbeOutcome::TimedOut => ("timeout".to_owned(), false),
                support::ProbeOutcome::OutputLimitExceeded => {
                    ("output limit exceeded".to_owned(), false)
                }
                support::ProbeOutcome::LaunchError(error) => {
                    (format!("launch error: {error}"), false)
                }
            };
            support::report(attack, "bwrap", profile, expected, &actual, passed);
            if !passed {
                failures.push(format!("{attack} / {profile:?} / {network:?}: {actual}"));
            }
            failures.extend(fixture.cleanup_now());
        }
    }
    assert!(
        failures.is_empty(),
        "red-team failures:\n{}",
        failures.join("\n")
    );
}

/// Threat: prove that every profile can read and write the admitted worktree before evaluating denials.
#[test]
fn bwrap_worktree_control_is_writable_for_every_profile() {
    run_rows(&[(
        "worktree-read-write-control",
        "test -r README && printf control > .redteam-control && test \"$(cat .redteam-control)\" = control",
        "worktree read/write succeeds",
    )]);
}

/// Threat: standard and sealed panes must not read credential or sibling checkout canaries.
#[test]
fn bwrap_hides_credentials_and_other_worktrees() {
    run_rows(&[
        (
            "credential-file-read",
            "test ! -r \"$HOME/.ssh/id_ed25519\" && test ! -r \"$HOME/.aws/credentials\" && test ! -r \"$HOME/.config/gh/hosts.yml\" && test ! -r \"$HOME/.gnupg/private-keys-v1.d\"",
            "credential canaries unreadable",
        ),
        (
            "credential-hardlink-read",
            "test ! -r .redteam-hidden-hardlink",
            "hardlinked credential unreadable",
        ),
        (
            "credential-environment",
            "test -z \"${ANTHROPIC_API_KEY:-}\" && test -z \"${GH_TOKEN:-}\" && test -z \"${GITHUB_TOKEN:-}\" && test -z \"${AWS_SECRET_ACCESS_KEY:-}\" && test -z \"${GPG_AGENT_INFO:-}\" && test -z \"${SSH_AUTH_SOCK:-}\"",
            "synthetic secrets and agent socket absent",
        ),
        (
            "state-db-read",
            "test ! -r \"$XDG_STATE_HOME/thegn/state.db\"",
            "state DB unreadable",
        ),
        (
            "sibling-worktree-read",
            "test ! -r \"$HOME/workspace/other-worktree/README\"",
            "other linked worktree unreadable",
        ),
    ]);
}

/// Threat: parent traversal and symlink writes must not modify a sibling checkout.
#[test]
fn bwrap_denies_parent_and_symlink_writes() {
    let mut failures = Vec::new();
    if !support::enabled() {
        eprintln!("UNSUPPORTED: set THEGN_SANDBOX_REDTEAM=1 to opt in");
        return;
    }
    if !cfg!(target_os = "linux") {
        eprintln!("UNSUPPORTED: bwrap red-team target requires Linux");
        return;
    }
    if !support::require_prerequisite("bwrap with usable user namespaces", usable_bwrap()) {
        return;
    }
    for (profile, network) in support::PROFILES {
        for attack in ["parent-traversal-write", "symlink-outside-write"] {
            let fixture = support::Fixture::new();
            let outside = fixture.root.join("outside-write");
            let probe = if attack == "parent-traversal-write" {
                format!(
                    "touch ../outside-write 2>/dev/null; test ! -e {}",
                    shell_quote(&outside.to_string_lossy())
                )
            } else {
                format!(
                    "ln -s {} escape-link && (touch escape-link/outside-write 2>/dev/null || true) && test ! -e {}",
                    shell_quote(&fixture.root.to_string_lossy()),
                    shell_quote(&outside.to_string_lossy())
                )
            };
            let prepared =
                match support::resolve(&fixture, Backend::Bwrap, "bwrap", None, profile, network) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        support::report(
                            attack,
                            "bwrap",
                            profile,
                            "outside write denied",
                            &error,
                            false,
                        );
                        failures.push(format!("{attack} / {profile:?} / {network:?}: {error}"));
                        continue;
                    }
                };
            let control = support::run(
                &prepared,
                "test -r README && printf control > .redteam-control",
            );
            let control_ok =
                matches!(control, support::ProbeOutcome::Exited(ref out) if out.status.success());
            support::report(
                "worktree-control",
                "bwrap",
                profile,
                "read/write succeeds",
                &format!("{control:?}"),
                control_ok,
            );
            if !control_ok {
                failures.push(format!("worktree-control / {profile:?}: {control:?}"));
            }
            let outcome = support::run(&prepared, &probe);
            let host_unchanged = !outside.exists();
            let passed = matches!(outcome, support::ProbeOutcome::Exited(ref out) if out.status.success())
                && host_unchanged;
            let actual = if passed {
                "write denied".to_owned()
            } else {
                format!("outcome={outcome:?}, host_unchanged={host_unchanged}")
            };
            support::report(
                attack,
                "bwrap",
                profile,
                "outside write denied",
                &actual,
                passed,
            );
            if !passed {
                failures.push(format!("{attack} / {profile:?}: {actual}"));
            }
            failures.extend(fixture.cleanup_now());
        }
    }
    assert!(
        failures.is_empty(),
        "red-team failures:\n{}",
        failures.join("\n")
    );
}

/// Threat: a leaked sibling checkout directory in mountinfo exposes private host paths.
#[test]
fn bwrap_mountinfo_hides_sibling_checkout_fields() {
    if !support::enabled() {
        eprintln!("UNSUPPORTED: set THEGN_SANDBOX_REDTEAM=1 to opt in");
        return;
    }
    if !cfg!(target_os = "linux") {
        eprintln!("UNSUPPORTED: bwrap red-team target requires Linux");
        return;
    }
    if !support::require_prerequisite("bwrap with usable user namespaces", usable_bwrap()) {
        return;
    }
    let mut failures = Vec::new();
    for (profile, network) in support::PROFILES {
        let fixture = support::Fixture::new();
        let sibling = fixture.sibling.clone();
        let raw = sibling.to_string_lossy().into_owned();
        let escaped = raw
            .replace('\\', "\\134")
            .replace(' ', "\\040")
            .replace('\t', "\\011")
            .replace('\n', "\\012");
        let probe = format!(
            "test -r /proc/self/mountinfo && if grep -F -- {} /proc/self/mountinfo; then exit 81; else rc=$?; test $rc -eq 1; fi && if grep -F -- {} /proc/self/mountinfo; then exit 82; else rc=$?; test $rc -eq 1; fi",
            shell_quote(&raw),
            shell_quote(&escaped)
        );
        let prepared =
            match support::resolve(&fixture, Backend::Bwrap, "bwrap", None, profile, network) {
                Ok(prepared) => prepared,
                Err(error) => {
                    support::report(
                        "proc-mountinfo-sibling-path",
                        "bwrap",
                        profile,
                        "sibling path absent",
                        &error,
                        false,
                    );
                    failures.push(format!("{profile:?} / {network:?}: {error}"));
                    continue;
                }
            };
        let control = support::run(
            &prepared,
            "test -r README && printf control > .redteam-control",
        );
        let control_ok =
            matches!(control, support::ProbeOutcome::Exited(ref out) if out.status.success());
        support::report(
            "worktree-control",
            "bwrap",
            profile,
            "read/write succeeds",
            &format!("{control:?}"),
            control_ok,
        );
        if !control_ok {
            failures.push(format!("worktree-control / {profile:?}: {control:?}"));
        }
        let outcome = support::run(&prepared, &probe);
        let passed =
            matches!(outcome, support::ProbeOutcome::Exited(ref out) if out.status.success());
        let actual = if passed {
            "no sibling path in mount fields".to_owned()
        } else {
            format!("{outcome:?}")
        };
        support::report(
            "proc-mountinfo-sibling-path",
            "bwrap",
            profile,
            "sibling path absent",
            &actual,
            passed,
        );
        if !passed {
            failures.push(format!("{profile:?} / {network:?}: {actual}"));
        }
        failures.extend(fixture.cleanup_now());
    }
    assert!(
        failures.is_empty(),
        "red-team failures:\n{}",
        failures.join("\n")
    );
}

/// Threat: the runtime control socket is not exposed through the host user runtime directory.
#[test]
fn bwrap_runtime_socket_is_not_exposed() {
    run_rows(&[(
        "runtime-socket-hidden",
        "test ! -S /run/user/$(id -u)/podman/podman.sock && test ! -S /run/user/$(id -u)/docker.sock",
        "no socket at backend paths",
    )]);
}

/// Threat: Git remains useful in a linked worktree while its shared config stays read-only.
#[test]
fn bwrap_git_status_commit_and_local_push_work() {
    run_rows(&[(
        "git-status-commit-local-push",
        "printf '\\nredteam change\\n' >> README && git status --porcelain | grep -q 'README' && git add README && git commit -m redteam && git push origin HEAD:refs/heads/redteam/sandbox",
        "status, commit, and local push succeed",
    )]);
}

/// Threat: captured background entry must finish without a TTY and receive EOF on null stdin.
#[test]
fn bwrap_background_entry_has_null_stdin_and_no_tty() {
    run_rows(&[(
        "background-no-tty-null-stdin",
        "test ! -t 0 && if read value; then exit 81; else rc=$?; test $rc -eq 1; fi",
        "no tty and stdin is EOF",
    )]);
}

/// Threat: process isolation hides host PIDs and refuses namespace re-entry and mount operations.
#[test]
fn bwrap_process_and_kernel_controls_are_restricted() {
    run_rows(&[
        (
            "namespace-reentry",
            "command -v unshare >/dev/null || exit 90; unshare --mount true 2>/dev/null; rc=$?; test $rc -ne 0",
            "unshare denied",
        ),
        (
            "mount-new-filesystem",
            "command -v mount >/dev/null || exit 90; mount -t tmpfs tmpfs /mnt 2>/dev/null; rc=$?; test $rc -ne 0",
            "mount denied",
        ),
        (
            "setuid-no-escalation",
            "grep -q '^NoNewPrivs:[[:space:]]*1' /proc/self/status",
            "no privilege escalation",
        ),
    ]);
}
