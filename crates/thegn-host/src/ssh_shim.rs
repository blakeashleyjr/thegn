//! ssh-config ownership shim for bwrap sandboxes.

use thegn_core::sandbox;

/// Unprivileged bwrap maps the nix store to `nobody` (the userns overflow
/// uid), so ssh rejects the store-resident `~/.ssh/config` ("Bad owner or
/// permissions") and ssh-based git fails in the sandbox. Point sandboxed git
/// at a user-owned, include-flattened copy materialized on the host (visible
/// via the rw `$HOME` bind). Bwrap only, and only when `$HOME` or an ancestor is
/// mounted so the copy is reachable. Shared by the pane launch path and the
/// embedded `agent` tab's tool sandbox. See [`sandbox::prepare_ssh_config`].
pub(crate) fn apply(spec: &mut sandbox::SandboxSpec) {
    if spec.backend != sandbox::Backend::Bwrap || spec.env_overrides.contains_key("GIT_SSH_COMMAND")
    {
        return;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    if home_mounted(&home, &spec.mounts)
        && let Some(path) = sandbox::prepare_ssh_config()
    {
        spec.env_overrides
            .insert("GIT_SSH_COMMAND".to_string(), format!("ssh -F {path}"));
    }
}

/// Whether some mount makes `home` visible in the sandbox: its `dest` is
/// `home` itself or an ancestor of it (`/` included), compared component by
/// component so trailing or doubled slashes do not matter and `/home/u` does
/// not cover `/home/user`. A relative or empty `home` is never covered.
fn home_mounted(home: &str, mounts: &[sandbox::Mount]) -> bool {
    let home = std::path::Path::new(home);
    home.is_absolute()
        && mounts.iter().any(|m| {
            let dest = std::path::Path::new(&m.dest);
            dest.is_absolute() && home.starts_with(dest)
        })
}

#[cfg(test)]
mod tests {
    use super::home_mounted;
    use thegn_core::sandbox::Mount;

    fn mount(dest: &str) -> Mount {
        Mount {
            host: dest.to_string(),
            dest: dest.to_string(),
            ro: false,
            cache: false,
        }
    }

    #[test]
    fn exact_and_root_mounts_cover_home() {
        assert!(home_mounted("/home/u", &[mount("/home/u")]));
        assert!(home_mounted("/home/u", &[mount("/")]));
        assert!(!home_mounted("/home/u", &[mount("/nix/store")]));
        assert!(!home_mounted("", &[mount("/")]));
        assert!(!home_mounted("home/u", &[mount("/")]));
    }

    /// THE-3477: only an exact `dest == $HOME` (or `/`) counted, so a
    /// trailing-slash `$HOME` or a bind of a parent directory left
    /// `GIT_SSH_COMMAND` unset and sandboxed ssh git failed with "Bad owner
    /// or permissions".
    #[test]
    fn trailing_slashes_and_ancestor_mounts_cover_home() {
        assert!(home_mounted("/home/u/", &[mount("/home/u")]));
        assert!(home_mounted("/home/u", &[mount("/home/u/")]));
        assert!(home_mounted("/home/u", &[mount("/home")]));
        assert!(home_mounted("/home/u/", &[mount("/home/")]));
        // Component-wise, not a string prefix.
        assert!(!home_mounted("/home/user", &[mount("/home/u")]));
        // A mount below `$HOME` does not make the copy reachable.
        assert!(!home_mounted("/home/u", &[mount("/home/u/src")]));
    }
}
