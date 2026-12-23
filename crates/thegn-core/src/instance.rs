//! Pure environment contract for selecting one of the local thegn instances.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

const INSTALL_LAYOUT: &str = include_str!("../../../instance-layout.txt");

/// Relative installation path shared with the update and dev launch scripts.
pub fn layout_path(name: &str) -> Option<&'static Path> {
    INSTALL_LAYOUT.lines().find_map(|line| {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (key, value) = line.split_once('=')?;
        (key == name).then(|| Path::new(value))
    })
}

/// Environment names that route a process to one thegn installation.
pub const INSTANCE_VARS: &[&str] = &[
    "THEGN_CHANNEL",
    "THEGN_CONFIG_DIR",
    "THEGN_DIR",
    "THEGN_CONTROL_SOCKET",
    "THEGN_CONTROL_ADDR",
    "THEGN_CONTROL_TOKEN",
    "THEGN_WORKTREE",
    "THEGN_BRANCH",
    "THEGN_WORKSPACE",
    "THEGN_REPO_ROOT",
    "THEGN_SANDBOX",
    "THEGN_SANDBOX_NETWORK",
    "THEGN_SANDBOX_ENABLED",
    "THEGN_FORKED_FROM",
    "THEGN_FORK_SCROLLBACK",
    "THEGN_ROUTE_TOKEN",
    "THEGN_ROUTE_ORIGIN",
    "THEGN_PROMPT",
    "THEGN_EVENT",
    "THEGN_NO_MIGRATE",
    "THEGN_BIN",
    "THEGN_DEVEL_BIN",
    "THEGN_SESSION_ID",
    "THEGN_PROFILE",
    "THEGN_DEFAULT_STATE_HOME",
    "THEGN_INSTANCE_SELECTED",
    "XDG_STATE_HOME",
    "XDG_CONFIG_HOME",
];

/// Concrete installation paths discovered by the host.
#[derive(Debug, Clone)]
pub struct InstalledInstances {
    pub home: PathBuf,
    pub stable_binary: PathBuf,
    pub dev_binary: PathBuf,
    pub path: Option<OsString>,
}

