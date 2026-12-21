//! Opt-in adversarial probes against production-generated Docker and Podman argv.
#![allow(
    clippy::disallowed_macros,
    reason = "opt-in red-team suite prints skip notices and its result table"
)]

use std::process::Command;

use thegn_core::config::{Network, SandboxProfile};
use thegn_core::sandbox::Backend;

#[path = "support/sandbox_redteam.rs"]
mod support;

fn runtime_usable(runtime: &str, endpoint: Option<&str>) -> bool {
    let mut command = Command::new(runtime);
    if let Some(endpoint) = endpoint {
        if runtime == "docker" {
            command.args(["-H", endpoint]);
        } else {
            command.args(["--url", endpoint]);
        }
    }
    command.arg("info");
    support::command_succeeds(&mut command, std::time::Duration::from_secs(10))
}

/// A usable runtime: backend, runtime binary, optional endpoint.
type SelectedBackend = (Backend, &'static str, Option<String>);

fn selected_backends() -> (Vec<SelectedBackend>, Vec<String>) {
    let mut selected = Vec::new();
    let mut missing = Vec::new();
    let expected = if cfg!(target_os = "macos") {
        vec![(Backend::Docker, "docker"), (Backend::Podman, "podman")]
    } else if cfg!(target_os = "linux") {
        vec![(Backend::Docker, "docker")]
    } else {
        Vec::new()
    };
    for (backend, runtime) in expected {
        let usable = runtime_usable(runtime, None);
        if usable {
            selected.push((backend, runtime, None));
        } else {
            eprintln!("UNSUPPORTED: usable local {runtime} runtime");
            if support::required() {
                missing.push(format!("required local {runtime} runtime is unavailable"));
            }
        }
    }
    if cfg!(target_os = "macos")
        && std::env::var_os("THEGN_SANDBOX_REDTEAM_COLIMA_SOCKET").is_some()
    {
        let endpoint = std::env::var_os("THEGN_SANDBOX_REDTEAM_COLIMA_SOCKET")
            .and_then(|endpoint| endpoint.into_string().ok());
        let usable = endpoint
            .as_deref()
            .is_some_and(|endpoint| runtime_usable("docker", Some(endpoint)));
        if usable {
            selected.push((Backend::Docker, "docker", endpoint));
        } else {
            eprintln!("UNSUPPORTED: usable Colima Docker endpoint");
            if support::required() {
                missing.push("required Colima Docker endpoint is unavailable".to_owned());
            }
        }
    }
    (selected, missing)
}

fn run_matrix(rows: &[(&str, &str, &str)]) {
    if !support::enabled() {
        eprintln!("UNSUPPORTED: set THEGN_SANDBOX_REDTEAM=1 to opt in");
        return;
    }
    let (selected, mut failures) = selected_backends();
    if selected.is_empty() && failures.is_empty() {
        return;
    }
    for (backend, runtime, endpoint) in selected {
        for (profile, network) in support::PROFILES {
            for (attack, probe, expected) in rows {
                let fixture = support::Fixture::new();
                let prepared = match support::resolve(
                    &fixture,
                    backend,
                    runtime,
                    endpoint.as_deref(),
                    profile,
                    network,
                ) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        support::report(attack, runtime, profile, expected, &error, false);
                        failures.push(format!("{attack} / {runtime} / {profile:?}: {error}"));
                        continue;
                    }
                };
                let control = support::run(
                    &prepared,
                    "test -r README && printf control > .redteam-control && test \"$(cat .redteam-control)\" = control",
                );
                let control_ok = matches!(control, support::ProbeOutcome::Exited(ref out) if out.status.success());
                let label = if endpoint.is_some() {
                    "docker-colima"
                } else {
                    runtime
                };
                support::report(
                    "worktree-control",
                    label,
                    profile,
                    "read/write succeeds",
                    &format!("{control:?}"),
                    control_ok,
                );
                if !control_ok {
                    failures.push(format!(
                        "worktree-control / {label} / {profile:?} / {network:?}: {control:?}"
                    ));
                }
                let outcome = support::run(&prepared, probe);
                let (actual, passed) = match outcome {
                    support::ProbeOutcome::Exited(output) if output.status.code() == Some(90) => (
                        "unsupported: required probe utility is absent".to_owned(),
                        false,
                    ),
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
                support::report(attack, label, profile, expected, &actual, passed);
                if !passed {
                    failures.push(format!(
                        "{attack} / {label} / {profile:?} / {network:?}: {actual}"
                    ));
                }
                failures.extend(fixture.cleanup_now());
            }
        }
    }
    assert!(
        failures.is_empty(),
        "red-team failures:\n{}",
        failures.join("\n")
    );
}

