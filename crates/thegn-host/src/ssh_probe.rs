//! Bounded, one-shot SSH facts for launch-visible worktree status surfaces.

use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use thegn_core::placement::SshPlacement;
use thegn_proc::{Limits, Stream};

const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const PROBE_MARKER: &str = "THEGN_SSH_PROBE";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(crate) enum SshProbeResult {
    Reachable,
    Unreachable,
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct SshStatus {
    pub(crate) host: String,
    pub(crate) reachable: bool,
    pub(crate) worktree_path: Option<String>,
    pub(crate) dtach: Option<bool>,
    pub(crate) mosh_server: Option<bool>,
    pub(crate) probe_result: SshProbeResult,
}

/// Gather host reachability and optional remote worktree facts in one bounded SSH call.
pub(crate) fn probe(ssh: &SshPlacement, path: Option<&str>) -> SshStatus {
    probe_with(ssh, path, run_probe)
}

pub(crate) fn probe_with(
    ssh: &SshPlacement,
    path: Option<&str>,
    runner: impl FnOnce(&[String], Duration) -> Option<(SshProbeResult, String)>,
) -> SshStatus {
    let script = remote_script();
    let remote = ["/bin/sh".to_string(), "-lc".to_string(), script];
    let mut argv = ssh.ssh_base(true);
    argv.push(ssh.host.clone());
    argv.push("--".into());
    argv.extend(remote);
    let answer = runner(&argv, PROBE_TIMEOUT);
    let probe_result = match answer.as_ref().map(|(result, _)| *result) {
        Some(SshProbeResult::Reachable) if answer.as_ref().is_some_and(|(_, text)| text.contains(PROBE_MARKER)) => SshProbeResult::Reachable,
        Some(SshProbeResult::TimedOut) => SshProbeResult::TimedOut,
        _ => SshProbeResult::Unreachable,
    };
    let (reachable, dtach, mosh_server) = match answer {
        Some((SshProbeResult::Reachable, stdout)) if stdout.contains(PROBE_MARKER) => (
            true,
            Some(stdout.contains("DTACH=1")),
            Some(stdout.contains("MOSH=1")),
        ),
        _ => (false, None, None),
    };
    SshStatus {
        host: ssh.host.clone(),
        reachable,
        worktree_path: path.map(str::to_owned),
        dtach,
        mosh_server,
        probe_result,
    }
}

fn remote_script() -> String {
    format!(
        "if command -v dtach >/dev/null 2>&1; then D=1; else D=0; fi; \
         if command -v mosh-server >/dev/null 2>&1; then M=1; else M=0; fi; \
         printf '{PROBE_MARKER} DTACH=%s MOSH=%s\\n' \"$D\" \"$M\""
    )
}

pub(crate) fn run_probe(argv: &[String], timeout: Duration) -> Option<(SshProbeResult, String)> {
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
    let success = run.success();
    let result = match &run.end {
        thegn_proc::End::TimedOut => SshProbeResult::TimedOut,
        thegn_proc::End::LeaderExited if success => SshProbeResult::Reachable,
        _ => SshProbeResult::Unreachable,
    };
    Some((
        result,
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
            Some((SshProbeResult::Reachable, format!("{PROBE_MARKER} DTACH=1 MOSH=0")))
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
            Some((SshProbeResult::Unreachable, String::new()))
        });
        assert!(!status.reachable);
        assert_eq!(status.worktree_path, None);
        assert_eq!(status.dtach, None);
        assert_eq!(status.mosh_server, None);
    }

    #[test]
    fn ssh_timeout_remains_typed_at_the_status_boundary() {
        let status = probe_with(&ssh(), None, |_, _| {
            Some((SshProbeResult::TimedOut, String::new()))
        });
        assert_eq!(status.probe_result, SshProbeResult::TimedOut);
        assert!(!status.reachable);
    }

}
