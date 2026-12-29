//! The containment-truth gate. These tests are the reason a pane cannot claim a
//! sandbox it does not have: [`every_backend_round_trips`] renders the REAL
//! `enter_argv` for every backend and asserts the observed backend matches, and
//! the list it walks is exhaustive by construction (a new `Backend` variant
//! fails to compile here), so the check cannot rot by omission.

use super::*;
use crate::config::FileAccess;
use crate::sandbox::{Mount, SandboxLimits, SandboxSpec, enter_argv};
use std::path::PathBuf;

fn spec(backend: Backend) -> SandboxSpec {
    SandboxSpec {
        backend,
        image: Some("img:latest".into()),
        worktree: PathBuf::from("/wt/feat"),
        mounts: vec![Mount {
            host: "/wt/feat".into(),
            dest: "/wt/feat".into(),
            ro: false,
            cache: false,
        }],
        // CPU capping off: it scope-wraps the argv on a host with cgroup
        // delegation, which would make these assertions host-dependent.
        limits: SandboxLimits {
            cpu_total: Some("off".into()),
            ..SandboxLimits::default()
        },
        file_access: FileAccess::Worktree,
        name: "thegn-repo-feat".into(),
        ..SandboxSpec::default()
    }
}

/// Every backend, exhaustively. The dummy `match` makes a newly added variant a
/// COMPILE error here rather than a silently unchecked backend — the failure
/// mode that let a container label drift away from what actually runs.
fn all_backends() -> Vec<Backend> {
    fn _exhaustive(b: Backend) {
        match b {
            Backend::Podman
            | Backend::PodmanRootful
            | Backend::Docker
            | Backend::Smol
            | Backend::Apple
            | Backend::Wsl
            | Backend::Bwrap
            | Backend::Systemd
            | Backend::WinAppContainer
            | Backend::WinJobObject
            | Backend::None => (),
        }
    }
    vec![
        Backend::Podman,
        Backend::PodmanRootful,
        Backend::Docker,
        Backend::Smol,
        Backend::Apple,
        Backend::Wsl,
        Backend::Bwrap,
        Backend::Systemd,
        Backend::WinAppContainer,
        Backend::WinJobObject,
        Backend::None,
    ]
}

/// Argv inspection cannot see Job Object containment (it happens in the spawn
/// syscall), and AppContainer is reserved and launches a host shell, so both
/// are excluded from the round trip and pinned separately in
/// [`jobobject_is_taken_at_its_word`] and
/// [`appcontainer_request_on_plain_shell_is_degraded`].
fn argv_visible(b: Backend) -> bool {
    !matches!(b, Backend::WinAppContainer | Backend::WinJobObject)
}

#[test]
fn every_backend_round_trips() {
    for b in all_backends().into_iter().filter(|b| argv_visible(*b)) {
        let argv = enter_argv(&spec(b), "zsh").expect("valid volume names");
        assert_eq!(
            observed(&argv),
            b,
            "backend {} renders an argv that reads as {:?}: {argv:?}",
            b.label(),
            observed(&argv)
        );
    }
}

#[test]
fn every_backend_round_trips_through_the_cpu_cap() {
    // The gap that let the bug in: [`every_backend_round_trips`] pins
    // `cpu_total = "off"` because a real cap makes `enter_argv` host-dependent
    // (it probes the host's cgroup mechanism). So the ONE argv shape the cap
    // produces — `systemd-run --scope … -- <runtime> …` — was never observed in
    // a test, and every capped bwrap pane read as a degraded fallback to
    // `systemd` in production.
    //
    // Applying the cap explicitly with a fixed mechanism keeps this
    // host-independent, so the case can be pinned rather than skipped.
    for b in all_backends().into_iter().filter(|b| argv_visible(*b)) {
        let argv = enter_argv(&spec(b), "zsh").expect("valid volume names");
        let limits = SandboxLimits {
            cpu: Some("8".into()),
            memory: Some("24G".into()),
            ..SandboxLimits::default()
        };
        let capped = crate::sandbox_cpucap::wrap_provider_pane_argv(
            argv.clone(),
            &limits,
            crate::sandbox_cpucap::CpuCap::ScopeHard,
        );
        assert_eq!(
            observed(&capped),
            b,
            "backend {} reads as {:?} once the CPU cap wraps it: {capped:?}",
            b.label(),
            observed(&capped)
        );
    }
}

