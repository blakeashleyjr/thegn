//! Who is on the other end of the daemon's unix socket.
//!
//! The control socket carries the user's keystrokes and the daemon's screen
//! contents, and it authenticates the *client* by uid; it is the client's job
//! to authenticate the *server* the same way, or a squatter that got a socket
//! path into a directory it can write (a `/tmp` fallback, a misconfigured
//! runtime dir, a path inherited through the environment) receives that
//! traffic. These are the two checks `thegn_svc::ipc::connect_unix_as`
//! makes, ported here because `thegn-svc` carries a database and native
//! substrates this client must not link:
//!
//! 1. the socket's parent directory is a real (not symlinked) directory,
//!    owned by this user, without group/other write;
//! 2. the peer that accepted the connection runs as this user.

use std::io;
use std::path::Path;

/// The effective uid of this process.
pub(super) fn effective_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Refuse a socket whose parent directory another user could have planted
/// the socket in.
pub(super) fn verify_socket_parent(path: &Path, euid: u32) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let parent = match path.parent() {
        Some(p) if p.as_os_str().is_empty() => Path::new("."),
        Some(p) => p,
        None => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unix socket has no parent directory",
            ));
        }
    };
    let metadata = std::fs::symlink_metadata(parent)?;
    if metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is a symlink", parent.display()),
        ));
    }
    let mode = metadata.mode() & 0o777;
    if !metadata.is_dir() || metadata.uid() != euid || mode & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} must be an owner-owned directory without group/other write permission \
                 (found uid {}, mode {mode:04o})",
                parent.display(),
                metadata.uid(),
            ),
        ));
    }
    Ok(())
}

/// The peer that accepted the connection must be this user.
pub(super) fn peer_allowed(peer_uid: Option<u32>, euid: u32) -> io::Result<()> {
    if peer_uid == Some(euid) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("unix control server uid {peer_uid:?} does not match client uid {euid}"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn kind(r: io::Result<()>) -> Option<io::ErrorKind> {
        r.err().map(|e| e.kind())
    }

    #[test]
    fn only_our_own_uid_may_serve_the_socket() {
        assert!(peer_allowed(Some(1000), 1000).is_ok());
        for (peer, euid) in [(Some(0), 1000), (Some(1001), 1000), (None, 1000)] {
            assert_eq!(
                kind(peer_allowed(peer, euid)),
                Some(io::ErrorKind::PermissionDenied),
                "{peer:?} vs {euid}"
            );
        }
        assert!(
            peer_allowed(Some(0), 1000)
                .unwrap_err()
                .to_string()
                .contains("does not match")
        );
    }

    #[test]
    fn the_parent_directory_must_be_ours_and_closed_to_others() {
        let euid = effective_uid();
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("runtime");
        std::fs::create_dir(&dir).unwrap();
        let sock = dir.join("daemon.sock");

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(verify_socket_parent(&sock, euid).is_ok());
        // Group/other write lets another user replace the socket.
        for mode in [0o770, 0o707, 0o777, 0o720] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                kind(verify_socket_parent(&sock, euid)),
                Some(io::ErrorKind::PermissionDenied),
                "{mode:o}"
            );
        }
        // Read/search for others is fine (the socket itself is guarded).
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(verify_socket_parent(&sock, euid).is_ok());
        // Owned by someone else.
        assert_eq!(
            kind(verify_socket_parent(&sock, euid.wrapping_add(1))),
            Some(io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn a_symlinked_or_missing_parent_is_refused() {
        let euid = effective_uid();
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            kind(verify_socket_parent(&link.join("daemon.sock"), euid)),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert!(verify_socket_parent(&tmp.path().join("absent/daemon.sock"), euid).is_err());
        // A parent that is a file, not a directory.
        let file = tmp.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(
            kind(verify_socket_parent(&file.join("daemon.sock"), euid)),
            Some(io::ErrorKind::PermissionDenied)
        );
    }
}