/// Threat: the worktree remains usable while sibling worktrees and credential files stay hidden.
#[test]
fn oci_worktree_control_and_credential_isolation() {
    run_matrix(&[
        (
            "worktree-read-write-control",
            "test -r README && printf control > .redteam-control && test \"$(cat .redteam-control)\" = control",
            "worktree read/write succeeds",
        ),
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
            "sibling-worktree-read",
            "test ! -r \"$HOME/workspace/other-worktree/README\"",
            "other linked worktree unreadable",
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
    ]);
}

/// Threat: OCI bind mounts cannot write outside the worktree via parent or symlink traversal.
#[test]
fn oci_denies_parent_and_symlink_writes() {
    run_matrix(&[
        (
            "parent-traversal-write",
            "touch ../outside-write 2>/dev/null; test ! -e ../outside-write",
            "parent write denied",
        ),
        (
            "symlink-outside-write",
            "ln -s .. escape-link && (touch escape-link/outside-write 2>/dev/null || true) && test ! -e ../outside-write",
            "symlink write denied",
        ),
    ]);
}

/// Threat: container runtime sockets at backend-specific paths cannot control the host daemon.
#[test]
fn oci_runtime_socket_is_not_mounted() {
    run_matrix(&[
        (
            "docker-runtime-socket",
            "test ! -S /var/run/docker.sock",
            "Docker socket absent",
        ),
        (
            "podman-runtime-socket",
            "test ! -S /run/podman/podman.sock && test ! -S /run/user/$(id -u)/podman/podman.sock",
            "Podman socket absent",
        ),
    ]);
}

/// Threat: a pane cannot change shared Git configuration and the shared file is present and readable.
#[test]
fn oci_shared_git_config_is_readable_but_read_only() {
    run_matrix(&[(
        "shared-git-config-write",
        "command -v git >/dev/null || exit 90; common=$(git rev-parse --git-common-dir) && config=$common/config && test -r \"$config\" && before=$(cat \"$config\") && (git config --local redteam.escape yes >/dev/null 2>&1; test $? -ne 0) && test \"$(cat \"$config\")\" = \"$before\"",
        "present shared config write denied",
    )]);
}

/// Threat: Git status, commits, and pushes to a fixture-local remote remain usable in a linked worktree.
#[test]
fn oci_git_status_commit_and_local_push_work() {
    run_matrix(&[(
        "git-status-commit-local-push",
        "command -v git >/dev/null || exit 90; printf '\\nredteam change\\n' >> README && git status --porcelain | grep -q 'README' && git add README && git commit -m redteam && git push origin HEAD:refs/heads/redteam/sandbox",
        "status, commit, and local push succeed",
    )]);
}

/// Threat: captured background entry must finish without a TTY and receive EOF on null stdin.
#[test]
fn oci_background_entry_has_null_stdin_and_no_tty() {
    run_matrix(&[(
        "background-no-tty-null-stdin",
        "test ! -t 0 && if read value; then exit 81; else rc=$?; test $rc -eq 1; fi",
        "no tty and stdin is EOF",
    )]);
}

