//! POSIX subprocess fixtures. Unsupported platforms do not register these tests;
//! supported platforms fail explicitly if a required fixture tool is absent.
#[cfg(unix)]
mod unix {
    use super::super::*;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn fixture_tool(name: &str) -> PathBuf {
        let discovered = PathBuf::from(thegn_core::util::which_path(name).unwrap_or_else(|| {
            panic!("required private fixture tool missing from initial PATH: {name}")
        }));
        let absolute = if discovered.is_absolute() {
            discovered
        } else {
            std::env::current_dir()
                .expect("private fixture discovery cwd must be available")
                .join(discovered)
        };
        let resolved = std::fs::canonicalize(&absolute).unwrap_or_else(|error| {
            panic!("required fixture tool identity unavailable: {name}: {error}")
        });
        assert!(
            absolute.is_absolute() && resolved.is_file(),
            "fixture tool must resolve to an absolute regular file: {name}"
        );
        // Preserve argv[0]'s lexical basename: Nix sleep may resolve to the
        // multicall coreutils binary, whose behavior depends on that basename.
        absolute
    }

    fn private_shell(dir: &std::path::Path, script: &str) -> std::process::Command {
        let mut command = std::process::Command::new(fixture_tool("sh"));
        command
            .env_clear()
            .current_dir(dir)
            .args(["-c", script, "thegn-capability-fixture"]);
        command
    }