#[test]
fn every_backend_round_trips_through_the_soft_cap() {
    for b in all_backends().into_iter().filter(|b| argv_visible(*b)) {
        let argv = enter_argv(&spec(b), "zsh").expect("valid volume names");
        let limits = SandboxLimits {
            cpu: Some("8".into()),
            ..SandboxLimits::default()
        };
        let capped = crate::sandbox_cpucap::wrap_provider_pane_argv(
            argv,
            &limits,
            crate::sandbox_cpucap::CpuCap::NiceSoft,
        );
        assert_eq!(
            observed(&capped),
            b,
            "backend {} reads as {:?} once the soft CPU cap wraps it: {capped:?}",
            b.label(),
            observed(&capped)
        );
    }
}

#[test]
fn reconcile_keeps_a_soft_capped_bwrap_pane() {
    let argv = enter_argv(&spec(Backend::Bwrap), "zsh").expect("valid volume names");
    let limits = SandboxLimits {
        cpu: Some("8".into()),
        ..SandboxLimits::default()
    };
    let capped = crate::sandbox_cpucap::wrap_provider_pane_argv(
        argv,
        &limits,
        crate::sandbox_cpucap::CpuCap::NiceSoft,
    );
    let truth = reconcile("bwrap", &capped);
    assert!(!truth.degraded, "soft cap must preserve bwrap: {truth:?}");
    assert_eq!(truth.warning, None);
    assert_eq!(truth.label, Backend::Bwrap.label());
}

#[test]
fn a_soft_capped_host_shell_is_not_contained() {
    // Positive control: this already reads as uncontained on the frozen base.
    let shell = vec![
        "bash".to_string(),
        "-lc".into(),
        "cd /wt && exec bash".into(),
    ];
    let limits = SandboxLimits {
        cpu: Some("8".into()),
        ..SandboxLimits::default()
    };
    let capped = crate::sandbox_cpucap::wrap_provider_pane_argv(
        shell,
        &limits,
        crate::sandbox_cpucap::CpuCap::NiceSoft,
    );
    assert_eq!(observed(&capped), Backend::None);
}

#[test]
fn a_merely_capped_host_shell_is_not_a_systemd_sandbox() {
    // The inverse lie, and the one this module exists to prevent: capping an
    // UNCONTAINED pane prepends the same `systemd-run --scope` and used to make
    // a bare login shell claim the `systemd` backend — containment that was
    // never there. `[env.host]` panes are exactly this shape.
    let shell = vec![
        "bash".to_string(),
        "-lc".into(),
        "cd /wt && exec bash".into(),
    ];
    let limits = SandboxLimits {
        cpu: Some("8".into()),
        ..SandboxLimits::default()
    };
    let capped = crate::sandbox_cpucap::wrap_provider_pane_argv(
        shell,
        &limits,
        crate::sandbox_cpucap::CpuCap::ScopeHard,
    );
    assert_eq!(capped.first().map(String::as_str), Some("systemd-run"));
    assert_eq!(
        observed(&capped),
        Backend::None,
        "a capped host shell must read as uncontained: {capped:?}"
    );
}

#[test]
fn host_shell_is_never_read_as_contained() {
    // Exactly what a degraded `podman-rootless` terminal spawns today.
    let argv = vec![
        "/bin/sh".to_string(),
        "-lc".into(),
        "cd '/Users/me/code' && exec '/bin/zsh' -l".into(),
    ];
    assert_eq!(observed(&argv), Backend::None);
}

#[test]
fn a_path_named_after_a_runtime_is_not_containment() {
    // The dangerous direction: an ARGUMENT that happens to be named `docker`
    // must never promote a host shell into a claimed container.
    for path in [
        "/Users/me/code/docker",
        "/home/me/podman",
        "/srv/bwrap/worktree",
    ] {
        let argv = vec![
            "/bin/sh".to_string(),
            "-lc".into(),
            format!("cd '{path}' && exec zsh"),
        ];
        assert_eq!(observed(&argv), Backend::None, "path {path}");
    }
    // Same for a git remote or an image name passed as an argument.
    let argv = vec![
        "/bin/sh".to_string(),
        "-lc".into(),
        "git clone https://github.com/me/docker && exec zsh".into(),
    ];
    assert_eq!(observed(&argv), Backend::None);
}

#[test]
fn a_quoted_path_holding_shell_separators_is_not_containment() {
    // Regression: the script splitter cut at `;`, `|` and `&&` inside single
    // quotes, so the tail of a quoted worktree path landed in command position
    // and a host shell was labelled as a container.
    for path in [
        "/home/me/a;docker",
        "/srv/R&D|podman",
        "/srv/x&&bwrap",
        "/srv/y||systemd-run",
    ] {
        let argv = vec![
            "/bin/sh".to_string(),
            "-lc".into(),
            format!("cd '{path}' && exec zsh"),
        ];
        assert_eq!(observed(&argv), Backend::None, "path {path}");
        let argv = vec![
            "/bin/sh".to_string(),
            "-lc".into(),
            format!("cd \"{path}\" && exec zsh"),
        ];
        assert_eq!(observed(&argv), Backend::None, "double-quoted path {path}");
    }
    // Unquoted separators still split, so a real runtime after one is seen.
    let argv = vec![
        "/bin/sh".to_string(),
        "-lc".into(),
        "cd '/wt/a b' && exec podman exec -it c zsh".into(),
    ];
    assert_eq!(observed(&argv), Backend::Podman);
    let argv = vec![
        "/bin/sh".to_string(),
        "-lc".into(),
        "true; docker exec c zsh".into(),
    ];
    assert_eq!(observed(&argv), Backend::Docker);
}