/// Environment to apply when entering one installation.
#[derive(Debug, Clone)]
pub struct InstanceEnv {
    pub binary: PathBuf,
    pub set: Vec<(&'static str, OsString)>,
    pub unset: Vec<&'static str>,
}

/// Resolve exported paths without consulting process-global environment.
pub fn resolve_instance(name: &str, installed: &InstalledInstances) -> Result<InstanceEnv, String> {
    let binary = match name {
        "stable" => installed.stable_binary.clone(),
        "dev" => installed.dev_binary.clone(),
        _ => {
            return Err(format!(
                "unknown instance {name:?}; known instances: stable, dev"
            ));
        }
    };
    // A relative binary (found through a relative `PATH` entry such as `.` or
    // an empty one, or a drive-relative Windows path) would run whatever
    // `thegn` the current directory or drive holds, and its parent (`""` or
    // `.`) would be put first on the child's `PATH`.
    if !binary.is_absolute() {
        return Err(format!(
            "instance binary {} is not an absolute path",
            binary.display()
        ));
    }
    let bin_dir = binary.parent().unwrap_or(&binary).to_path_buf();
    let path = std::env::join_paths(
        std::iter::once(bin_dir.clone()).chain(
            installed
                .path
                .iter()
                .flat_map(|path| std::env::split_paths(path.as_os_str()))
                .filter(move |dir| dir != &bin_dir),
        ),
    )
    .map_err(|error| format!("cannot prepend instance binary directory to PATH: {error}"))?;
    let mut set = vec![
        ("HOME", installed.home.as_os_str().to_owned()),
        ("THEGN_BIN", binary.as_os_str().to_owned()),
        ("PATH", path),
    ];
    if name == "stable" {
        set.extend([
            (
                "THEGN_CONFIG_DIR",
                installed
                    .home
                    .join(
                        layout_path("stable_config").ok_or_else(|| {
                            "missing stable_config in instance-layout.txt".to_owned()
                        })?,
                    )
                    .into_os_string(),
            ),
            (
                "XDG_STATE_HOME",
                installed
                    .home
                    .join(
                        layout_path("stable_state").ok_or_else(|| {
                            "missing stable_state in instance-layout.txt".to_owned()
                        })?,
                    )
                    .into_os_string(),
            ),
        ]);
    } else {
        set.extend([
            (
                "XDG_STATE_HOME",
                installed
                    .home
                    .join(
                        layout_path("dev_state")
                            .ok_or_else(|| "missing dev_state in instance-layout.txt".to_owned())?,
                    )
                    .into_os_string(),
            ),
            (
                "THEGN_DIR",
                installed
                    .home
                    .join(
                        layout_path("dev_home")
                            .ok_or_else(|| "missing dev_home in instance-layout.txt".to_owned())?,
                    )
                    .into_os_string(),
            ),
            (
                "THEGN_CONFIG_DIR",
                installed
                    .home
                    .join(
                        layout_path("dev_config").ok_or_else(|| {
                            "missing dev_config in instance-layout.txt".to_owned()
                        })?,
                    )
                    .into_os_string(),
            ),
            ("THEGN_NO_MIGRATE", OsString::from("1")),
            ("THEGN_CHANNEL", OsString::from("dev")),
        ]);
    }
    Ok(InstanceEnv {
        binary,
        set,
        unset: INSTANCE_VARS.to_vec(),
    })
}

/// Default `branch_prefix` of the dev instance, so its branches never look like
/// stable's `tg/` ones.
pub const DEV_BRANCH_PREFIX: &str = "tgd/";

/// Whether `state_home` belongs to the installed dev instance (its own state
/// root, or a profile's below it).
pub fn is_dev_state(home: &Path, state_home: &Path) -> bool {
    layout_path("dev_root")
        .is_some_and(|root| resolve(state_home).starts_with(resolve(&home.join(root))))
}

/// Apply the defaults that differ in the dev instance. `channel` is its
/// `THEGN_CHANNEL`; call this on defaults, before any config layer.
pub fn apply_channel_defaults(cfg: &mut crate::config::Config, channel: Option<&str>) {
    if channel.and_then(crate::channel::Channel::parse) != Some(crate::channel::Channel::Dev) {
        return;
    }
    cfg.branch_prefix = DEV_BRANCH_PREFIX.into();
    cfg.sandbox
        .git
        .push_refs
        .push(format!("refs/heads/{DEV_BRANCH_PREFIX}*"));
}

/// Apply channel defaults using the resolved instance route when no explicit
/// channel override was captured.
pub fn apply_resolved_channel_defaults(
    cfg: &mut crate::config::Config,
    home: &Path,
    state_home: &Path,
    channel: Option<&str>,
) {
    if channel.and_then(crate::channel::Channel::parse).is_some() {
        apply_channel_defaults(cfg, channel);
    } else if is_dev_state(home, state_home) {
        apply_channel_defaults(cfg, Some("dev"));
    }
}

/// [`apply_channel_defaults`] for a loader that deserializes a file straight
/// into a config: only settings `body` leaves unset take the dev defaults.
pub(crate) fn apply_channel_defaults_to_unset(
    cfg: &mut crate::config::Config,
    channel: Option<&str>,
    body: &str,
) {
    if channel.and_then(crate::channel::Channel::parse) != Some(crate::channel::Channel::Dev) {
        return;
    }
    let mut defaults = crate::config::Config::default();
    apply_channel_defaults(&mut defaults, channel);
    let table = body.parse::<toml::Table>().unwrap_or_default();
    if !table.contains_key("branch_prefix") {
        cfg.branch_prefix = defaults.branch_prefix;
    }
    let push_refs = table
        .get("sandbox")
        .and_then(|sandbox| sandbox.get("git")?.get("push_refs"));
    if push_refs.is_none() {
        cfg.sandbox.git.push_refs = defaults.sandbox.git.push_refs;
    }
}

/// `apply_channel_defaults_to_unset` using the resolved installed-instance
/// route as the fallback when `THEGN_CHANNEL` is absent or invalid.
pub(crate) fn apply_resolved_channel_defaults_to_unset(
    cfg: &mut crate::config::Config,
    home: &Path,
    state_home: &Path,
    channel: Option<&str>,
    body: &str,
) {
    if channel.and_then(crate::channel::Channel::parse).is_some() {
        apply_channel_defaults_to_unset(cfg, channel, body);
    } else if is_dev_state(home, state_home) {
        apply_channel_defaults_to_unset(cfg, Some("dev"), body);
    }
}

/// Refuse a `worktrees_dir` that is the other installed instance's store.
///
/// The dev instance compares with the store named by `stable_config` (the text
/// of stable's `config.toml`, when it could be read), else stable's default.
/// Any other instance compares with dev's default store only: a dev config
/// that wrongly points at stable's store must stop dev, never stable.
pub fn refuse_shared_store(
    home: &Path,
    state_home: &Path,
    worktrees_dir: &str,
    stable_config: Option<&str>,
) -> Result<(), String> {
    let (own, other, other_store) = if is_dev_state(home, state_home) {
        let configured = stable_config
            .and_then(|body| body.parse::<toml::Table>().ok())
            .and_then(|table| table.get("worktrees_dir")?.as_str().map(str::to_owned))
            .map(|dir| crate::util::expand_tilde_path_in(&dir, home));
        let store = configured.unwrap_or_else(|| home.join(".thegn").join("worktrees"));
        ("dev", "stable", store)
    } else {
        let Some(dev_home) = layout_path("dev_home") else {
            return Ok(());
        };
        ("stable", "dev", home.join(dev_home).join("worktrees"))
    };
    if resolve(Path::new(worktrees_dir)) != resolve(&other_store) {
        return Ok(());
    }
    Err(format!(
        "worktrees_dir is the {other} instance's worktree store ({}); the {own} instance needs \
         its own: remove `worktrees_dir` from its config to use the default (THEGN_DIR/worktrees)",
        other_store.display()
    ))
}

fn resolve(path: &Path) -> PathBuf {
    crate::sandbox_runtime_escape::canonical_or_normalized(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_path(path: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!("C:{path}"))
        } else {
            PathBuf::from(path)
        }
    }