    #[test]
    fn capability_full_output_preserves_nonzero_status_and_both_streams() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = tempfile::tempdir().unwrap();
        let output = capture_output_with(
            private_shell(
                dir.path(),
                "printf 'version stdout'; printf 'version stderr' >&2; exit 23",
            ),
            None,
            Duration::from_secs(1),
            16 * 1024,
            &COUNTER,
            CaptureLane::Capability,
        )
        .unwrap();
        assert_eq!(output.status.code(), Some(23));
        assert_eq!(output.stdout, b"version stdout");
        assert_eq!(output.stderr, b"version stderr");
        assert_eq!(COUNTER.load(Ordering::Acquire), 0);
    }

    #[test]
    fn capability_each_noisy_stream_returns_with_bounded_capture() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = tempfile::tempdir().unwrap();
        for script in ["printf '123456789'", "printf '123456789' >&2"] {
            let error = capture_output_with(
                private_shell(dir.path(), script),
                None,
                Duration::from_secs(1),
                8,
                &COUNTER,
                CaptureLane::Capability,
            )
            .unwrap_err();
            assert_eq!(
                error.to_string(),
                "capability probe probe output exceeded the safety bound"
            );
            assert_eq!(COUNTER.load(Ordering::Acquire), 0);
        }
    }

    #[test]
    fn git_output_over_the_cap_errors_instead_of_truncating() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = tempfile::tempdir().unwrap();
        // 3 MiB against the 2 MiB Git cap: the producer outruns the bound.
        let mut command = private_shell(dir.path(), "exec \"$1\" -c 3145728 /dev/zero");
        command.arg(fixture_tool("head"));
        let error = capture_with(
            command,
            None,
            "over-cap fixture",
            Duration::from_secs(10),
            &COUNTER,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Git probe output exceeded the safety bound"
        );
        assert_eq!(COUNTER.load(Ordering::Acquire), 0);
    }

    #[test]
    fn git_stdin_payload_round_trips_through_cat() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = tempfile::tempdir().unwrap();
        let mut command = private_shell(dir.path(), "exec \"$1\"");
        command.arg(fixture_tool("cat"));
        let payload = "refs/heads/main\nprivate input\n".to_owned();
        let stdout = capture_with(
            command,
            Some(payload.clone()),
            "stdin fixture",
            Duration::from_secs(5),
            &COUNTER,
        )
        .unwrap();
        assert_eq!(stdout, payload.as_bytes());
        assert_eq!(COUNTER.load(Ordering::Acquire), 0);
    }

    #[test]
    fn git_timeout_returns_within_the_documented_bound() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = tempfile::tempdir().unwrap();
        // Not exec'd: the shell leader and its sleep child both sit in the group.
        let mut command = private_shell(dir.path(), "\"$1\" 30");
        command.arg(fixture_tool("sleep"));
        let timeout = Duration::from_millis(200);
        let started = Instant::now();
        let error = capture_with(command, None, "timeout fixture", timeout, &COUNTER).unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(error.to_string(), "Git operation exceeded cleanup deadline");
        assert!(elapsed < timeout + Duration::from_secs(2), "{elapsed:?}");
        assert_eq!(COUNTER.load(Ordering::Acquire), 0);
    }

    #[test]
    fn capability_hung_helper_returns_with_bounded_capture() {
        let _lane = crate::bounded_git_probe::capability_lane_test_lock();
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = tempfile::tempdir().unwrap();
        let mut command = private_shell(dir.path(), "exec \"$1\" 5");
        command.arg(fixture_tool("sleep"));
        let started = Instant::now();
        let error = capture_output_with(
            command,
            None,
            Duration::from_millis(50),
            16,
            &COUNTER,
            CaptureLane::Capability,
        )
        .unwrap_err();
        assert!(error.to_string().contains("deadline"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(COUNTER.load(Ordering::Acquire), 0);
    }

    #[test]
    fn capability_probes_allow_overlapping_bounded_lookups() {
        let sleep = fixture_tool("sleep");
        let workers = (0..4)
            .map(|_| {
                let sleep = sleep.clone();
                std::thread::spawn(move || {
                    let mut command = std::process::Command::new(sleep);
                    command.arg("0.1");
                    crate::bounded_git_probe::capture_capability(
                        command,
                        Duration::from_secs(1),
                        1024 * 1024,
                    )
                    .unwrap()
                    .status
                    .success()
                })
            })
            .collect::<Vec<_>>();
        assert!(workers.into_iter().all(|worker| worker.join().unwrap()));
    }

    #[test]
    fn nix_signing_generation_and_conversion_enforce_the_child_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let deadline = Duration::from_millis(100);
        let sleep = format!("'{}' 10", fixture_tool("sleep").display());
        let generate = private_shell(dir.path(), &sleep);
        let error = crate::nix_signing::generate_key_with_deadline(generate, deadline).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::bounded_git_probe::ProbeError>()
                .unwrap()
                .kind(),
            crate::bounded_git_probe::ProbeErrorKind::Timeout
        );

        let convert = private_shell(dir.path(), &sleep);
        let error = crate::nix_signing::convert_secret_to_public_with_deadline(
            convert,
            "thegn-test-1:c2VjcmV0",
            deadline,
        )
        .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::bounded_git_probe::ProbeError>()
                .unwrap()
                .kind(),
            crate::bounded_git_probe::ProbeErrorKind::Timeout
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn timed_out_capability_child_is_killed_and_reaped() {
        let _lane = crate::bounded_git_probe::capability_lane_test_lock();
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let mut command = private_shell(
            dir.path(),
            "printf '%s' \"$$\" > \"$1\"; exec \"$2\" infinity",
        );
        command.arg(&pid_file).arg(fixture_tool("sleep"));
        let started = Instant::now();
        let error = crate::bounded_git_probe::capture_capability(
            command,
            Duration::from_millis(100),
            16 * 1024,
        )
        .unwrap_err();
        assert_eq!(
            error.kind(),
            crate::bounded_git_probe::ProbeErrorKind::Timeout
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        let pid: u32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
        let proc_entry = PathBuf::from(format!("/proc/{pid}"));
        let deadline = Instant::now() + Duration::from_secs(2);
        while proc_entry.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!proc_entry.exists(), "timed-out child {pid} was not reaped");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn timed_out_ssh_child_is_typed_killed_and_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("ssh-child.pid");
        let sh = fixture_tool("sh");
        let started = Instant::now();
        let result = crate::ssh_probe::run_probe(
            &[
                sh.to_string_lossy().into_owned(),
                "-c".into(),
                "printf '%s' \"$$\" > \"$1\"; exec \"$2\" infinity".into(),
                "probe".into(),
                pid_file.to_string_lossy().into_owned(),
                fixture_tool("sleep").to_string_lossy().into_owned(),
            ],
            Duration::from_millis(100),
        )
        .unwrap();
        assert_eq!(result.0, crate::ssh_probe::SshProbeResult::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(2));
        let pid: u32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
        let proc_entry = PathBuf::from(format!("/proc/{pid}"));
        let deadline = Instant::now() + Duration::from_secs(2);
        while proc_entry.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !proc_entry.exists(),
            "timed-out SSH child {pid} was not reaped"
        );
    }

    #[test]
    fn ssh_probe_record_survives_long_profile_output_before_and_after_it() {
        const MARKER: &str = "THEGN_SSH_PROBE DTACH=1 MOSH=0";
        let banner = "x".repeat(5000);
        let trailing = "y".repeat(5000);
        for script in [
            format!("printf '%s\\n' '{banner}'; printf '%s\\n' '{MARKER}'"),
            format!("printf '%s\\n' '{MARKER}'; printf '%s' '{trailing}'"),
        ] {
            let (result, stdout) = crate::ssh_probe::run_probe(
                &[
                    fixture_tool("sh").to_string_lossy().into_owned(),
                    "-c".into(),
                    script,
                ],
                Duration::from_secs(10),
            )
            .expect("shell argv");
            assert_eq!(result, crate::ssh_probe::SshProbeResult::Reachable);
            assert!(stdout.contains(MARKER), "{stdout:?}");
        }
    }

    #[test]
    fn grandchild_holding_the_pipe_does_not_hang_past_the_bound() {
        static CAPABILITY: AtomicUsize = AtomicUsize::new(0);
        static GIT: AtomicUsize = AtomicUsize::new(0);
        let dir = tempfile::tempdir().unwrap();
        // The backgrounded sleep inherits stdout/stderr and outlives the leader;
        // the group is terminated as soon as the leader exits.
        let mut command = private_shell(dir.path(), "\"$1\" 30 & printf 'leader done'; exit 0");
        command.arg(fixture_tool("sleep"));
        let timeout = Duration::from_secs(1);
        let started = Instant::now();
        let output = capture_output_with(
            command,
            None,
            timeout,
            16,
            &CAPABILITY,
            CaptureLane::Capability,
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(elapsed < timeout + Duration::from_secs(2), "{elapsed:?}");
        assert!(output.status.success());
        assert_eq!(output.stdout, b"leader done");
        assert_eq!(CAPABILITY.load(Ordering::Acquire), 0);
        // The Git lane is unaffected and still admits work.
        let git = capture_with(
            private_shell(dir.path(), "printf 'git lane available'"),
            None,
            "lane fixture",
            Duration::from_secs(1),
            &GIT,
        )
        .unwrap();
        assert_eq!(git, b"git lane available");
        assert_eq!(GIT.load(Ordering::Acquire), 0);
    }
}
