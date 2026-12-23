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

/// Evaluate the build identity, including the test-utils veto.
pub const fn release_stamped(build_stamp: bool, test_utils: bool) -> bool {
    build_stamp && !test_utils
}

/// Whether this binary may open an installed instance's state. Only approved
/// build paths supply the release stamp; test builds always veto it.
pub const RELEASE_STAMPED: bool = release_stamped(
    env!("THEGN_RELEASE_STAMPED") == "1",
    cfg!(any(test, feature = "test-utils")),
);

/// The marker file inside `state_home`, when the installers (`just live`,
/// `just update`, the Home Manager module) marked that root as an instance's.
/// Presence is what counts; a dangling link still marks the root.
pub fn root_marker(state_home: &Path) -> Option<PathBuf> {
    let marker = state_home.join(layout_path("root_marker")?);
    marker.symlink_metadata().is_ok().then_some(marker)
}

/// Refuse a marked state root to a build that is not `release_stamped`
/// (callers pass [`RELEASE_STAMPED`]). Reads only; creates nothing.
pub fn check_state_root(state_home: &Path, release_stamped: bool) -> Result<(), String> {
    if release_stamped {
        return Ok(());
    }
    match root_marker(state_home) {
        None => Ok(()),
        Some(marker) => Err(format!(
            "this build of thegn is not authorized to open installed instance state, and {} belongs to an installed instance (marked by {}); nothing was opened or written. Run `thegn` (stable) or `thegn-dev` (dev), or use `thegn-debug` for this build with throwaway state",
            state_home.display(),
            marker.display()
        )),
    }
}

/// Refuse when any supplied state root belongs to an installed instance.
pub fn check_state_roots<'a>(
    roots: impl IntoIterator<Item = &'a Path>,
    release_stamped: bool,
) -> Result<(), String> {
    for root in roots {
        check_state_root(root, release_stamped)?;
    }
    Ok(())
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
    // `thegn` on PATH always means stable, so only stable's directory leads.
    // The dev binary shares that file name: its directory is dropped instead,
    // and `thegn-dev` or `$THEGN_BIN` reach it.
    let lead = (name == "stable").then(|| bin_dir.clone());
    let path = std::env::join_paths(
        lead.into_iter().chain(
            installed
                .path
                .iter()
                .flat_map(|path| std::env::split_paths(path.as_os_str()))
                .filter(move |dir| dir != &bin_dir),
        ),
    )
    .map_err(|error| format!("cannot build PATH for the instance: {error}"))?;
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
    fn release_identity_requires_approved_stamp_and_no_test_helpers() {
        assert!(!release_stamped(false, false), "unstamped optimized build");
        assert!(release_stamped(true, false), "authorized release build");
        assert!(!release_stamped(true, true), "test-utils veto");
        assert!(!RELEASE_STAMPED, "unit-test build must remain untrusted");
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
    fn thegn_on_path_is_never_the_dev_binary() {
        let mut installed = installed();
        let dev_bin = installed.dev_binary.parent().unwrap().to_path_buf();
        let inherited = [dev_bin.clone(), fixture_path("/usr/bin")];
        installed.path = Some(std::env::join_paths(&inherited).unwrap());
        let path_dirs = |name: &str| -> Vec<PathBuf> {
            let resolved = resolve_instance(name, &installed).unwrap();
            let (_, path) = resolved.set.iter().find(|(key, _)| *key == "PATH").unwrap();
            std::env::split_paths(path).collect()
        };
        assert_eq!(path_dirs("dev"), [fixture_path("/usr/bin")]);
        assert_eq!(path_dirs("stable")[0], fixture_path("/nix/profile/bin"));
    }

    #[test]
    fn only_a_stamped_build_may_open_a_marked_root() {
        let root = tempfile::tempdir().unwrap();
        assert!(check_state_root(root.path(), false).is_ok());
        let marker = root.path().join(layout_path("root_marker").unwrap());
        std::fs::write(&marker, "stable\n").unwrap();
        let error = check_state_root(root.path(), false).unwrap_err();
        assert!(error.contains(&marker.display().to_string()), "{error}");
        assert!(error.contains("thegn-dev"), "{error}");
        assert!(check_state_root(root.path(), true).is_ok());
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
