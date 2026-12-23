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

/// Variable naming the instance a pane, agent or hook belongs to.
pub const INSTANCE_NAME_VAR: &str = "THEGN_INSTANCE";

/// Variable that carries [`reassert_snippet`] into an interactive shell.
pub const REASSERT_VAR: &str = "THEGN_ENV_REASSERT";

/// The exact instance environment a pane, agent or hook should see, derived
/// from the running daemon's own environment through `get`.
///
/// The daemon already runs inside its instance, so its own values are the
/// instance's values. Only keys the instance sets are returned (plus
/// `THEGN_INSTANCE`); other `INSTANCE_VARS` are never carried, and `PATH`
/// leads with the directory of `THEGN_BIN`.
pub fn pane_instance_exports(get: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let dev = get("THEGN_CHANNEL").as_deref() == Some("dev");
    let keys: &[&str] = if dev {
        &[
            "XDG_STATE_HOME",
            "THEGN_DIR",
            "THEGN_CONFIG_DIR",
            "THEGN_NO_MIGRATE",
            "THEGN_CHANNEL",
            "THEGN_BIN",
        ]
    } else {
        &["XDG_STATE_HOME", "THEGN_CONFIG_DIR", "THEGN_BIN"]
    };
    let mut out: Vec<(String, String)> = keys
        .iter()
        .filter_map(|key| {
            get(key)
                .filter(|v| !v.is_empty())
                .map(|v| ((*key).to_owned(), v))
        })
        .collect();
    if let (Some(bin), Some(path)) = (get("THEGN_BIN"), get("PATH"))
        && let Some(dir) = Path::new(&bin).parent().and_then(Path::to_str)
    {
        let rest = std::env::split_paths(&path)
            .filter(|entry| entry.as_os_str() != dir)
            .map(|entry| entry.to_string_lossy().into_owned());
        let joined: Vec<String> = std::iter::once(dir.to_owned()).chain(rest).collect();
        if let Ok(joined) = std::env::join_paths(&joined) {
            out.push(("PATH".to_owned(), joined.to_string_lossy().into_owned()));
        }
    }
    out.push((
        INSTANCE_NAME_VAR.to_owned(),
        if dev { "dev" } else { "stable" }.to_owned(),
    ));
    out
}

/// POSIX `sh` text that re-exports `exports` once per shell, after rc files
/// (for example home-manager session vars) have reset them.
pub fn reassert_snippet(exports: &[(String, String)]) -> String {
    let mut body = String::new();
    for (key, value) in exports {
        if !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            continue;
        }
        let quoted = value.replace('\'', "'\\''");
        body.push_str(&format!("export {key}='{quoted}'; "));
    }
    format!(
        "if [ -z \"$THEGN_ENV_REASSERTED\" ]; then {body}THEGN_ENV_REASSERTED=1; \
         export THEGN_ENV_REASSERTED; fi"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_exports_are_instance_only_with_binary_dir_first() {
        let env: std::collections::BTreeMap<&str, &str> = [
            ("THEGN_CHANNEL", "dev"),
            ("XDG_STATE_HOME", "/h/.thegn-devel/state"),
            ("THEGN_BIN", "/h/.thegn-devel/bin/thegn"),
            ("PATH", "/h/.local/bin:/usr/bin"),
            ("THEGN_SESSION_ID", "leak"),
        ]
        .into_iter()
        .collect();
        let out = pane_instance_exports(|k| env.get(k).map(|v| (*v).to_owned()));
        let get = |k: &str| {
            out.iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("THEGN_INSTANCE"), Some("dev"));
        assert_eq!(get("THEGN_SESSION_ID"), None);
        assert!(get("PATH").is_some_and(|p| p.starts_with("/h/.thegn-devel/bin:")));
    }

    #[test]
    fn reassert_snippet_quotes_values_and_runs_once() {
        let s = reassert_snippet(&[("A".into(), "it's".into()), ("bad key".into(), "x".into())]);
        assert!(s.contains(r"export A='it'\''s';"), "{s}");
        assert!(!s.contains("bad key"));
        assert!(s.contains("THEGN_ENV_REASSERTED"));
    }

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
}
