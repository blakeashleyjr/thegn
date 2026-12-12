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
    if spec.backend != sandbox::Backend::Bwrap
        || !spec.read_only_root
        || spec.seal_home.is_some()
    {
        return;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let home_mounted =
        !home.is_empty() && spec.mounts.iter().any(|m| m.dest == home || m.dest == "/");
    if home_mounted && let Some(staged_dir) = sandbox::prepare_ssh_dir() {
        spec.mounts.push(ssh_mount(&home, &staged_dir));
        if !spec.env_overrides.contains_key("GIT_SSH_COMMAND") {
            let path = format!("{home}/.ssh/config");
            spec.env_overrides
                .insert("GIT_SSH_COMMAND".to_string(), format!("ssh -F {path}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ssh_mount;
    use std::path::Path;

    #[test]
    fn staged_ssh_files_are_mounted_read_only_at_the_default_ssh_path() {
        let mount = ssh_mount("/home/example", Path::new("/state/thegn/sandbox/ssh"));

        assert_eq!(mount.host, "/state/thegn/sandbox/ssh");
        assert_eq!(mount.dest, "/home/example/.ssh");
        assert!(mount.ro);
        assert!(!mount.cache);
    }
}
