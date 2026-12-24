//! ControlMaster hygiene for the host control plane.
//!
//! A wedged/dead ControlMaster socket makes every multiplexed exec fail
//! identically (exit 255, empty stderr) no matter how healthy the network is —
//! the retry ladder would burn its whole budget against a local corpse. Before
//! a connect (and between transport-classified retries) we ask the master how
//! it's doing (`ssh -O check`, a local unix-socket ping) and clear a dead one
//! so the next attempt builds a fresh connection.

use std::path::Path;
use std::time::Duration;

use thegn_core::placement::Placement;
use thegn_core::remote::control_path;
use thegn_core::util::link_identity;

/// Deadline for each `ssh -O` control command. They only talk to a local unix
/// socket, so a healthy master answers in milliseconds; a WEDGED master (the
/// case this module exists for) accepts the connection and never replies, and
/// an unbounded wait there would hang the caller past every step deadline.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);

/// Best-effort master health check + stale-socket cleanup for an ssh
/// placement. No-op for every other placement. Never fails — worst case the
/// next exec reports the real error.
pub(crate) fn master_hygiene(placement: &Placement) {
    master_hygiene_with("ssh", placement, CONTROL_TIMEOUT);
}

/// [`master_hygiene`] with the ssh binary and deadline explicit, so tests drive
/// the production choice of socket with a fake `ssh`.
fn master_hygiene_with(ssh_bin: &str, placement: &Placement, timeout: Duration) {
    let Placement::Ssh(p) = placement else {
        return;
    };
    // Connection sharing off for this target (Windows, jump host, user-managed
    // `-S` socket, long path): no master of ours.
    let Some(sock) = control_path(&p.mux_key()) else {
        return;
    };
    master_hygiene_at(ssh_bin, &sock, &p.host, timeout);
}