    fn installed() -> InstalledInstances {
        InstalledInstances {
            home: fixture_path("/home/example"),
            stable_binary: fixture_path("/nix/profile/bin/thegn"),
            dev_binary: fixture_path("/home/example").join(".thegn-devel/bin/thegn"),
            path: Some(
                std::env::join_paths([fixture_path("/usr/bin"), fixture_path("/bin")]).unwrap(),
            ),
        }
    }

    #[test]
    fn stable_resolution_binds_roots_and_uses_host_discovered_binary() {
        let resolved = resolve_instance("stable", &installed()).unwrap();
        let values: std::collections::BTreeMap<_, _> = resolved
            .set
            .iter()
            .map(|(key, value)| (*key, value.as_os_str()))
            .collect();
        assert_eq!(resolved.binary, fixture_path("/nix/profile/bin/thegn"));
        assert_eq!(
            PathBuf::from(values["THEGN_CONFIG_DIR"]),
            fixture_path("/home/example").join(".config/thegn")
        );
        assert_eq!(
            PathBuf::from(values["XDG_STATE_HOME"]),
            fixture_path("/home/example").join(".local/state")
        );
        assert!(!resolved.unset.contains(&"XDG_RUNTIME_DIR"));
    }

    #[test]
    fn dev_resolution_uses_isolated_roots_and_unknown_names_are_refused() {
        let resolved = resolve_instance("dev", &installed()).unwrap();
        assert_eq!(
            resolved.binary,
            fixture_path("/home/example").join(".thegn-devel/bin/thegn")
        );
        let dev = OsString::from("dev");
        assert!(
            resolved
                .set
                .iter()
                .any(|(key, value)| { *key == "THEGN_CHANNEL" && value == &dev })
        );
        assert!(resolve_instance("other", &installed()).is_err());
    }

