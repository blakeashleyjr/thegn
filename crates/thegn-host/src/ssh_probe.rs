//! Bounded, one-shot SSH facts for launch-visible worktree status surfaces.

use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use thegn_core::placement::{Placement, SshPlacement, TransportKind};
use thegn_core::remote::REMOTE_PATH_PRELUDE;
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
    in_flight: std::collections::HashMap<String, std::sync::Arc<ProbeFlight>>,
}

#[derive(Default)]
struct ProbeFlight {
    result: std::sync::Mutex<Option<SshStatus>>,
    ready: std::sync::Condvar,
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
    probe_until(ssh, path, Instant::now() + PROBE_TIMEOUT)
}

/// Probe using a caller-owned deadline shared across a larger SSH phase.
pub(crate) fn probe_until(ssh: &SshPlacement, path: Option<&str>, deadline: Instant) -> SshStatus {
    probe_shared_until(status_cache(), ssh, path, deadline, Instant::now, run_probe)
}

fn status_cache() -> &'static std::sync::Mutex<ProbeCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<ProbeCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(ProbeCache::default()))
}

/// Record a transport failure observed by worktree sync for the same status
/// cache used by `env status` and its control-API report.
pub(crate) fn mark_unreachable(ssh: &SshPlacement) {
    let status = SshStatus {
        host: ssh.host.clone(),
        reachable: false,
        worktree_path: None,
        dtach: None,
        mosh_server: None,
        probe_result: SshProbeResult::Unreachable,
    };
    status_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .record(ssh, Instant::now(), &status);
}

/// The cache lock is held only to read or record a sample, never across the
/// SSH call itself. Callers for one placement wait on the same refresh while
/// distinct placements probe concurrently.
#[cfg(test)]
fn probe_shared_with(
    cache: &std::sync::Mutex<ProbeCache>,
    ssh: &SshPlacement,
    path: Option<&str>,
    now: impl Fn() -> Instant,
    runner: impl FnOnce(&[String], Duration) -> Option<(SshProbeResult, String)>,
) -> SshStatus {
    probe_shared_until(cache, ssh, path, now() + PROBE_TIMEOUT, now, runner)
}

