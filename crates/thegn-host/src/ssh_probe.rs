//! Bounded, one-shot SSH facts for launch-visible worktree status surfaces.

use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use thegn_core::placement::SshPlacement;
use thegn_proc::{Limits, Stream};

const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const PROBE_MARKER: &str = "THEGN_SSH_PROBE";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct SshStatus {
    pub(crate) host: String,
    pub(crate) reachable: bool,
    pub(crate) worktree_path: Option<String>,
    pub(crate) dtach: Option<bool>,
    pub(crate) mosh_server: Option<bool>,
}

/// Gather host reachability and optional remote worktree facts in one bounded SSH call.
pub(crate) fn probe(ssh: &SshPlacement, path: Option<&str>) -> SshStatus {
    probe_with(ssh, path, run_probe)
}

pub(crate) fn probe_with(
    ssh: &SshPlacement,
    path: Option<&str>,
    runner: impl FnOnce(&[String], Duration) -> Option<(bool, String)>,
) -> SshStatus {
    let script = remote_script();
    let remote = ["/bin/sh".to_string(), "-lc".to_string(), script];
    let mut argv = ssh.ssh_base(true);
    argv.push(ssh.host.clone());
    argv.push("--".into());
    argv.extend(remote);
    let answer = runner(&argv, PROBE_TIMEOUT)
        .filter(|(success, stdout)| *success && stdout.contains(PROBE_MARKER));
    let (reachable, dtach, mosh_server) = match answer {
        Some((_, stdout)) => (
            true,
            Some(stdout.contains("DTACH=1")),
            Some(stdout.contains("MOSH=1")),
        ),
        None => (false, None, None),
    };
    SshStatus {
        host: ssh.host.clone(),
        reachable,
        worktree_path: path.map(str::to_owned),
        dtach,
        mosh_server,
    }
}

fn remote_script() -> String {
    format!(
        "if command -v dtach >/dev/null 2>&1; then D=1; else D=0; fi; \
         if command -v mosh-server >/dev/null 2>&1; then M=1; else M=0; fi; \
         printf '{PROBE_MARKER} DTACH=%s MOSH=%s\\n' \"$D\" \"$M\""
    )
}

fn run_probe(argv: &[String], timeout: Duration) -> Option<(bool, String)> {
    let (program, args) = argv.split_first()?;
    let mut command = Command::new(program);
    command.args(args);
    let limits = Limits {
        stdout: Stream::Head { cap: 4096 },
        stderr: Stream::Null,
        quiesce_after_leader: Some(Duration::ZERO),
        ..Limits::silent(timeout)
    };
    let run = thegn_proc::run(&mut command, &limits, &AtomicBool::new(false));
    Some((
        run.success(),
        String::from_utf8_lossy(&run.stdout.bytes).into_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::placement::TransportKind;

    fn ssh() -> SshPlacement {
        SshPlacement::plain("test-host".into(), 22, false, TransportKind::Ssh)
    }

    #[test]
    fn one_fake_ssh_probe_reports_env_status_facts_and_path() {
        let status = probe_with(&ssh(), Some("/srv/worktree"), |argv, timeout| {
            assert_eq!(timeout, PROBE_TIMEOUT);
            assert_eq!(argv[0], "ssh");
            assert!(argv.iter().any(|arg| arg.contains("dtach")));
            assert!(argv.iter().any(|arg| arg.contains("mosh-server")));
            Some((true, format!("{PROBE_MARKER} DTACH=1 MOSH=0")))
        });
        assert_eq!(status.host, "test-host");
        assert!(status.reachable);
        assert_eq!(status.worktree_path.as_deref(), Some("/srv/worktree"));
        assert_eq!(status.dtach, Some(true));
        assert_eq!(status.mosh_server, Some(false));
    }

    #[test]
    fn one_fake_ssh_probe_reports_fleet_reachability_and_unknown_tools_on_failure() {
        let status = probe_with(&ssh(), None, |argv, timeout| {
            assert_eq!(timeout, PROBE_TIMEOUT);
            assert!(argv.iter().any(|arg| arg == "test-host"));
            None
        });
        assert!(!status.reachable);
        assert_eq!(status.worktree_path, None);
        assert_eq!(status.dtach, None);
        assert_eq!(status.mosh_server, None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn timed_out_ssh_child_is_killed_and_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let script = "printf '%s' \"$$\" > \"$1\"; exec sleep infinity";
        let result = run_probe(
            &[
                "sh".into(),
                "-c".into(),
                script.into(),
                "probe".into(),
                pid_file.to_string_lossy().into_owned(),
            ],
            Duration::from_millis(100),
        )
        .unwrap();

        assert!(!result.0, "a timed-out SSH child must not report success");
        let pid: u32 = std::fs::read_to_string(pid_file)
            .unwrap()
            .parse()
            .unwrap();
        let proc_entry = std::path::PathBuf::from(format!("/proc/{pid}"));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while proc_entry.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!proc_entry.exists(), "timed-out SSH child {pid} was not reaped");
    }
}
