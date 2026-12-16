//! ssh-config ownership shim for bwrap sandboxes.

use std::path::Path;

use thegn_core::sandbox;

fn ssh_mount(home: &str, staged_dir: &Path) -> sandbox::Mount {
    sandbox::Mount {
        host: staged_dir.to_string_lossy().into_owned(),
        dest: format!("{home}/.ssh"),
        ro: true,
        cache: false,
    }
}

/// Unprivileged bwrap can expose a Nix store-backed `~/.ssh/config` with an
/// owner ssh rejects. Stage the flattened config and known_hosts in a private
/// directory and bind that directory over `~/.ssh`; private keys are omitted
/// and authentication continues through the forwarded agent socket. Bwrap
/// only, with a read-only home and no sealed home.
pub(crate) fn apply(spec: &mut sandbox::SandboxSpec) {
    if spec.backend != sandbox::Backend::Bwrap || spec.seal_home.is_some() {
        return;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let home_mounted =
        !home.is_empty() && spec.mounts.iter().any(|m| m.dest == home || m.dest == "/");
    if home_mounted && spec.read_only_root {
        let ssh_path = Path::new(&home).join(".ssh");
        mount_admitted_agent_socket(spec);
        if let Some(staged_dir) = sandbox::prepare_ssh_dir_for_mounts(&spec.mounts) {
            let after_home = spec
                .mounts
                .iter()
                .rposition(|mount| {
                    let dest = Path::new(&mount.dest);
                    dest != ssh_path.as_path() && ssh_path.starts_with(dest)
                })
                .map_or(0, |index| index + 1);
            let before_explicit = spec
                .mounts
                .iter()
                .position(|mount| Path::new(&mount.dest).starts_with(&ssh_path))
                .unwrap_or(spec.mounts.len());
            let insert_at = after_home.max(before_explicit.min(spec.mounts.len()));
            spec.mounts.insert(insert_at, ssh_mount(&home, &staged_dir));
            if !has_git_ssh_command(spec) {
                let path = format!("{home}/.ssh/config");
                spec.env_overrides
                    .insert("GIT_SSH_COMMAND".to_string(), format!("ssh -F {path}"));
            }
            return;
        }
    }

    // Preserve the old Git-only ownership workaround for open panes and when
    // no staging source is available. Explicit child mounts are ordered after
    // the staged directory bind and retain their configured precedence. Enable
    // the override only when a mount exposes the generated file at the exact
    // path passed to `ssh -F`.
    if !has_git_ssh_command(spec)
        && let Some(path) = sandbox::prepare_ssh_config()
        && ssh_config_visible(&path, &spec.mounts)
    {
        spec.env_overrides
            .insert("GIT_SSH_COMMAND".to_string(), format!("ssh -F {path}"));
    }
}

/// Whether a mount maps the host config onto the identical path used by
/// `ssh -F`. A destination ancestor alone does not prove the copied file is
/// visible there when the mount remaps a different source directory.
fn ssh_config_visible(path: &str, mounts: &[sandbox::Mount]) -> bool {
    let config = std::path::Path::new(path);
    config.is_absolute()
        && mounts.iter().any(|mount| {
            let host = std::path::Path::new(&mount.host);
            let dest = std::path::Path::new(&mount.dest);
            host.is_absolute()
                && dest.is_absolute()
                && config
                    .strip_prefix(host)
                    .is_ok_and(|relative| dest.join(relative) == config)
        })
}

#[cfg(all(test, target_os = "linux"))]
mod visibility_tests {
    use super::ssh_config_visible;
    use thegn_core::sandbox::Mount;

    fn mount(host: &str, dest: &str) -> Mount {
        Mount {
            host: host.to_string(),
            dest: dest.to_string(),
            ro: false,
            cache: false,
        }
    }

    #[test]
    fn same_path_parent_mounts_expose_generated_config() {
        let config = "/home/u/.local/state/thegn/sandbox/ssh_config";
        assert!(ssh_config_visible(config, &[mount("/home", "/home")]));
        assert!(ssh_config_visible(config, &[mount("/", "/")]));
        assert!(!ssh_config_visible(
            config,
            &[mount("/nix/store", "/nix/store")]
        ));
        assert!(!ssh_config_visible("", &[mount("/", "/")]));
        assert!(!ssh_config_visible("home/u/config", &[mount("/", "/")]));
    }

    #[test]
    fn remapped_parent_mount_does_not_expose_config_at_ssh_path() {
        let config = "/home/u/.local/state/thegn/sandbox/ssh_config";
        assert!(ssh_config_visible(config, &[mount("/home/", "/home/")]));
        assert!(ssh_config_visible(config, &[mount("/", "/")]));
        assert!(!ssh_config_visible(
            config,
            &[mount("/home/u/src", "/home/u/src")]
        ));
        assert!(!ssh_config_visible(
            config,
            &[mount("/srv/sandbox-home", "/home")]
        ));
        assert!(!ssh_config_visible(
            config,
            &[mount("/home/u", "/home/user")]
        ));
    }
}

fn has_git_ssh_command(spec: &sandbox::SandboxSpec) -> bool {
    spec.env_overrides.contains_key("GIT_SSH_COMMAND")
        || spec.env.iter().any(|(key, _)| key == "GIT_SSH_COMMAND")
}

fn mount_admitted_agent_socket(spec: &mut sandbox::SandboxSpec) {
    let Some((_, path)) = spec.env.iter().find(|(key, _)| key == "SSH_AUTH_SOCK") else {
        return;
    };
    if !thegn_core::ssh_creds::unix_socket_alive(path)
        || spec.mounts.iter().any(|mount| mount.dest == *path)
    {
        return;
    }
    spec.mounts.push(sandbox::Mount {
        host: path.clone(),
        dest: path.clone(),
        ro: true,
        cache: false,
    });
}

#[cfg(test)]
mod tests {
    use super::{apply, ssh_mount};
    use std::path::{Path, PathBuf};
    use thegn_core::config::FileAccess;
    use thegn_core::sandbox::{Backend, Mount, SandboxSpec, enter_argv};
    use thegn_core::testenv::EnvGuard;

    fn sandbox_spec(home: &Path, worktree: &Path, read_only_root: bool) -> SandboxSpec {
        let home = home.to_string_lossy().into_owned();
        SandboxSpec {
            backend: Backend::Bwrap,
            worktree: worktree.to_path_buf(),
            mounts: vec![Mount {
                host: home.clone(),
                dest: home,
                ro: true,
                cache: false,
            }],
            file_access: FileAccess::Worktree,
            read_only_root,
            name: "ssh-shim-fixture".into(),
            ..SandboxSpec::default()
        }
    }

    #[test]
    fn staged_ssh_files_are_mounted_read_only_at_the_default_ssh_path() {
        let mount = ssh_mount("/home/example", Path::new("/state/thegn/sandbox/ssh"));

        assert_eq!(mount.host, "/state/thegn/sandbox/ssh");
        assert_eq!(mount.dest, "/home/example/.ssh");
        assert!(mount.ro);
        assert!(!mount.cache);
    }

    #[cfg(unix)]
    #[test]
    fn standard_bwrap_launch_composes_ssh_snapshot_masks_and_agent_socket() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let home = root.join("home");
        let ssh = home.join(".ssh");
        let store = root.join("store");
        let worktree = root.join("worktree");
        let state = home.join(".local/state");
        let ssh_copy = root.join("ssh-copy");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(
            store.join("config"),
            "Host ws-mac-1\n  User build\n  IdentitiesOnly yes\n  IdentityFile ~/.ssh/build.pub\n  CertificateFile ~/.ssh/certs/build-cert\n",
        )
        .unwrap();
        symlink(store.join("config"), ssh.join("config")).unwrap();
        std::fs::write(ssh.join("known_hosts"), "ws-mac-1 ssh-ed25519 host-key\n").unwrap();
        std::fs::write(ssh.join("build.pub"), "ssh-ed25519 public-identity\n").unwrap();
        std::fs::create_dir_all(ssh.join("certs")).unwrap();
        std::fs::write(ssh.join("certs/build-cert"), "ssh-ed25519 certificate\n").unwrap();
        std::fs::write(ssh.join("id_ed25519"), "private-key-canary\n").unwrap();
        let socket = root.join("agent.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let home_s = home.to_string_lossy().into_owned();
        let ssh_s = ssh.to_string_lossy().into_owned();
        let private_key_s = ssh.join("id_ed25519").to_string_lossy().into_owned();
        let state_s = state.to_string_lossy().into_owned();
        let socket_s = socket.to_string_lossy().into_owned();
        let _env = EnvGuard::set(&[("HOME", &home_s), ("XDG_STATE_HOME", &state_s)]);

        let mut spec = sandbox_spec(&home, &worktree, true);
        spec.hidden_paths
            .push(ssh.join("id_ed25519").to_string_lossy().into_owned());
        spec.mounts.push(Mount {
            host: ssh.to_string_lossy().into_owned(),
            dest: ssh_copy.to_string_lossy().into_owned(),
            ro: true,
            cache: false,
        });
        spec.env.push(("SSH_AUTH_SOCK".into(), socket_s.clone()));
        apply(&mut spec);
        let argv = enter_argv(&spec, "ssh ws-mac-1 true").unwrap();
        let staged = spec
            .mounts
            .iter()
            .find(|mount| mount.dest == ssh_s)
            .expect("the snapshot bind overlays the real .ssh directory");
        let staged_dir = PathBuf::from(&staged.host);
        assert!(staged.ro);
        assert!(argv.windows(3).any(|window| {
            window[0] == "--ro-bind" && window[1] == staged.host && window[2] == staged.dest
        }));
        assert!(argv.windows(3).any(|window| {
            window[0] == "--ro-bind" && window[1] == socket_s && window[2] == socket_s
        }));
        assert!(!argv.iter().any(|arg| arg == &private_key_s));
        let hidden_copy_key = ssh_copy.join("id_ed25519").to_string_lossy().into_owned();
        assert!(argv.windows(3).any(|window| {
            window[0] == "--ro-bind" && window[1] == "/dev/null" && window[2] == hidden_copy_key
        }));
        assert_eq!(
            std::fs::read_to_string(staged_dir.join("build.pub")).unwrap(),
            "ssh-ed25519 public-identity\n"
        );
        assert_eq!(
            std::fs::read_to_string(staged_dir.join("known_hosts")).unwrap(),
            "ws-mac-1 ssh-ed25519 host-key\n"
        );
        assert_eq!(
            std::fs::read_to_string(staged_dir.join("certs/build-cert")).unwrap(),
            "ssh-ed25519 certificate\n"
        );
        assert!(!staged_dir.join("id_ed25519").exists());
        assert_eq!(
            std::fs::metadata(staged_dir.join("certs"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        for file in ["config", "known_hosts", "build.pub", "certs/build-cert"] {
            assert_eq!(
                std::fs::metadata(staged_dir.join(file))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn explicit_ssh_mount_wins_and_open_git_fallback_preserves_custom_command() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let home = root.join("home");
        let ssh = home.join(".ssh");
        let worktree = root.join("worktree");
        let state = home.join(".local/state");
        let ssh_s = ssh.to_string_lossy().into_owned();
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(ssh.join("config"), "Host *\n  User build\n").unwrap();
        std::fs::write(ssh.join("custom"), "explicit mount source\n").unwrap();
        let home_s = home.to_string_lossy().into_owned();
        let state_s = state.to_string_lossy().into_owned();
        let _env = EnvGuard::set(&[("HOME", &home_s), ("XDG_STATE_HOME", &state_s)]);

        let mut standard = sandbox_spec(&home, &worktree, true);
        let explicit = Mount {
            host: ssh.join("custom").to_string_lossy().into_owned(),
            dest: ssh.join("custom").to_string_lossy().into_owned(),
            ro: true,
            cache: false,
        };
        standard.mounts.push(explicit.clone());
        apply(&mut standard);
        assert!(standard.mounts.contains(&explicit));
        let staged_index = standard
            .mounts
            .iter()
            .position(|mount| mount.dest == ssh_s)
            .expect("the staged directory preserves unmounted SSH client files");
        let explicit_index = standard
            .mounts
            .iter()
            .position(|mount| mount == &explicit)
            .expect("the explicit mount remains in the launch plan");
        assert!(staged_index < explicit_index);
        let staged_dir = PathBuf::from(&standard.mounts[staged_index].host);
        assert!(staged_dir.join("custom").is_file());
        assert!(std::fs::read(staged_dir.join("custom")).unwrap().is_empty());
        let argv = enter_argv(&standard, "ssh ws-mac-1 true").unwrap();
        let staged_argv_index = argv
            .windows(3)
            .position(|window| window[0] == "--ro-bind" && window[2] == ssh_s)
            .expect("the staged bind reaches the default SSH directory");
        let explicit_argv_index = argv
            .windows(3)
            .position(|window| window[0] == "--ro-bind" && window[2] == explicit.dest)
            .expect("the explicit SSH child mount remains in bwrap argv");
        assert!(staged_argv_index < explicit_argv_index);

        let mut open_fallback = sandbox_spec(&home, &worktree, false);
        apply(&mut open_fallback);
        let fallback = open_fallback
            .env_overrides
            .get("GIT_SSH_COMMAND")
            .expect("open bwrap panes retain the flattened Git SSH config");
        assert!(fallback.starts_with("ssh -F "));
        let fallback_config = fallback.trim_start_matches("ssh -F ");
        assert_eq!(
            std::fs::read_to_string(fallback_config).unwrap(),
            "Host *\n  User build\n"
        );

        let mut open = sandbox_spec(&home, &worktree, false);
        open.env_overrides
            .insert("GIT_SSH_COMMAND".into(), "ssh -F /custom/config".into());
        apply(&mut open);
        assert_eq!(
            open.env_overrides
                .get("GIT_SSH_COMMAND")
                .map(String::as_str),
            Some("ssh -F /custom/config")
        );
        assert!(!open.mounts.iter().any(|mount| mount.dest == ssh_s));
    }
}