/// [`master_hygiene`] for one control socket, with the ssh binary and the
/// per-command deadline explicit (tests substitute a wedged fake `ssh`).
fn master_hygiene_at(ssh_bin: &str, sock: &Path, host: &str, timeout: Duration) {
    let before = link_identity(sock);
    if before.is_none() {
        return; // nothing to check; ssh will build a fresh master
    }
    let control = |op: &str| {
        super::exec_argv(
            &[
                ssh_bin.to_string(),
                "-o".to_string(),
                format!("ControlPath={}", sock.display()),
                "-O".to_string(),
                op.to_string(),
                host.to_string(),
            ],
            timeout,
        )
    };
    if matches!(control("check"), Ok(o) if o.ok) {
        return; // master alive — reuse it
    }
    // Dead or wedged: ask it to exit (unblocks a half-dead master process),
    // then unlink the socket so ControlMaster=auto starts clean.
    // Re-check the inode before each destructive step: another process may have
    // replaced a dead master with a fresh one while `-O check` ran.
    // best-effort: a failure here just means the next exec reports the error.
    if link_identity(sock) != before {
        return;
    }
    let _ = control("exit"); // best-effort: ask the master to exit; failure is fine (see above)
    if link_identity(sock) != before {
        return;
    }
    let _ = std::fs::remove_file(sock); // best-effort: stale socket may already be gone
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::placement::{SshPlacement, TransportKind};

    #[test]
    fn hygiene_is_a_noop_for_local_and_missing_socket() {
        // Local placement: returns immediately.
        master_hygiene(&Placement::Local);
        // Ssh placement with no socket on disk: returns without spawning ssh.
        let p = Placement::Ssh(SshPlacement {
            host: format!("nobody@tg-hygiene-test-{}", std::process::id()),
            port: 1,
            forward_agent: false,
            kind: TransportKind::Ssh,
            ssh_config: None,
            jump_host: None,
            identity: None,
            extra_args: Vec::new(),
        });
        master_hygiene(&p); // must not panic or block
    }

    #[cfg(unix)]
    #[test]
    fn hygiene_is_bounded_against_a_wedged_master_and_clears_its_socket() {
        // Regression: `ssh -O check` / `-O exit` ran with no deadline, so a
        // wedged master that never answers on its socket hung the provisioning
        // thread forever — the exact failure this hygiene exists to clear.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake_ssh = dir.path().join("ssh");
        std::fs::write(&fake_ssh, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sock = dir.path().join("ssh-u@build-host-1:22");
        std::fs::write(&sock, b"").unwrap();
        let started = std::time::Instant::now();
        master_hygiene_at(
            &fake_ssh.to_string_lossy(),
            &sock,
            "u@build-host-1",
            Duration::from_millis(500),
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "hygiene must not wait on a wedged master: {:?}",
            started.elapsed()
        );
        assert!(!sock.exists(), "a wedged master's socket is cleared");
    }

    /// An isolated `THEGN_DIR` short enough for connection sharing to be on,
    /// holding a fake ssh that logs its argv and reports a live master.
    #[cfg(unix)]
    fn short_state_with_fake_ssh() -> (tempfile::TempDir, thegn_core::testenv::IsolatedState) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::Builder::new()
            .prefix("tg")
            .tempdir_in("/tmp")
            .unwrap();
        let fake_ssh = dir.path().join("ssh");
        std::fs::write(
            &fake_ssh,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\n",
                dir.path().join("log").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir(dir.path().join("run")).unwrap();
        let state = thegn_core::testenv::IsolatedState::with_env(&[(
            "THEGN_DIR",
            dir.path().to_str().unwrap(),
        )]);
        (dir, state)
    }

    #[cfg(unix)]
    fn control_paths(argv: &[String]) -> Vec<&str> {
        argv.iter()
            .filter_map(|a| a.strip_prefix("ControlPath="))
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn hygiene_probes_the_control_path_in_the_ssh_argv() {
        // Regression: hygiene keyed the socket by host and port only, while
        // ssh bound a path its own config could rewrite.
        let (dir, _state) = short_state_with_fake_ssh();
        let mut p = SshPlacement::plain("u@build-host-1".into(), 22, false, TransportKind::Ssh);
        p.ssh_config = Some("/lima/ssh.config".into());
        p.identity = Some("/id".into());
        let placement = Placement::Ssh(p);
        let argv = placement.control_argv(&["true".into()]);
        let paths = control_paths(&argv);
        assert_eq!(paths.len(), 1, "{argv:?}");
        let sock = Path::new(paths[0]);
        assert_eq!(sock.parent(), Some(dir.path().join("run").as_path()));
        std::fs::write(sock, b"").unwrap();
        master_hygiene_with(
            &dir.path().join("ssh").to_string_lossy(),
            &placement,
            Duration::from_secs(5),
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("log")).unwrap(),
            format!(
                "-o ControlPath={} -O check u@build-host-1\n",
                sock.display()
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn hygiene_runs_no_ssh_through_a_jump_host() {
        let (dir, _state) = short_state_with_fake_ssh();
        let mut p = SshPlacement::plain("u@build-host-1".into(), 22, false, TransportKind::Ssh);
        p.jump_host = Some("bastion".into());
        let placement = Placement::Ssh(p);
        let argv = placement.control_argv(&["true".into()]);
        assert_eq!(control_paths(&argv), ["none"]);
        master_hygiene_with(
            &dir.path().join("ssh").to_string_lossy(),
            &placement,
            Duration::from_secs(5),
        );
        assert!(!dir.path().join("log").exists());
    }

    #[cfg(unix)]
    #[test]
    fn hygiene_leaves_a_user_managed_socket_alone() {
        let (dir, _state) = short_state_with_fake_ssh();
        let sock = dir.path().join("user.sock");
        std::fs::write(&sock, b"").unwrap();
        let mut p = SshPlacement::plain("u@build-host-1".into(), 22, false, TransportKind::Ssh);
        p.extra_args = vec!["-S".into(), sock.display().to_string()];
        let placement = Placement::Ssh(p);
        let argv = placement.control_argv(&["true".into()]);
        assert!(control_paths(&argv).is_empty(), "{argv:?}");
        master_hygiene_with(
            &dir.path().join("ssh").to_string_lossy(),
            &placement,
            Duration::from_secs(5),
        );
        assert!(!dir.path().join("log").exists());
        assert!(sock.exists());
    }

    /// Run hygiene against a fake ssh that logs each `-O` op and, on `op`,
    /// replaces the socket the way a peer's fresh master would. Returns the ops.
    #[cfg(unix)]
    fn hygiene_with_a_peer_rebuilding_on(op: &str) -> (bool, String) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("ssh-0123456789abcdef");
        let log = dir.path().join("log");
        std::fs::write(&sock, b"").unwrap();
        let fake_ssh = dir.path().join("ssh");
        // Create then rename: `rm` first could hand the new file the old inode.
        std::fs::write(
            &fake_ssh,
            format!(
                "#!/bin/sh\necho \"$4\" >> '{log}'\n\
                 if [ \"$4\" = {op} ]; then : > '{sock}.new'; mv '{sock}.new' '{sock}'; fi\n\
                 exit 1\n",
                log = log.display(),
                sock = sock.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        master_hygiene_at(
            &fake_ssh.to_string_lossy(),
            &sock,
            "u@build-host-1",
            Duration::from_secs(5),
        );
        (sock.exists(), std::fs::read_to_string(&log).unwrap())
    }

    #[cfg(unix)]
    #[test]
    fn hygiene_leaves_a_socket_a_peer_rebuilt() {
        // Rebuilt during the check: neither asked to exit nor unlinked.
        assert_eq!(
            hygiene_with_a_peer_rebuilding_on("check"),
            (true, "check\n".to_string())
        );
        // Rebuilt during the exit: not unlinked.
        assert_eq!(
            hygiene_with_a_peer_rebuilding_on("exit"),
            (true, "check\nexit\n".to_string())
        );
    }
}