#[test]
fn shell_comments_do_not_hide_runtime_commands_or_change_quoted_hashes() {
    let argv = vec![
        "/bin/sh".to_string(),
        "-lc".into(),
        "# user's setup\nexec docker exec c zsh".into(),
    ];
    assert_eq!(observed(&argv), Backend::Docker);

    for script in ["echo foo#docker && exec zsh", "printf '#' && exec zsh"] {
        let argv = vec!["/bin/sh".to_string(), "-lc".into(), script.into()];
        assert_eq!(observed(&argv), Backend::None, "{script}");
    }
}

#[test]
fn rootful_podman_is_distinguished_from_rootless() {
    let rootless = enter_argv(&spec(Backend::Podman), "zsh").expect("valid volume names");
    let rootful = enter_argv(&spec(Backend::PodmanRootful), "zsh").expect("valid volume names");
    assert_eq!(observed(&rootless), Backend::Podman);
    assert_eq!(observed(&rootful), Backend::PodmanRootful);
    assert_ne!(observed(&rootless), observed(&rootful));
}

#[test]
fn remote_placement_still_reports_the_runtime() {
    // An ssh placement appends the container command as a remote script; the
    // runtime is inside that string, and must still be seen.
    let argv = vec![
        "ssh".to_string(),
        "-t".into(),
        "box".into(),
        "podman exec -it thegn-repo-feat /bin/sh -lc 'exec zsh'".into(),
    ];
    assert_eq!(observed(&argv), Backend::Podman);
}

#[test]
fn remote_placement_decodes_a_quoted_shell_handoff() {
    let argv = vec![
        "ssh".to_string(),
        "-t".into(),
        "build-host-1".into(),
        "/bin/sh -lc 'cd /wt && exec docker exec c zsh'".into(),
    ];
    assert_eq!(observed(&argv), Backend::Docker);
}

#[test]
fn a_transport_handing_off_after_dashdash_is_seen() {
    // `kubectl exec … -- podman exec …` and `wsl.exe -- podman …`: the runtime
    // sits after the end-of-flags separator, not in argv[0].
    let argv = vec![
        "kubectl".to_string(),
        "exec".into(),
        "-it".into(),
        "pod/thegn".into(),
        "--".into(),
        "podman".into(),
        "exec".into(),
        "-it".into(),
        "thegn-repo-feat".into(),
    ];
    assert_eq!(observed(&argv), Backend::Podman);
}

#[test]
fn reconcile_reports_the_truth_not_the_request() {
    // The reported bug: pick rootless podman, get a bare shell.
    let host_argv = vec![
        "/bin/sh".to_string(),
        "-lc".into(),
        "cd '/Users/me' && exec zsh".into(),
    ];
    let t = reconcile("podman-rootless", &host_argv);
    assert_eq!(t.label, "host", "the label must describe the argv");
    assert!(
        t.degraded,
        "an unhonoured container request is a degradation"
    );
    assert!(
        t.warning.as_deref().is_some_and(|w| w.contains("host")),
        "the user must be told: {:?}",
        t.warning
    );
}

#[test]
fn reconcile_is_quiet_when_the_request_was_honoured() {
    for name in ["podman-rootless", "docker", "bwrap"] {
        let b = crate::config::SandboxBackend::from_str_validated(name)
            .ok()
            .and_then(Backend::from_config)
            .unwrap();
        let t = reconcile(
            name,
            &enter_argv(&spec(b), "zsh").expect("valid volume names"),
        );
        assert_eq!(t.label, b.label(), "{name}");
        assert!(!t.degraded, "{name}");
        assert_eq!(t.warning, None, "{name}");
    }
}

#[test]
fn host_and_auto_requests_are_not_degradations() {
    let host_argv = vec!["/bin/sh".to_string(), "-lc".into(), "exec zsh".to_string()];
    for name in ["", "auto", "host", "none"] {
        let t = reconcile(name, &host_argv);
        assert_eq!(t.label, "host", "{name:?}");
        assert!(!t.degraded, "{name:?}");
        assert_eq!(t.warning, None, "{name:?}");
    }
}

