//! Bounded, one-shot SSH facts for launch-visible worktree status surfaces.

use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use thegn_core::placement::{Placement, SshPlacement};
use thegn_proc::{Limits, Stream};

const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const PROBE_WAIT_TIMEOUT: Duration = Duration::from_secs(6);
const PROBE_MARKER: &str = "THEGN_SSH_PROBE";
/// SSH status can be read from several report surfaces. Refresh at most once
/// every five minutes per placement, even when `env status --watch` ticks more
/// often or control API clients request the same status repeatedly.
const STATUS_REFRESH_INTERVAL: Duration = Duration::from_secs(300);

/// One placement's last observation. Each placement has its own lock, so a
/// slow probe of one host never holds up status for another; same-placement
/// callers wait for the in-flight answer up to their own deadline.
type ProbeSlot = Arc<ProbeSlotState>;

struct ProbeSlotState {
    state: Mutex<ProbeState>,
    changed: Condvar,
}

enum ProbeState {
    Vacant,
    InFlight,
    Cached(Instant, SshStatus),
}

#[derive(Default)]
struct ProbeCache {
    entries: std::collections::HashMap<String, ProbeSlot>,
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
    static CACHE: std::sync::OnceLock<Mutex<ProbeCache>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(ProbeCache::default()));
    probe_cached_with(cache, ssh, path, Instant::now(), run_probe)
}

fn probe_cached_with(
    cache: &Mutex<ProbeCache>,
    ssh: &SshPlacement,
    path: Option<&str>,
    now: Instant,
    runner: impl FnOnce(&[String], Duration) -> Option<(SshProbeResult, String)>,
) -> SshStatus {
    probe_cached_with_budget(cache, ssh, path, now, PROBE_WAIT_TIMEOUT, runner)
}

fn probe_cached_with_budget(
    cache: &Mutex<ProbeCache>,
    ssh: &SshPlacement,
    path: Option<&str>,
    now: Instant,
    wait_timeout: Duration,
    runner: impl FnOnce(&[String], Duration) -> Option<(SshProbeResult, String)>,
) -> SshStatus {
    let fresh =
        |sampled_at: &Instant| now.saturating_duration_since(*sampled_at) < STATUS_REFRESH_INTERVAL;
    // Hold the map lock only to find the slot, never across the probe.
    let slot = {
        let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache.entries.retain(|_, slot| {
            // A slot with another owner or an in-flight probe is kept.
            Arc::strong_count(slot) > 1
                || slot
                    .state
                    .try_lock()
                    .map(|entry| match &*entry {
                        ProbeState::Cached(at, _) => fresh(at),
                        ProbeState::Vacant | ProbeState::InFlight => false,
                    })
                    .unwrap_or(true)
        });
        Arc::clone(cache.entries.entry(placement_key(ssh)).or_insert_with(|| {
            Arc::new(ProbeSlotState {
                state: Mutex::new(ProbeState::Vacant),
                changed: Condvar::new(),
            })
        }))
    };

    let deadline = Instant::now() + wait_timeout;
    let mut state = slot.state.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        match &*state {
            ProbeState::Cached(sampled_at, status) if fresh(sampled_at) => {
                let mut status = status.clone();
                status.worktree_path = path.map(str::to_owned);
                return status;
            }
            ProbeState::InFlight => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return timed_out_status(ssh, path);
                }
                let (next_state, wait) = slot
                    .changed
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(PoisonError::into_inner);
                state = next_state;
                if wait.timed_out() && matches!(*state, ProbeState::InFlight) {
                    return timed_out_status(ssh, path);
                }
            }
            ProbeState::Vacant | ProbeState::Cached(_, _) => {
                *state = ProbeState::InFlight;
                break;
            }
        }
    }
    drop(state);

    let status = probe_with(ssh, path, runner);
    let mut state = slot.state.lock().unwrap_or_else(PoisonError::into_inner);
    *state = ProbeState::Cached(now, status.clone());
    slot.changed.notify_all();
    status
}