fn probe_shared_until(
    cache: &std::sync::Mutex<ProbeCache>,
    ssh: &SshPlacement,
    path: Option<&str>,
    deadline: Instant,
    now: impl Fn() -> Instant,
    runner: impl FnOnce(&[String], Duration) -> Option<(SshProbeResult, String)>,
) -> SshStatus {
    let lock = || {
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let key = placement_key(ssh);
    let (flight, refresh) = {
        let mut cache = lock();
        if let Some(status) = cache.cached(ssh, path, now()) {
            return status;
        }
        if let Some(flight) = cache.in_flight.get(&key) {
            (flight.clone(), false)
        } else {
            let flight = std::sync::Arc::new(ProbeFlight::default());
            cache.in_flight.insert(key.clone(), flight.clone());
            (flight, true)
        }
    };
    if refresh {
        let remaining = deadline.saturating_duration_since(now());
        let status = if remaining.is_zero() {
            timed_out(ssh, path)
        } else {
            probe_with_timeout(ssh, path, remaining, runner)
        };
        {
            let mut cache = lock();
            cache.record(ssh, now(), &status);
            cache.in_flight.remove(&key);
        }
        let mut result = flight
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *result = Some(status.clone());
        flight.ready.notify_all();
        return status;
    }
    let mut result = flight
        .result
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while result.is_none() {
        let remaining = deadline.saturating_duration_since(now());
        if remaining.is_zero() {
            return timed_out(ssh, path);
        }
        let (next, _) = flight
            .ready
            .wait_timeout(result, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        result = next;
    }
    let mut status = result
        .as_ref()
        .cloned()
        .unwrap_or_else(|| timed_out(ssh, path));
    status.worktree_path = path.map(str::to_owned);
    status
}

#[cfg(test)]
fn probe_cached_with(
    cache: &mut ProbeCache,
    ssh: &SshPlacement,
    path: Option<&str>,
    now: Instant,
    runner: impl FnOnce(&[String], Duration) -> Option<(SshProbeResult, String)>,
) -> SshStatus {
    if let Some(status) = cache.cached(ssh, path, now) {
        return status;
    }
    let status = probe_with(ssh, path, runner);
    cache.record(ssh, now, &status);
    status
}

impl ProbeCache {
    fn cached(
        &mut self,
        ssh: &SshPlacement,
        path: Option<&str>,
        now: Instant,
    ) -> Option<SshStatus> {
        self.entries.retain(|_, (sampled_at, _)| {
            now.saturating_duration_since(*sampled_at) < STATUS_REFRESH_INTERVAL
        });
        let (_, status) = self.entries.get(&placement_key(ssh))?;
        let mut status = status.clone();
        status.worktree_path = path.map(str::to_owned);
        Some(status)
    }

    fn record(&mut self, ssh: &SshPlacement, now: Instant, status: &SshStatus) {
        self.entries
            .insert(placement_key(ssh), (now, status.clone()));
    }
}

/// Identity of one SSH placement for probe sharing: two worktrees with equal
/// keys reach the same host the same way, so one probe answers for both.
pub(crate) fn placement_key(ssh: &SshPlacement) -> String {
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

#[cfg(test)]
pub(crate) fn probe_with(
    ssh: &SshPlacement,
    path: Option<&str>,
    runner: impl FnOnce(&[String], Duration) -> Option<(SshProbeResult, String)>,
) -> SshStatus {
    probe_with_timeout(ssh, path, PROBE_TIMEOUT, runner)
}

fn probe_with_timeout(
    ssh: &SshPlacement,
    path: Option<&str>,
    timeout: Duration,
    runner: impl FnOnce(&[String], Duration) -> Option<(SshProbeResult, String)>,
) -> SshStatus {
    let script = remote_script();
    let remote = ["/bin/sh".to_string(), "-lc".to_string(), script];
    let argv = Placement::Ssh(ssh.clone()).control_argv(&remote);
    let answer = runner(&argv, timeout);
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

fn timed_out(ssh: &SshPlacement, path: Option<&str>) -> SshStatus {
    SshStatus {
        host: ssh.host.clone(),
        reachable: false,
        worktree_path: path.map(str::to_owned),
        dtach: None,
        mosh_server: None,
        probe_result: SshProbeResult::TimedOut,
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
        "{REMOTE_PATH_PRELUDE}if command -v dtach >/dev/null 2>&1; then D=1; else D=0; fi; \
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

/// The jump host of `ssh` as a target of its own: the hop nearest to the
/// destination, reached through any earlier hops. `None` when there is no jump
/// host, or when its spelling is not an ordinary ssh destination.
///
/// `ssh -J` hands the jump connection the `-F` file but neither `-i` nor extra
/// arguments, so those stay with the destination here too.
pub(crate) fn jump_host_placement(ssh: &SshPlacement) -> Option<SshPlacement> {
    let jump = ssh.jump_host.as_deref()?.trim();
    if jump.is_empty() || jump.eq_ignore_ascii_case("none") {
        return None;
    }
    let (earlier, nearest) = match jump.rsplit_once(',') {
        Some((earlier, nearest)) => (Some(earlier.to_string()), nearest.trim()),
        None => (None, jump),
    };
    let nearest = nearest.strip_prefix("ssh://").unwrap_or(nearest);
    let (_, parsed) = thegn_core::host_config::parse_host_target(nearest, None).ok()?;
    if parsed.reach != thegn_core::host_config::HostReach::Ssh {
        return None;
    }
    let mut placement = SshPlacement::plain(
        parsed.ssh.host.clone(),
        parsed.ssh.port,
        false,
        TransportKind::Ssh,
    );
    placement.ssh_config = ssh.ssh_config.clone();
    placement.jump_host = earlier;
    Some(placement)
}

/// Whether a jump host accepts an ssh session, in one bounded call. `None`
/// when the local ssh client could not run, which says nothing about the host.
///
/// Only ssh's own failure status (255) or a timeout counts as unreachable: a
/// jump-only account may refuse every command and still forward connections.
// off-loop: only the synchronous doctor CLI calls this
pub(crate) fn jump_host_answers(jump: &SshPlacement) -> Option<bool> {
    let argv = Placement::Ssh(jump.clone()).control_argv(&["true".to_string()]);
    let (program, args) = argv.split_first()?;
    let mut command = Command::new(program);
    command.args(args);
    let connect = u64::from(thegn_core::remote_tune::ssh_tune().connect_timeout_secs);
    let limits = Limits {
        quiesce_after_leader: Some(Duration::ZERO),
        ..Limits::silent(Duration::from_secs(connect) + PROBE_TIMEOUT)
    };
    let run = thegn_proc::run(&mut command, &limits, &AtomicBool::new(false));
    match &run.end {
        thegn_proc::End::Spawn(_) => None,
        thegn_proc::End::LeaderExited => Some(
            run.exit_status()
                .and_then(|status| status.code())
                .is_some_and(|code| code != 255),
        ),
        _ => Some(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded_remote_command(command: &str) -> String {
        use base64::Engine as _;

        const PREFIX: &str = "/bin/sh -c 'if decoded=$(printf %s ";
        let payload = command
            .strip_prefix(PREFIX)
            .and_then(|command| {
                command
                    .split_once(" | base64 -d 2>/dev/null)")
                    .map(|(payload, _)| payload)
            })
            .expect("fixed SSH wrapper");
        String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(payload)
                .expect("decode SSH command"),
        )
        .expect("SSH command is UTF-8")
    }

    fn ssh() -> SshPlacement {
        SshPlacement::plain("test-host".into(), 22, false, TransportKind::Ssh)
    }

    #[test]
    fn jump_host_placement_targets_the_hop_nearest_the_destination() {
        let mut target = ssh();
        assert_eq!(jump_host_placement(&target), None);

        target.ssh_config = Some("/cfg".into());
        target.identity = Some("/vm-key".into());
        target.extra_args = vec!["-oUser=x".into()];
        target.jump_host = Some("me@example-host:2222".into());
        let jump = jump_host_placement(&target).expect("jump host");
        assert_eq!((jump.host.as_str(), jump.port), ("me@example-host", 2222));
        assert_eq!(jump.ssh_config.as_deref(), Some("/cfg"));
        assert_eq!(jump.jump_host, None);
        assert_eq!(jump.identity, None);
        assert!(jump.extra_args.is_empty());

        target.jump_host = Some("first,ssh://me@second:2200".into());
        let jump = jump_host_placement(&target).expect("last hop");
        assert_eq!((jump.host.as_str(), jump.port), ("me@second", 2200));
        assert_eq!(jump.jump_host.as_deref(), Some("first"));

        for unusable in ["", "none", "-oProxyCommand=id", "a,-oProxyCommand=id"] {
            target.jump_host = Some(unusable.into());
            assert_eq!(jump_host_placement(&target), None, "{unusable}");
        }
    }

    #[test]
    fn one_fake_ssh_probe_reports_env_status_facts_and_path() {
        let status = probe_with(&ssh(), Some("/srv/worktree"), |argv, timeout| {
            assert_eq!(timeout, PROBE_TIMEOUT);
            assert_eq!(argv[0], "ssh");
            let script = decoded_remote_command(argv.last().expect("SSH command"));
            assert!(script.contains("dtach"), "{script}");
            assert!(script.contains("mosh-server"), "{script}");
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
                let remote_command = decoded_remote_command(argv.last().expect("SSH command"));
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
    fn probe_script_starts_with_the_shared_path_prelude() {
        let script = remote_script();
        let body = script
            .strip_prefix(REMOTE_PATH_PRELUDE)
            .expect("shared PATH prelude first");
        assert!(body.starts_with("if command -v dtach "), "{body}");
        assert!(!body.contains("PATH="), "{body}");
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "probe fixture executes the bounded remote shell locally"
    )]
    fn probe_finds_tools_after_a_login_profile_resets_path() {
        use std::os::unix::fs::PermissionsExt as _;

        let home = tempfile::tempdir().expect("temp home");
        let bin = home.path().join(".cargo/bin");
        std::fs::create_dir_all(&bin).expect("prelude directory");
        for tool in ["dtach", "mosh-server"] {
            let path = bin.join(tool);
            std::fs::write(&path, "#!/bin/sh\n").expect("fake tool");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("executable fake tool");
        }
        // The SSH wrapper sets the prelude too, but the probe's login shell reads
        // the profile after that.
        std::fs::write(
            home.path().join(".profile"),
            "PATH=/usr/bin:/bin; export PATH\n",
        )
        .expect("login profile");
        let status = probe_with(&ssh(), None, |argv, _| {
            let output = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(argv.last()?)
                .env("HOME", home.path())
                .env("PATH", "/usr/bin:/bin")
                .output()
                .ok()?;
            Some((
                SshProbeResult::Reachable,
                String::from_utf8_lossy(&output.stdout).into_owned(),
            ))
        });
        assert_eq!(status.dtach, Some(true));
        assert_eq!(status.mosh_server, Some(true));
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
    fn probes_of_distinct_hosts_do_not_wait_on_each_other_behind_the_cache_lock() {
        // Regression (THE-3296): the shared cache lock was held across the SSH
        // call, so concurrent `fleet list` probes of distinct hosts ran one
        // after another. Each fake probe waits until both are in flight; with
        // the lock held across the call the second never starts and the first
        // gives up.
        use std::sync::atomic::Ordering;
        let cache = std::sync::Mutex::new(ProbeCache::default());
        let met = std::sync::atomic::AtomicUsize::new(0);
        let hosts = [
            SshPlacement::plain("build-host-1".into(), 22, false, TransportKind::Ssh),
            SshPlacement::plain("build-host-2".into(), 22, false, TransportKind::Ssh),
        ];
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for host in &hosts {
                let (cache, met, tx) = (&cache, &met, tx.clone());
                scope.spawn(move || {
                    probe_shared_with(cache, host, None, Instant::now, |_, _| {
                        met.fetch_add(1, Ordering::SeqCst);
                        let deadline = Instant::now() + Duration::from_secs(3);
                        while met.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        tx.send(met.load(Ordering::SeqCst) >= 2).unwrap();
                        Some((SshProbeResult::Unreachable, String::new()))
                    });
                });
            }
        });
        drop(tx);
        let seen: Vec<bool> = rx.iter().collect();
        assert_eq!(seen.len(), 2);
        assert!(
            seen[0],
            "the first probe ran alone: the cache lock serialized the probes"
        );
    }

    #[test]
    fn concurrent_refreshes_for_one_placement_share_probe_and_keep_each_path() {
        use std::sync::atomic::Ordering;
        let cache = std::sync::Mutex::new(ProbeCache::default());
        let launches = std::sync::atomic::AtomicUsize::new(0);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let host = ssh();
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        let (second_tx, second_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let (cache, launches, host) = (&cache, &launches, &host);
            scope.spawn(move || {
                let status =
                    probe_shared_with(cache, host, Some("/srv/first"), Instant::now, |_, _| {
                        launches.fetch_add(1, Ordering::SeqCst);
                        started_tx.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(40));
                        Some((
                            SshProbeResult::Reachable,
                            format!("{PROBE_MARKER} DTACH=1 MOSH=0"),
                        ))
                    });
                first_tx.send(status).unwrap();
            });
            started_rx.recv().unwrap();
            scope.spawn(move || {
                let status =
                    probe_shared_with(cache, host, Some("/srv/second"), Instant::now, |_, _| {
                        launches.fetch_add(1, Ordering::SeqCst);
                        Some((SshProbeResult::Unreachable, String::new()))
                    });
                second_tx.send(status).unwrap();
            });
        });
        let first = first_rx.recv().unwrap();
        let second = second_rx.recv().unwrap();
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        assert!(first.reachable);
        assert!(second.reachable);
        assert_eq!(first.worktree_path.as_deref(), Some("/srv/first"));
        assert_eq!(second.worktree_path.as_deref(), Some("/srv/second"));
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

    #[test]
    fn same_placement_waiter_times_out_without_starting_a_second_probe() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let cache = std::sync::Arc::new(std::sync::Mutex::new(ProbeCache::default()));
        let launches = std::sync::Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let first = {
            let cache = std::sync::Arc::clone(&cache);
            let launches = std::sync::Arc::clone(&launches);
            std::thread::spawn(move || {
                probe_shared_until(
                    &cache,
                    &ssh(),
                    None,
                    Instant::now() + Duration::from_secs(30),
                    Instant::now,
                    |_, _| {
                        launches.fetch_add(1, Ordering::SeqCst);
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

        let waited = probe_shared_until(
            &cache,
            &ssh(),
            None,
            Instant::now() + Duration::from_millis(50),
            Instant::now,
            |_, _| {
                launches.fetch_add(1, Ordering::SeqCst);
                Some((
                    SshProbeResult::Reachable,
                    format!("{PROBE_MARKER} DTACH=1 MOSH=0"),
                ))
            },
        );
        assert_eq!(waited.probe_result, SshProbeResult::TimedOut);
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        release_tx.send(()).unwrap();
        assert!(first.join().unwrap().reachable);
    }
}