#[test]
fn falling_back_to_a_different_container_is_still_reported() {
    let t = reconcile(
        "docker",
        &enter_argv(&spec(Backend::Podman), "zsh").expect("valid volume names"),
    );
    assert_eq!(t.label, "podman-rootless");
    assert!(t.degraded);
    assert!(t.warning.is_some_and(|w| w.contains("podman-rootless")));
}

#[test]
fn jobobject_is_taken_at_its_word() {
    // Documented limit: its isolation is invisible to argv inspection, so
    // reconcile trusts the request rather than reporting a false "host".
    let argv = enter_argv(&spec(Backend::WinJobObject), "zsh").expect("valid volume names");
    assert_eq!(observed(&argv), Backend::None, "argv cannot show it");
    let t = reconcile(Backend::WinJobObject.label(), &argv);
    assert_eq!(t.label, Backend::WinJobObject.label());
    assert!(!t.degraded);
}

#[test]
fn appcontainer_request_on_plain_shell_is_degraded() {
    let argv = enter_argv(&spec(Backend::WinAppContainer), "zsh").expect("valid volume names");
    let truth = reconcile("appcontainer", &argv);
    assert_eq!(truth.label, "host");
    assert!(truth.degraded);
    assert!(truth.warning.is_some_and(|warning| {
        warning.contains("appcontainer") && warning.contains("reserved")
    }));
}

#[test]
fn truth_observed_maps_smolvm_and_legacy_word() {
    for word in ["smolvm", "smolmachines"] {
        let argv = vec![word.to_string(), "run".into(), "img".into()];
        assert_eq!(observed(&argv), Backend::Smol, "{word}");
    }
}

fn argv1(w: &str) -> Vec<String> {
    vec![w.to_string()]
}

#[test]
fn truth_windows_full_paths() {
    for (w, want) in [
        (r"C:\Program Files\Docker\docker.exe", Backend::Docker),
        (r"DOCKER.EXE", Backend::Docker),
        (r"C:\Tools\podman.exe", Backend::Podman),
        (r"C:\Windows\System32\wsl.exe", Backend::Wsl),
        (r"C:\Windows\System32\wslc.exe", Backend::Wsl),
        (r"container.exe", Backend::None),
        (r"C:\Users\x\docker\pwsh.exe", Backend::None),
    ] {
        assert_eq!(observed(&argv1(w)), want, "{w}");
    }
}

#[test]
fn truth_container_exe_not_apple_on_windows() {
    assert_eq!(observed(&argv1(r"C:\bin\container.exe")), Backend::None);
    assert_eq!(observed(&argv1("container.exe")), Backend::None);
    assert_eq!(observed(&argv1("container")), Backend::Apple);
}

#[test]
fn passthrough_option_values_do_not_hide_the_runtime() {
    for (argv, expected) in [
        (
            vec!["sudo", "-u", "root", "podman", "run"],
            Backend::PodmanRootful,
        ),
        (
            vec!["sudo", "-g", "wheel", "podman", "run"],
            Backend::PodmanRootful,
        ),
        (
            vec!["nice", "-n", "5", "bwrap", "--ro-bind"],
            Backend::Bwrap,
        ),
        (vec!["env", "-u", "HOME", "docker", "run"], Backend::Docker),
        (
            vec!["env", "-C", "/tmp", "bwrap", "--ro-bind"],
            Backend::Bwrap,
        ),
    ] {
        let argv: Vec<String> = argv.into_iter().map(str::to_string).collect();
        assert_eq!(observed(&argv), expected, "{argv:?}");
    }
    assert_eq!(
        observed(
            &["sh", "-lc", "sudo -u root podman run"]
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        ),
        Backend::PodmanRootful
    );
}

#[test]
fn quoted_env_chdir_value_cannot_become_a_runtime_command() {
    let argv = ["sh", "-lc", "env -C \"/tmp/path with podman\" sh"]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(observed(&argv), Backend::None);
}

#[test]
fn a_nested_shell_long_option_value_is_not_a_command() {
    // Regression: `--rcfile` (and any long option holding a `c`) was taken for
    // `-c`, so its value was scanned as a script and a host shell whose rcfile
    // is named `container` was labelled an Apple container.
    for script in [
        "bash --rcfile ~/.config/container",
        "bash --norc docker",
        "bash --norc ./worker.sh -c docker",
        "bash --rcfile -c ./docker",
        "bash --init-file -c ./docker",
        "bash -- -c docker",
    ] {
        let argv = ["sh", "-lc", script]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>();
        assert_eq!(observed(&argv), Backend::None, "{script}");
    }
    // A real `-c` after a long option is still read.
    let argv = ["sh", "-lc", "bash --norc -c 'podman exec c zsh'"]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(observed(&argv), Backend::Podman);
}
