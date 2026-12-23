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

/// An installation this machine's layout file names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LocalInstance {
    Stable,
    Dev,
}

impl LocalInstance {
    /// The selector spelling (`thegn --instance <name>`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Dev => "dev",
        }
    }

    /// The release channel this instance runs in unless its config says
    /// otherwise.
    pub const fn default_channel(self) -> crate::channel::Channel {
        match self {
            Self::Stable => crate::channel::Channel::Stable,
            Self::Dev => crate::channel::Channel::Dev,
        }
    }

    /// This instance's own config directory under the account `home`.
    pub fn config_dir(self, home: &Path) -> Option<PathBuf> {
        let key = match self {
            Self::Stable => "stable_config",
            Self::Dev => "dev_config",
        };
        layout_path(key).map(|path| home.join(path))
    }

    /// The instance that owns `state_home` under the account `home`. The state
    /// root decides because it holds the database and the daemon; `None` for
    /// any other root (tests, throwaway instances).
    pub fn owning_state_home(state_home: &Path, home: &Path) -> Option<Self> {
        Self::owning_state_home_by(state_home, home, |path| path.to_path_buf())
    }

    /// [`Self::owning_state_home`] comparing `normalize(state_home)` with
    /// `normalize(<home>/<instance state>)`, so both sides can be resolved the
    /// same way (for example through symlinks).
    pub fn owning_state_home_by(
        state_home: &Path,
        home: &Path,
        normalize: impl Fn(&Path) -> PathBuf,
    ) -> Option<Self> {
        let wanted = normalize(state_home);
        [(Self::Stable, "stable_state"), (Self::Dev, "dev_state")]
            .into_iter()
            .find(|(_, key)| {
                layout_path(key).is_some_and(|path| normalize(&home.join(path)) == wanted)
            })
            .map(|(instance, _)| instance)
    }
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
    fn state_home_names_the_owning_instance() {
        let home = fixture_path("/home/example");
        for (instance, name) in [
            (LocalInstance::Stable, "stable"),
            (LocalInstance::Dev, "dev"),
        ] {
            assert_eq!(instance.as_str(), name);
            // The state root the selector exports is recognised as its own.
            let resolved = resolve_instance(name, &installed()).unwrap();
            let (_, state) = resolved
                .set
                .iter()
                .find(|(key, _)| *key == "XDG_STATE_HOME")
                .unwrap();
            assert_eq!(
                LocalInstance::owning_state_home(Path::new(state), &home),
                Some(instance)
            );
        }
        for other in ["/tmp/state", "/home/other/.local/state", "/home/example"] {
            assert_eq!(
                LocalInstance::owning_state_home(&fixture_path(other), &home),
                None,
                "{other}"
            );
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
}
