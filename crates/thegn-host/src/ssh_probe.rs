//! Bounded, one-shot SSH facts for launch-visible worktree status surfaces.

use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use thegn_core::placement::{Placement, SshPlacement};
use thegn_proc::{Limits, Stream};

const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const PROBE_MARKER: &str = "THEGN_SSH_PROBE";
/// SSH status can be read from several report surfaces. Refresh at most once
/// every five minutes per placement, even when `env status --watch` ticks more
/// often or control API clients request the same status repeatedly.
const STATUS_REFRESH_INTERVAL: Duration = Duration::from_secs(300);

#[derive(Default)]
struct ProbeCache {
    entries: std::collections::HashMap<String, (Instant, SshStatus)>,
}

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
    let cache = status_cache();
    let mut cache = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    probe_cached_with(&mut cache, ssh, path, Instant::now(), run_probe)
}

fn status_cache() -> &'static std::sync::Mutex<ProbeCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<ProbeCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(ProbeCache::default()))
}

/// Record a transport failure observed by worktree sync for the same status
/// cache used by `env status` and its control-API report.
pub(crate) fn mark_unreachable(ssh: &SshPlacement) {
    let mut cache = status_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.entries.insert(
        placement_key(ssh),
        (
            Instant::now(),
            SshStatus {
                host: ssh.host.clone(),
                reachable: false,
                worktree_path: None,
                dtach: None,
                mosh_server: None,
                probe_result: SshProbeResult::Unreachable,
            },
        ),
    );
}

fn probe_cached_with(
    cache: &mut ProbeCache,
    ssh: &SshPlacement,
    path: Option<&str>,
    now: Instant,
    runner: impl FnOnce(&[String], Duration) -> Option<(SshProbeResult, String)>,
) -> SshStatus {
    cache.entries.retain(|_, (sampled_at, _)| {
        now.saturating_duration_since(*sampled_at) < STATUS_REFRESH_INTERVAL
    });
    let key = placement_key(ssh);
    if let Some((sampled_at, status)) = cache.entries.get(&key)
        && now.saturating_duration_since(*sampled_at) < STATUS_REFRESH_INTERVAL
    {
        let mut status = status.clone();
        status.worktree_path = path.map(str::to_owned);
        return status;
    }
    let status = probe_with(ssh, path, runner);
    cache.entries.insert(key, (now, status.clone()));
    status
}

fn placement_key(ssh: &SshPlacement) -> String {
    format!(
        "{}:{}:{:?}:{}:{:?}:{:?}:{:?}:{:?}",
        ssh.host,
        ssh.port,
        ssh.kind,
        ssh.forward_agent,
        ssh.ssh_config,
        ssh.jump_host,
        ssh.identity,
        ssh.extra_args,
    )
}

pub(crate) fn probe_with(
    ssh: &SshPlacement,
    path: Option<&str>,
    runner: impl FnOnce(&[String], Duration) -> Option<(SshProbeResult, String)>,
) -> SshStatus {
    let script = remote_script();
    let remote = ["/bin/sh".to_string(), "-lc".to_string(), script];
    let argv = Placement::Ssh(ssh.clone()).control_argv(&remote);
    let answer = runner(&argv, PROBE_TIMEOUT);
    let (probe_result, facts) = match answer {
        Some((SshProbeResult::TimedOut, _)) => (SshProbeResult::TimedOut, None),
        Some((SshProbeResult::Unreachable, _)) | None => (SshProbeResult::Unreachable, None),
        Some((SshProbeResult::Reachable, stdout)) => match parse_probe_record(&stdout) {
            Some(facts) => (SshProbeResult::Reachable, Some(facts)),
            None => (SshProbeResult::Unreachable, None),
        },
    };
    let (reachable, dtach, mosh_server) = match facts {
        Some((dtach, mosh_server)) => (true, Some(dtach), Some(mosh_server)),
        None => (false, None, None),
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

fn parse_probe_record(stdout: &str) -> Option<(bool, bool)> {
    stdout.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != PROBE_MARKER {
            return None;
        }
        let dtach = fields.next()?.strip_prefix("DTACH=")?;
        let mosh = fields.next()?.strip_prefix("MOSH=")?;
        if fields.next().is_some() {
            return None;
        }
        Some((parse_flag(dtach)?, parse_flag(mosh)?))
    })
}

