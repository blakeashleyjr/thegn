//! Bounded inspection of directories mounted into the sealed merge gate.

use std::path::Path;

/// Result of inspecting a configured mount for unix sockets.
pub(crate) enum SocketScan {
    /// The inspected tree contained no socket and was fully traversed.
    Clear,
    /// A unix socket was found.
    Found,
    /// The walk could not inspect every relevant entry.
    Incomplete,
}

/// Inspect a configured directory mount without following child symlinks.
pub(crate) fn scan_for_socket(root: &Path) -> SocketScan {
    #[cfg(unix)]
    {
        scan_unix(root)
    }
    #[cfg(not(unix))]
    {
        let _root = root;
        SocketScan::Clear
    }
}

#[cfg(unix)]
fn scan_unix(root: &Path) -> SocketScan {
    use std::os::unix::fs::FileTypeExt;

    /// Directory levels the walk descends into a mount.
    const SOCKET_WALK_DEPTH: usize = 4;
    /// Directory entries the walk inspects before giving up.
    const SOCKET_WALK_ENTRIES: usize = 10_000;
    let mut budget = SOCKET_WALK_ENTRIES;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return SocketScan::Incomplete;
        };
        for entry in entries {
            if budget == 0 {
                return SocketScan::Incomplete;
            }
            budget -= 1;
            let Ok(entry) = entry else {
                return SocketScan::Incomplete;
            };
            let Ok(kind) = entry.file_type() else {
                return SocketScan::Incomplete;
            };
            if kind.is_socket() {
                return SocketScan::Found;
            }
            if kind.is_symlink() {
                // A link can expose entries that this bounded, no-follow walk
                // cannot account for, so do not treat the tree as clear.
                return SocketScan::Incomplete;
            }
            if kind.is_dir() {
                if depth >= SOCKET_WALK_DEPTH {
                    return SocketScan::Incomplete;
                }
                stack.push((entry.path(), depth + 1));
            }
        }
    }
    SocketScan::Clear
}

#[cfg(all(test, unix))]
mod tests {
    use super::{SocketScan, scan_for_socket};
    use thegn_core::config::Network;
    use thegn_core::sandbox::{Mount, SandboxSpec};

    #[test]
    fn scans_nested_directory_mounts_for_sockets() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(matches!(scan_for_socket(dir.path()), SocketScan::Clear));
        let _listener = std::os::unix::net::UnixListener::bind(nested.join("agent.1")).unwrap();
        assert!(matches!(scan_for_socket(dir.path()), SocketScan::Found));
    }

    #[test]
    fn refuses_to_call_a_tree_clear_when_a_symlink_cannot_be_scanned() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("elsewhere", dir.path().join("link")).unwrap();
        assert!(matches!(
            scan_for_socket(dir.path()),
            SocketScan::Incomplete
        ));
    }

    #[test]
    fn gate_mount_policy_skips_discarded_checkout_and_refuses_retained_socket_mount() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("repo");
        let configured = dir.path().join("configured");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::create_dir_all(&configured).unwrap();
        let _main_socket =
            std::os::unix::net::UnixListener::bind(checkout.join("main.sock")).unwrap();
        let _configured_socket =
            std::os::unix::net::UnixListener::bind(configured.join("configured.sock")).unwrap();

        let spec = SandboxSpec {
            worktree: checkout.clone(),
            network: Network::None,
            mounts: vec![
                Mount {
                    host: checkout.to_string_lossy().into_owned(),
                    dest: checkout.to_string_lossy().into_owned(),
                    ro: true,
                    cache: false,
                },
                Mount {
                    host: configured.to_string_lossy().into_owned(),
                    dest: "/configured".into(),
                    ro: true,
                    cache: false,
                },
            ],
            ..SandboxSpec::default()
        };
        let common_git = checkout.join(".git");
        let reason = crate::gate_sandbox::refused_mount(&spec, &common_git)
            .expect("retained configured mount refused");
        assert!(reason.contains("/configured"), "{reason}");
        assert!(reason.contains("contains a host socket"), "{reason}");

        let mut without_configured = spec.clone();
        without_configured.mounts.pop();
        assert_eq!(
            crate::gate_sandbox::refused_mount(&without_configured, &common_git),
            None,
            "the checkout socket is harmless because the gate drops that mount"
        );
    }

    #[test]
    fn gate_mount_policy_reports_an_incomplete_scan_as_an_infrastructure_hold() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("repo");
        let configured = dir.path().join("configured");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::create_dir_all(&configured).unwrap();
        std::os::unix::fs::symlink("unscanned", configured.join("link")).unwrap();
        let spec = SandboxSpec {
            worktree: checkout.clone(),
            network: Network::None,
            mounts: vec![Mount {
                host: configured.to_string_lossy().into_owned(),
                dest: "/configured".into(),
                ro: true,
                cache: false,
            }],
            ..SandboxSpec::default()
        };

        let reason = crate::gate_sandbox::refused_mount(&spec, &checkout.join(".git"))
            .expect("an incomplete scan is refused");
        assert!(reason.contains("socket scan was incomplete"), "{reason}");
        assert!(reason.contains("infrastructure hold"), "{reason}");
    }
}
