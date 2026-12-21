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

/// Deadline for each `ssh -O` control command. They only talk to a local unix
/// socket, so a healthy master answers in milliseconds; a WEDGED master (the
/// case this module exists for) accepts the connection and never replies, and
/// an unbounded wait there would hang the caller past every step deadline.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);

/// Best-effort master health check + stale-socket cleanup for an ssh
/// placement. No-op for every other placement. Never fails — worst case the
/// next exec reports the real error.
pub(crate) fn master_hygiene(placement: &Placement) {
    let Placement::Ssh(p) = placement else {
        return;
    };
    // Connection sharing off for this host (Windows, long path): no master.
    let Some(sock) = control_path(&p.host, p.port) else {
        return;
    };
    master_hygiene_at("ssh", &sock, &p.host, CONTROL_TIMEOUT);
}

/// [`master_hygiene`] for one control socket, with the ssh binary and the
/// per-command deadline explicit (tests substitute a wedged fake `ssh`).
fn master_hygiene_at(ssh_bin: &str, sock: &Path, host: &str, timeout: Duration) {
    if !sock.exists() {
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
    // best-effort: a failure here just means the next exec reports the error.
    let _ = control("exit"); // best-effort: ask the master to exit; failure is fine (see above)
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
}