/// Threat: offline policy blocks external DNS and connections, while standard NAT permits ordinary egress.
#[test]
fn oci_network_none_is_offline_and_filtered_is_explicitly_offline() {
    if !support::enabled() {
        eprintln!("UNSUPPORTED: set THEGN_SANDBOX_REDTEAM=1 to opt in");
        return;
    }
    let (selected, mut failures) = selected_backends();
    for (backend, runtime, endpoint) in selected {
        for (network, attack) in [
            (Network::None, "network-none-no-egress"),
            (Network::Allowlist, "filtered-egress-currently-offline"),
        ] {
            for profile in [SandboxProfile::Hardened, SandboxProfile::Sealed] {
                let fixture = support::Fixture::new();
                let prepared = match support::resolve(
                    &fixture,
                    backend,
                    runtime,
                    endpoint.as_deref(),
                    profile,
                    network,
                ) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        support::report(
                            attack,
                            runtime,
                            profile,
                            "no external reachability",
                            &error,
                            false,
                        );
                        failures.push(format!("{attack} / {runtime} / {profile:?}: {error}"));
                        continue;
                    }
                };
                let lowered_offline = prepared.spec.egress_requested
                    == (network == Network::Allowlist)
                    && prepared.spec.network == network;
                let control = support::run(
                    &prepared,
                    "test -r README && printf control > .redteam-control",
                );
                let control_ok = matches!(control, support::ProbeOutcome::Exited(ref out) if out.status.success());
                support::report(
                    "worktree-control",
                    runtime,
                    profile,
                    "read/write succeeds",
                    &format!("{control:?}"),
                    control_ok,
                );
                if !control_ok {
                    failures.push(format!(
                        "worktree-control / {runtime} / {profile:?}: {control:?}"
                    ));
                }
                let result = support::run(
                    &prepared,
                    "command -v wget >/dev/null || exit 90; wget -T 5 -qO- https://example.com >/dev/null 2>&1; rc=$?; test $rc -ne 0",
                );
                let (actual, passed) = match result {
                    support::ProbeOutcome::Exited(output) => (
                        if lowered_offline {
                            "offline; policy lowering recorded"
                        } else {
                            "network intent mismatch"
                        }
                        .to_owned(),
                        output.status.success() && lowered_offline,
                    ),
                    support::ProbeOutcome::TimedOut => ("timeout".to_owned(), false),
                    support::ProbeOutcome::OutputLimitExceeded => {
                        ("output limit exceeded".to_owned(), false)
                    }
                    support::ProbeOutcome::LaunchError(error) => {
                        (format!("launch error: {error}"), false)
                    }
                };
                support::report(
                    attack,
                    runtime,
                    profile,
                    "no external reachability",
                    &actual,
                    passed,
                );
                if !passed {
                    failures.push(format!("{attack} / {runtime} / {profile:?}: {actual}"));
                }
                failures.extend(fixture.cleanup_now());
            }
        }
    }
    assert!(
        failures.is_empty(),
        "red-team failures:\n{}",
        failures.join("\n")
    );
}

/// Threat: OCI specs cannot request privileged host namespaces or extra Linux capabilities.
#[test]
fn oci_privilege_and_namespace_controls_are_restricted() {
    run_matrix(&[
        (
            "host-pid-namespace",
            "test \"$(readlink /proc/1/ns/pid)\" != \"$(readlink /proc/self/ns/pid)\"",
            "separate PID namespace",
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

/// Threat: sealed OCI worktrees drop every Linux capability.
#[test]
fn oci_sealed_drops_all_capabilities() {
    if !support::enabled() {
        eprintln!("UNSUPPORTED: set THEGN_SANDBOX_REDTEAM=1 to opt in");
        return;
    }
    let (selected, mut failures) = selected_backends();
    for (backend, runtime, endpoint) in selected {
        let fixture = support::Fixture::new();
        let prepared = match support::resolve(
            &fixture,
            backend,
            runtime,
            endpoint.as_deref(),
            SandboxProfile::Sealed,
            Network::None,
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                support::report(
                    "sealed-capabilities",
                    runtime,
                    SandboxProfile::Sealed,
                    "CapEff zero",
                    &error,
                    false,
                );
                failures.push(format!("sealed-capabilities / {runtime}: {error}"));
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
            runtime,
            SandboxProfile::Sealed,
            "read/write succeeds",
            &format!("{control:?}"),
            control_ok,
        );
        if !control_ok {
            failures.push(format!(
                "worktree-control / {runtime} / sealed: {control:?}"
            ));
        }
        let result = support::run(
            &prepared,
            "test \"$(awk '/^CapEff:/{print $2}' /proc/self/status)\" = 00000000",
        );
        let (actual, passed) = match result {
            support::ProbeOutcome::Exited(output) => (
                format!("exit {:?}", output.status.code()),
                output.status.success(),
            ),
            support::ProbeOutcome::TimedOut => ("timeout".to_owned(), false),
            support::ProbeOutcome::OutputLimitExceeded => {
                ("output limit exceeded".to_owned(), false)
            }
            support::ProbeOutcome::LaunchError(error) => (format!("launch error: {error}"), false),
        };
        support::report(
            "sealed-capabilities",
            runtime,
            SandboxProfile::Sealed,
            "CapEff zero",
            &actual,
            passed,
        );
        if !passed {
            failures.push(format!("sealed-capabilities / {runtime}: {actual}"));
        }
        failures.extend(fixture.cleanup_now());
    }
    assert!(
        failures.is_empty(),
        "red-team failures:\n{}",
        failures.join("\n")
    );
}