fn timed_out_status(ssh: &SshPlacement, path: Option<&str>) -> SshStatus {
    SshStatus {
        host: ssh.host.clone(),
        reachable: false,
        worktree_path: path.map(str::to_owned),
        dtach: None,
        mosh_server: None,
        probe_result: SshProbeResult::TimedOut,
    }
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
        // Keep a bounded complete marker line while draining arbitrary profile output.
        stdout: Stream::Consume,
        stderr: Stream::Null,
        quiesce_after_leader: Some(Duration::ZERO),
        ..Limits::silent(timeout)
    };
    let mut line = Vec::with_capacity(128);
    let mut record = Vec::new();
    let mut overflow = false;
    let run = thegn_proc::run_consuming(
        &mut command,
        &limits,
        &AtomicBool::new(false),
        &mut |bytes| {
            if !record.is_empty() {
                return;
            }
            for byte in bytes {
                if *byte == b'\n' {
                    if !overflow && line.starts_with(b"THEGN_SSH_PROBE ") {
                        record.extend_from_slice(&line);
                    }
                    line.clear();
                    overflow = false;
                } else if !overflow {
                    if line.len() < 4096 {
                        line.push(*byte);
                    } else {
                        line.clear();
                        overflow = true;
                    }
                }
            }
        },
    );
    let success = run.success();
    let result = match &run.end {
        thegn_proc::End::TimedOut => SshProbeResult::TimedOut,
        thegn_proc::End::LeaderExited if success => SshProbeResult::Reachable,
        _ => SshProbeResult::Unreachable,
    };
    Some((result, String::from_utf8_lossy(&record).into_owned()))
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
        let cache = Mutex::new(ProbeCache::default());
        let start = Instant::now();
        let mut launches = 0;
        for elapsed_secs in (0..3600).step_by(5) {
            let status = probe_cached_with(
                &cache,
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
        let cache = Mutex::new(ProbeCache::default());
        let start = Instant::now();
        let mut launches = 0;
        for (elapsed, path) in [
            (0, "/srv/first"),
            (299, "/srv/second"),
            (300, "/srv/second"),
        ] {
            let status = probe_cached_with(
                &cache,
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
    #[test]
    fn a_slow_probe_of_one_host_does_not_block_status_for_another() {
        let cache = Arc::new(Mutex::new(ProbeCache::default()));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let slow = {
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || {
                probe_cached_with(&cache, &ssh(), None, Instant::now(), |_, _| {
                    started_tx.send(()).unwrap();
                    assert!(release_rx.recv_timeout(Duration::from_secs(30)).is_ok());
                    Some((SshProbeResult::TimedOut, String::new()))
                })
            })
        };
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let other = {
            let cache = Arc::clone(&cache);
            std::thread::spawn(move || {
                let other =
                    SshPlacement::plain("build-host-1".into(), 22, false, TransportKind::Ssh);
                let status = probe_cached_with(&cache, &other, None, Instant::now(), |_, _| {
                    Some((
                        SshProbeResult::Reachable,
                        format!("{PROBE_MARKER} DTACH=1 MOSH=1"),
                    ))
                });
                done_tx.send(status.reachable).unwrap();
            })
        };
        let other_answer = done_rx.recv_timeout(Duration::from_secs(5));
        release_tx.send(()).unwrap();
        slow.join().unwrap();
        other.join().unwrap();
        assert_eq!(
            other_answer,
            Ok(true),
            "status for build-host-1 waited on test-host's probe"
        );
    }

    #[test]
    fn concurrent_requests_for_one_placement_share_a_single_probe() {
        let cache = Arc::new(Mutex::new(ProbeCache::default()));
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let cache = Arc::clone(&cache);
                let launches = Arc::clone(&launches);
                std::thread::spawn(move || {
                    probe_cached_with(&cache, &ssh(), None, Instant::now(), |_, _| {
                        launches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(50));
                        Some((
                            SshProbeResult::Reachable,
                            format!("{PROBE_MARKER} DTACH=0 MOSH=0"),
                        ))
                    })
                })
            })
            .collect();
        for thread in threads {
            assert!(thread.join().unwrap().reachable);
        }
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn same_placement_waiter_times_out_without_starting_a_second_probe() {
        let cache = Arc::new(Mutex::new(ProbeCache::default()));
        let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let first = {
            let cache = Arc::clone(&cache);
            let launches = Arc::clone(&launches);
            std::thread::spawn(move || {
                probe_cached_with_budget(
                    &cache,
                    &ssh(),
                    None,
                    Instant::now(),
                    Duration::from_secs(1),
                    |_, _| {
                        launches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        started_tx.send(()).unwrap();
                        assert!(release_rx.recv_timeout(Duration::from_secs(30)).is_ok());
                        Some((
                            SshProbeResult::Reachable,
                            format!("{PROBE_MARKER} DTACH=1 MOSH=0"),
                        ))
                    },
                )
            })
        };
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let waiter = {
            let cache = Arc::clone(&cache);
            let launches = Arc::clone(&launches);
            std::thread::spawn(move || {
                probe_cached_with_budget(
                    &cache,
                    &ssh(),
                    None,
                    Instant::now(),
                    Duration::from_millis(50),
                    |_, _| {
                        launches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Some((
                            SshProbeResult::Reachable,
                            format!("{PROBE_MARKER} DTACH=1 MOSH=0"),
                        ))
                    },
                )
            })
        };
        let waited = waiter.join().unwrap();
        assert_eq!(waited.probe_result, SshProbeResult::TimedOut);
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
        release_tx.send(()).unwrap();
        assert!(first.join().unwrap().reachable);
    }

}
