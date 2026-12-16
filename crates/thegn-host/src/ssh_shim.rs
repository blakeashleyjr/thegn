//! ssh-config ownership shim for bwrap sandboxes.

use thegn_core::sandbox;

/// Unprivileged bwrap maps the nix store to `nobody` (the userns overflow
/// uid), so ssh rejects the store-resident `~/.ssh/config` ("Bad owner or
/// permissions") and ssh-based git fails in the sandbox. Point sandboxed git
/// at a user-owned, include-flattened copy materialized on the host. Enable
/// the override only when a mount exposes that file at the exact path passed
/// to `ssh -F`. Bwrap only, shared by pane launch and the embedded `agent`
/// tab's tool sandbox. See [`sandbox::prepare_ssh_config`].
pub(crate) fn apply(spec: &mut sandbox::SandboxSpec) {
    if spec.backend != sandbox::Backend::Bwrap || spec.env_overrides.contains_key("GIT_SSH_COMMAND")
    {
        return;
    }
    if let Some(path) = sandbox::prepare_ssh_config()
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
mod tests {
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
