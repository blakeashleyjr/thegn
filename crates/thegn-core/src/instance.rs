//! Pure environment contract for selecting one of the local thegn instances.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The two installed thegn instances.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceKind {
    Stable,
    Dev,
}

impl InstanceKind {
    /// Parse an instance name used by the CLI and marker files.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "stable" => Ok(Self::Stable),
            "dev" => Ok(Self::Dev),
            _ => Err(format!("unknown instance {value:?}; known instances: stable, dev")),
        }
    }

    /// The canonical marker and environment value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Dev => "dev",
        }
    }
}

/// Resolve explicit instance selection before environment and binary location.
pub fn selected_instance(
    cli: Option<&str>,
    env: Option<&str>,
    binary: &Path,
    home: &Path,
) -> Result<InstanceKind, String> {
    if let Some(value) = cli {
        return InstanceKind::parse(value);
    }
    if let Some(value) = env {
        return InstanceKind::parse(value);
    }
    let binary = std::fs::canonicalize(binary).unwrap_or_else(|_| binary.to_path_buf());
    if binary.starts_with("/nix/store")
        && binary.file_name().is_some_and(|name| name == "thegn")
    {
        return Ok(InstanceKind::Stable);
    }
    let file_name = binary
        .file_name()
        .ok_or_else(|| format!("cannot determine thegn instance for {}", binary.display()))?;
    let mut stable_candidates = vec![
        home.join(".nix-profile/bin").join(file_name),
        PathBuf::from("/nix/var/nix/profiles/default/bin").join(file_name),
    ];
    for (kind, layout_key) in [
        (InstanceKind::Dev, "dev_binary"),
        (InstanceKind::Stable, "stable_binary"),
    ] {
        let Some(relative) = layout_path(layout_key) else {
            continue;
        };
        let mut candidates = vec![home.join(relative).with_file_name(file_name)];
        if kind == InstanceKind::Stable {
            candidates.append(&mut stable_candidates);
        }
        if candidates.into_iter().any(|candidate| {
            let expected = std::fs::canonicalize(&candidate).unwrap_or(candidate);
            binary == expected
        }) {
            return Ok(kind);
        }
    }
    Err(format!(
        "cannot determine the thegn instance for {}; set THEGN_INSTANCE=stable or dev",
        binary.display()
    ))
}

/// Marker value shared by one instance's state, config, and app-home roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceMarker {
    pub kind: InstanceKind,
    pub root_id: String,
}

impl InstanceMarker {
    /// Parse the on-disk `instance` marker (`stable <root-id>` or `dev <root-id>`).
    pub fn parse(value: &str) -> Result<Self, String> {
        let mut fields = value.split_whitespace();
        let kind = fields.next().ok_or_else(|| "empty instance marker".to_owned())?;
        let root_id = fields.next().ok_or_else(|| "instance marker has no root id".to_owned())?;
        if fields.next().is_some() || root_id.is_empty() {
            return Err("malformed instance marker".to_owned());
        }
        let bytes = root_id.as_bytes();
        if bytes.len() != 36
            || ![8, 13, 18, 23].into_iter().all(|index| bytes[index] == b'-')
            || bytes
                .iter()
                .enumerate()
                .any(|(index, byte)| ![8, 13, 18, 23].contains(&index) && !byte.is_ascii_hexdigit())
        {
            return Err("malformed instance marker root id".to_owned());
        }
        Ok(Self {
            kind: InstanceKind::parse(kind)?,
            root_id: root_id.to_owned(),
        })
    }

    /// Render a marker suitable for an `instance` file.
    pub fn render(&self) -> String {
        format!("{} {}\n", self.kind.as_str(), self.root_id)
    }
}