    #[test]
    fn relative_binary_is_refused_so_the_current_directory_never_leads_path() {
        let mut installed = installed();
        installed.stable_binary = PathBuf::from("thegn");
        let error = resolve_instance("stable", &installed).unwrap_err();
        assert!(error.contains("not an absolute path"), "{error}");
        installed.dev_binary = PathBuf::from("bin").join("thegn");
        assert!(resolve_instance("dev", &installed).is_err());
    }

    #[test]
    fn windows_rooted_binary_without_a_drive_is_refused() {
        if !cfg!(windows) {
            return;
        }
        let mut installed = installed();
        installed.stable_binary = PathBuf::from("\\tools\\thegn.exe");
        let error = resolve_instance("stable", &installed).unwrap_err();
        assert!(error.contains("not an absolute path"), "{error}");
        installed.dev_binary = PathBuf::from("\\tools\\dev\\thegn.exe");
        assert!(resolve_instance("dev", &installed).is_err());
    }

    #[test]
    fn dev_refuses_stables_worktree_store_however_it_is_spelled() {
        let temp = crate::testenv::symlinked_tempdir();
        let home = temp.path();
        let dev = home.join(".thegn-devel/state");
        let check = |state: &Path, dir: &Path, stable: Option<&str>| {
            refuse_shared_store(home, state, &dir.to_string_lossy(), stable)
        };
        let own = home.join(".thegn-devel/home/worktrees");
        let stable_default = home.join(".thegn/worktrees");
        let custom = "worktrees_dir = \"~/shared/worktrees\"";

        assert_eq!(check(&dev, &own, Some(custom)), Ok(()));
        let error = check(&dev, &home.join("shared/worktrees"), Some(custom)).unwrap_err();
        assert!(
            error.contains("stable instance's worktree store"),
            "{error}"
        );
        // No stable config, or one that does not set or cannot parse the key.
        for stable in [None, Some("picker = \"auto\""), Some("= broken")] {
            assert!(check(&dev, &stable_default, stable).is_err());
        }
        assert_eq!(check(&dev, &stable_default, Some(custom)), Ok(()));
        std::fs::create_dir_all(home.join("shared")).unwrap();
        assert!(check(
            &dev,
            &temp.real_path().join("shared/worktrees"),
            Some(custom)
        )
        .is_err());

        // Stable is refused dev's store, but never because dev points at its.
        let stable = home.join(".local/state");
        assert!(check(&stable, &own, None).is_err());
        assert_eq!(check(&stable, &stable_default, None), Ok(()));
    }

    #[test]
    fn dev_defaults_use_their_own_branch_prefix() {
        let mut stable = crate::config::Config::default();
        apply_channel_defaults(&mut stable, Some("stable"));
        assert_eq!(stable.branch_prefix, "tg/");
        let mut dev = crate::config::Config::default();
        apply_channel_defaults(&mut dev, Some("dev"));
        assert_eq!(dev.branch_prefix, "tgd/");
        let pushable = &dev.sandbox.git.push_refs;
        assert!(pushable.contains(&"refs/heads/tgd/*".to_owned()));

        let mut configured: crate::config::Config =
            toml::from_str("branch_prefix = \"mine/\"").unwrap();
        apply_channel_defaults_to_unset(&mut configured, Some("dev"), "branch_prefix = \"mine/\"");
        assert_eq!(configured.branch_prefix, "mine/");
        assert_eq!(&configured.sandbox.git.push_refs, pushable);
    }

    #[test]
    fn resolved_dev_route_defaults_without_channel_but_explicit_channel_wins() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let state = home
            .join(layout_path("dev_root").unwrap())
            .join("state");
        let mut dev = crate::config::Config::default();
        apply_resolved_channel_defaults(&mut dev, home, &state, None);
        assert_eq!(dev.branch_prefix, DEV_BRANCH_PREFIX);
        let mut recovered = crate::config::Config::default();
        apply_resolved_channel_defaults_to_unset(&mut recovered, home, &state, None, "");
        assert_eq!(recovered.branch_prefix, DEV_BRANCH_PREFIX);

        let mut stable_override = crate::config::Config::default();
        apply_resolved_channel_defaults(&mut stable_override, home, &state, Some("stable"));
        assert_eq!(stable_override.branch_prefix, "tg/");
    }
}