fn parse_flag(value: &str) -> Option<bool> {
    match value {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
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
            Some((
                SshProbeResult::Reachable,
                format!("{PROBE_MARKER} DTACH=1 MOSH=0"),
            ))
        });
        assert_eq!(status.host, "test-host");
        assert!(status.reachable);
        assert_eq!(status.worktree_path.as_deref(), Some("/srv/worktree"));
        assert_eq!(status.dtach, Some(true));
        assert_eq!(status.mosh_server, Some(false));
    }

    #[test]
    fn fake_ssh_probe_reports_dtach_mosh_and_neither_matrix() {
        for (answer, expected_dtach, expected_mosh) in [
            ("DTACH=1 MOSH=0", true, false),
            ("DTACH=0 MOSH=1", false, true),
            ("DTACH=0 MOSH=0", false, false),
        ] {
            let status = probe_with(&ssh(), None, |argv, _| {
                // OpenSSH joins arguments after the host into one remote command.
                // control_argv quotes the whole `sh -lc <script>` invocation so
                // that joining and reparsing preserves the script as one argument.
                let remote_command = argv.last().expect("quoted remote command");
                assert!(remote_command.contains("/bin/sh"), "{remote_command}");
                assert!(remote_command.contains("-lc"), "{remote_command}");
                assert!(
                    remote_command.contains("command -v dtach"),
                    "{remote_command}"
                );
                Some((
                    SshProbeResult::Reachable,
                    format!("{PROBE_MARKER} {answer}"),
                ))
            });
            assert_eq!(status.dtach, Some(expected_dtach), "{answer}");
            assert_eq!(status.mosh_server, Some(expected_mosh), "{answer}");
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "probe fixture executes the bounded remote shell locally"
    )]
    fn fake_openssh_argument_joining_preserves_the_probe_shell_command() {
        let Some(shell) = thegn_core::util::which_path("sh") else {
            return;
        };
        let status = probe_with(&ssh(), None, |argv, _| {
            let host = argv.iter().position(|arg| arg == "test-host")?;
            let remote = argv[host + 1..]
                .iter()
                .filter(|arg| arg.as_str() != "--")
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            let output = std::process::Command::new(&shell)
                .arg("-c")
                .arg(remote)
                .output()
                .ok()?;
            Some((
                if output.status.success() {
                    SshProbeResult::Reachable
                } else {
                    SshProbeResult::Unreachable
                },
                String::from_utf8_lossy(&output.stdout).into_owned(),
            ))
        });
        assert!(status.reachable);
        assert!(status.dtach.is_some());
        assert!(status.mosh_server.is_some());
    }

    #[test]
    fn fake_ssh_probe_ignores_banner_fragments_and_incomplete_records() {
        for stdout in [
            format!("login banner DTACH=1 MOSH=1\n{PROBE_MARKER} DTACH=1"),
            format!("{PROBE_MARKER} DTACH=0\n{PROBE_MARKER} MOSH=1"),
            format!("{PROBE_MARKER} DTACH=1 MOSH=1 EXTRA=1"),
        ] {
            let status = probe_with(&ssh(), None, |_, _| {
                Some((SshProbeResult::Reachable, stdout))
            });
            assert!(!status.reachable);
            assert_eq!(status.dtach, None);
            assert_eq!(status.mosh_server, None);
        }
        let status = probe_with(&ssh(), None, |_, _| {
            Some((
                SshProbeResult::Reachable,
                format!("banner MOSH=1\n{PROBE_MARKER} DTACH=0 MOSH=1\n"),
            ))
        });
        assert!(status.reachable);
        assert_eq!(status.dtach, Some(false));
        assert_eq!(status.mosh_server, Some(true));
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

    #[test]
    fn idle_five_second_status_refreshes_launch_at_most_twelve_probes_per_hour() {
        let mut cache = ProbeCache::default();
        let start = Instant::now();
        let mut launches = 0;
        for elapsed_secs in (0..3600).step_by(5) {
            let status = probe_cached_with(
                &mut cache,
                &ssh(),
                Some("/srv/worktree"),
                start + Duration::from_secs(elapsed_secs as u64),
                |_, _| {
                    launches += 1;
                    Some((
                        SshProbeResult::Reachable,
                        format!("{PROBE_MARKER} DTACH=1 MOSH=0"),
                    ))
                },
            );
            assert!(status.reachable);
            assert_eq!(status.worktree_path.as_deref(), Some("/srv/worktree"));
        }
        assert_eq!(launches, 12);
    }

    #[test]
    fn cached_status_refreshes_at_five_minutes_and_uses_the_requested_path() {
        let mut cache = ProbeCache::default();
        let start = Instant::now();
        let mut launches = 0;
        for (elapsed, path) in [
            (0, "/srv/first"),
            (299, "/srv/second"),
            (300, "/srv/second"),
        ] {
            let status = probe_cached_with(
                &mut cache,
                &ssh(),
                Some(path),
                start + Duration::from_secs(elapsed),
                |_, _| {
                    launches += 1;
                    Some((
                        SshProbeResult::Reachable,
                        format!("{PROBE_MARKER} DTACH=0 MOSH=1"),
                    ))
                },
            );
            assert_eq!(status.worktree_path.as_deref(), Some(path));
        }
        assert_eq!(launches, 2);
    }
}