/// Derive a stable UUID-shaped identity for a set of roots.
pub fn root_id(kind: InstanceKind, roots: [&Path; 3]) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    digest.update(kind.as_str().as_bytes());
    for root in roots {
        digest.update([0]);
        digest.update(root.as_os_str().as_encoded_bytes());
    }
    let bytes = digest.finalize();
    let hex = bytes
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join("");
    let mut hex = hex;
    hex.replace_range(12..13, "5");
    let variant = match hex.as_bytes()[16] {
        b'0'..=b'7' => '8',
        b'8'..=b'b' => '9',
        b'c'..=b'd' => 'a',
        _ => 'b',
    };
    hex.replace_range(16..17, &variant.to_string());
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Check that all present markers and a control socket agree with the selection.
/// Missing markers are accepted only for roots equal to the selected defaults.
pub fn check_root_markers(
    selected: InstanceKind,
    roots: [&Path; 3],
    defaults: [&Path; 3],
    markers: [Option<&str>; 3],
    socket_instance: Option<&str>,
) -> Result<InstanceMarker, String> {
    let labels = ["state", "config", "THEGN_DIR"];
    let mut parsed: [Option<InstanceMarker>; 3] = [None, None, None];
    let mut invalid = [false; 3];
    for (index, value) in markers.into_iter().enumerate() {
        if let Some(value) = value {
            match InstanceMarker::parse(value) {
                Ok(marker) => parsed[index] = Some(marker),
                Err(_) => invalid[index] = true,
            }
        }
    }
    if invalid.iter().any(|is_invalid| *is_invalid) {
        let summary = labels
            .iter()
            .enumerate()
            .map(|(index, label)| {
                let value = if invalid[index] {
                    "invalid"
                } else if let Some(marker) = parsed[index].as_ref() {
                    return format!(
                        "{label} root {} marker {}",
                        roots[index].display(),
                        marker.render().trim()
                    );
                } else {
                    "missing"
                };
                format!("{label} root {} marker {value}", roots[index].display())
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(format!(
            "instance roots disagree for selected {}: {summary}; repair malformed markers without copying unvalidated marker contents, then select the owning instance with --instance or THEGN_INSTANCE",
            selected.as_str()
        ));
    }
    let marker = parsed
        .iter()
        .flatten()
        .next()
        .cloned()
        .unwrap_or_else(|| InstanceMarker {
            kind: selected,
            root_id: format!("legacy-{}", selected.as_str()),
        });
    if parsed.iter().any(Option::is_none)
        && roots.iter().zip(defaults).any(|(root, default)| root != default)
    {
        let summary = labels
            .iter()
            .enumerate()
            .map(|(index, label)| {
                let value = parsed[index]
                    .as_ref()
                    .map(|marker| marker.render().trim().to_owned())
                    .unwrap_or_else(|| "missing".to_owned());
                format!("{label} root {} marker {value}", roots[index].display())
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(format!(
            "instance roots disagree: {summary}; legacy adoption requires all roots to match the selected {} layout; restore the matching roots or set THEGN_INSTANCE and use that instance's roots",
            selected.as_str()
        ));
    }
    for current in &parsed {
        if let Some(current) = current
            && current != &marker
        {
            let summary = labels
                .iter()
                .enumerate()
                .map(|(index, label)| {
                    let value = parsed[index]
                        .as_ref()
                        .map(|marker| marker.render().trim().to_owned())
                        .unwrap_or_else(|| "missing".to_owned());
                    format!("{label} root {} marker {value}", roots[index].display())
                })
                .collect::<Vec<_>>()
                .join("; ");
            return Err(format!(
                "instance roots disagree: {summary}; fix --instance/THEGN_INSTANCE and restore matching roots"
            ));
        }
    }
    if marker.kind != selected {
        let summary = labels
            .iter()
            .enumerate()
            .map(|(index, label)| {
                let value = parsed[index]
                    .as_ref()
                    .map(|marker| marker.render().trim().to_owned())
                    .unwrap_or_else(|| "missing".to_owned());
                format!("{label} root {} marker {value}", roots[index].display())
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(format!(
            "instance roots disagree: selected {}; {summary}; fix --instance/THEGN_INSTANCE or restore matching roots",
            selected.as_str()
        ));
    }
    if let Some(socket) = socket_instance
        && socket != selected.as_str()
    {
        return Err(format!(
            "THEGN_CONTROL_SOCKET belongs to the {socket} instance while selected instance is {}; clear or replace THEGN_CONTROL_SOCKET",
            selected.as_str()
        ));
    }
    Ok(marker)
}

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
    "THEGN_INSTANCE",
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
        ("THEGN_INSTANCE", OsString::from(name)),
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
    fn selection_prefers_cli_then_environment_then_managed_binary() {
        let home = fixture_path("/home/example");
        let dev_binary = home.join(".thegn-devel/bin/thegn");
        assert_eq!(
            selected_instance(Some("stable"), Some("dev"), &dev_binary, &home).unwrap(),
            InstanceKind::Stable
        );
        assert_eq!(
            selected_instance(None, Some("stable"), &dev_binary, &home).unwrap(),
            InstanceKind::Stable
        );
        assert_eq!(
            selected_instance(None, None, &dev_binary, &home).unwrap(),
            InstanceKind::Dev
        );
        let stable_binary = home.join(".local/lib/thegn/thegn");
        assert_eq!(
            selected_instance(None, None, &stable_binary, &home).unwrap(),
            InstanceKind::Stable
        );
        let home_manager_binary = home.join(".nix-profile/bin/thegn");
        assert_eq!(
            selected_instance(None, None, &home_manager_binary, &home).unwrap(),
            InstanceKind::Stable
        );
        if !cfg!(windows) {
            let nix_run_binary = fixture_path("/nix/store/example-thegn/bin/thegn");
            assert_eq!(
                selected_instance(None, None, &nix_run_binary, &home).unwrap(),
                InstanceKind::Stable
            );
        }
    }

    #[test]
    fn root_markers_accept_matching_roots_and_reject_each_mismatch_pair() {
        let roots = [
            fixture_path("/roots/state"),
            fixture_path("/roots/config"),
            fixture_path("/roots/home"),
        ];
        let defaults = roots.clone();
        let stable = "stable 00000000-0000-5000-8000-000000000001";
        let dev = "dev 00000000-0000-5000-8000-000000000002";
        assert!(check_root_markers(
            InstanceKind::Stable,
            [&roots[0], &roots[1], &roots[2]],
            [&defaults[0], &defaults[1], &defaults[2]],
            [Some(stable), Some(stable), Some(stable)],
            None,
        )
        .is_ok());
        for pair in [[0, 1], [0, 2], [1, 2]] {
            let mut markers = [Some(stable), Some(stable), Some(stable)];
            markers[pair[0]] = Some(dev);
            let error = check_root_markers(
                InstanceKind::Stable,
                [&roots[0], &roots[1], &roots[2]],
                [&defaults[0], &defaults[1], &defaults[2]],
                markers,
                None,
            )
            .unwrap_err();
            assert!(error.contains("roots disagree"), "{error}");
        }
    }

    #[test]
    fn marker_parser_requires_a_uuid_and_legacy_adoption_requires_all_defaults() {
        assert!(InstanceMarker::parse("stable -").is_err());
        assert!(InstanceMarker::parse("stable 00000000000050008000000000000001").is_err());
        let roots = [
            fixture_path("/defaults/state"),
            fixture_path("/defaults/config"),
            fixture_path("/defaults/home"),
        ];
        let stable = "stable 00000000-0000-5000-8000-000000000001";
        let marker = check_root_markers(
            InstanceKind::Stable,
            [&roots[0], &roots[1], &roots[2]],
            [&roots[0], &roots[1], &roots[2]],
            [None, None, None],
            None,
        )
        .unwrap();
        assert_eq!(marker.kind, InstanceKind::Stable);
        assert_eq!(marker.root_id, "legacy-stable");
        let wrong_kind = check_root_markers(
            InstanceKind::Dev,
            [&roots[0], &roots[1], &roots[2]],
            [&roots[0], &roots[1], &roots[2]],
            [Some(stable), Some(stable), Some(stable)],
            None,
        )
        .unwrap_err();
        assert!(wrong_kind.contains("selected dev"), "{wrong_kind}");
        assert!(check_root_markers(
            InstanceKind::Stable,
            [&roots[0], &roots[1], &roots[2]],
            [&roots[0], &roots[1], &roots[2]],
            [Some(stable), None, Some(stable)],
            None,
        )
        .is_ok());
        let custom = fixture_path("/custom/config");
        let error = check_root_markers(
            InstanceKind::Stable,
            [&roots[0], &custom, &roots[2]],
            [&roots[0], &roots[1], &roots[2]],
            [Some(stable), None, Some(stable)],
            None,
        )
        .unwrap_err();
        assert!(error.contains("legacy adoption requires all roots"), "{error}");
    }

    #[test]
    fn unmarked_custom_root_is_refused_and_control_instance_must_match() {
        let roots = [
            fixture_path("/roots/state"),
            fixture_path("/roots/config"),
            fixture_path("/roots/home"),
        ];
        let different_defaults = [
            fixture_path("/defaults/state"),
            fixture_path("/defaults/config"),
            fixture_path("/defaults/home"),
        ];
        let error = check_root_markers(
            InstanceKind::Stable,
            [&roots[0], &roots[1], &roots[2]],
            [
                &different_defaults[0],
                &different_defaults[1],
                &different_defaults[2],
            ],
            [None, None, None],
            None,
        )
        .unwrap_err();
        assert!(error.contains("no instance marker"), "{error}");
        let error = check_root_markers(
            InstanceKind::Stable,
            [&roots[0], &roots[1], &roots[2]],
            [&roots[0], &roots[1], &roots[2]],
            [None, None, None],
            Some("dev"),
        )
        .unwrap_err();
        assert!(error.contains("THEGN_CONTROL_SOCKET"), "{error}");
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
