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
            _ => Err(format!(
                "unknown instance {value:?}; known instances: stable, dev"
            )),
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
    if binary.starts_with("/nix/store") && binary.file_name().is_some_and(|name| name == "thegn") {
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
        let kind = fields
            .next()
            .ok_or_else(|| "empty instance marker".to_owned())?;
        let root_id = fields
            .next()
            .ok_or_else(|| "instance marker has no root id".to_owned())?;
        if fields.next().is_some() || root_id.is_empty() {
            return Err("malformed instance marker".to_owned());
        }
        let bytes = root_id.as_bytes();
        if bytes.len() != 36
            || ![8, 13, 18, 23]
                .into_iter()
                .all(|index| bytes[index] == b'-')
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
    if parsed.iter().any(Option::is_none) && roots != defaults {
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
            "instance roots disagree: one or more roots have no instance marker; {summary}; legacy adoption requires all roots to match the selected {} layout; restore the matching roots or set THEGN_INSTANCE and use that instance's roots",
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

/// Whether a process touches no installed instance, so there is no identity to
/// check or stamp: no root carries a marker, and either nothing selects an
/// instance (a cargo build, a package outside the managed install paths) or no
/// root is any instance's default. One default among custom roots is a mix,
/// which [`check_root_markers`] refuses.
pub fn roots_are_unmanaged(
    selected: Option<InstanceKind>,
    roots: [&Path; 3],
    layouts: [[&Path; 3]; 2],
    markers: [Option<&str>; 3],
) -> bool {
    markers.iter().all(Option::is_none)
        && (selected.is_none()
            || layouts.iter().all(|layout| {
                layout
                    .iter()
                    .zip(roots)
                    .all(|(default, root)| *default != root)
            }))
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

/// Evaluate the build identity, including the test-utils veto.
pub const fn release_stamped(build_stamp: bool, test_utils: bool) -> bool {
    build_stamp && !test_utils
}

/// Whether this binary may open an installed instance's state. Only approved
/// build paths supply the release stamp; test builds always veto it.
pub const RELEASE_STAMPED: bool = release_stamped(
    matches!(env!("THEGN_RELEASE_STAMPED").as_bytes(), b"1"),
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
    "THEGN_INSTANCE",
    "THEGN_DEVEL_BIN",
    "THEGN_SESSION_ID",
    "THEGN_PROFILE",
    "THEGN_DEFAULT_STATE_HOME",
    "THEGN_INSTANCE_SELECTED",
    "THEGN_STATE_DIR",
    "THEGN_CACHE_DIR",
    "THEGN_DATA_DIR",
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
        // Dev keys cache and data beneath its own root too, never the shell's
        // XDG_CACHE_HOME / XDG_DATA_HOME (THE-4034). Stable keeps the platform
        // defaults, so it sets neither.
        let dev_root = installed.home.join(
            layout_path("dev_root")
                .ok_or_else(|| "missing dev_root in instance-layout.txt".to_owned())?,
        );
        set.extend([
            ("THEGN_CACHE_DIR", dev_root.join("cache").into_os_string()),
            ("THEGN_DATA_DIR", dev_root.join("data").into_os_string()),
        ]);
    }
    // The instance-owned state root: outranks the shell-owned `XDG_STATE_HOME`
    // for the DB, crash dir, logs and socket key (THE-4034).
    // A selected stable install on Windows keeps its existing LOCALAPPDATA state
    // location, so it gets no override (the variable is cleared via `unset`).
    if name != "stable" || !cfg!(windows) {
        let state_root = set
            .iter()
            .find_map(|(key, value)| (*key == "XDG_STATE_HOME").then(|| value.clone()))
            .ok_or_else(|| "instance resolution produced no state root".to_owned())?;
        set.push(("THEGN_STATE_DIR", state_root));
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

/// Variable naming the instance a pane, agent or hook belongs to.
pub const INSTANCE_NAME_VAR: &str = "THEGN_INSTANCE";

/// Variable that carries [`reassert_snippet`] into a shell. Reserved: never
/// inherited from a parent launch, always installed fresh.
pub const REASSERT_VAR: &str = "THEGN_ENV_REASSERT";

/// Variable that carries the user's own `ZDOTDIR` past the zsh integration
/// directory. Reserved like [`REASSERT_VAR`].
pub const ZDOTDIR_USER_VAR: &str = "THEGN_ZDOTDIR_USER";

/// The members of [`INSTANCE_VARS`] that are fresh per-launch context (the
/// daemon-owned session and socket identity, the worktree a launch belongs
/// to, the hook event) rather than routing to an installation. A launch may
/// supply these itself; they are never inherited and never reset by the
/// post-rc restoration.
pub const LAUNCH_CONTEXT_VARS: &[&str] = &[
    "THEGN_CONTROL_SOCKET",
    "THEGN_SESSION_ID",
    "THEGN_WORKTREE",
    "THEGN_BRANCH",
    "THEGN_WORKSPACE",
    "THEGN_REPO_ROOT",
    "THEGN_FORKED_FROM",
    "THEGN_FORK_SCROLLBACK",
    "THEGN_PROMPT",
    "THEGN_EVENT",
];

fn is_reserved_var(key: &str) -> bool {
    INSTANCE_VARS.contains(&key)
        || key == INSTANCE_NAME_VAR
        || key == REASSERT_VAR
        || key == ZDOTDIR_USER_VAR
}

fn put(out: &mut Vec<(String, String)>, key: String, value: String) {
    out.retain(|(existing, _)| *existing != key);
    out.push((key, value));
}

/// Compose a child environment: `inherited` (already allowlist-filtered) with
/// every instance routing variable removed, then the launch's own `overlay`
/// (routing variables dropped, launch context kept), then the selected
/// instance's `exports` last so nothing can shadow them.
pub fn compose_launch_env(
    inherited: Vec<(String, String)>,
    overlay: &[(String, String)],
    exports: &[(String, String)],
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (key, value) in inherited {
        if !is_reserved_var(&key) {
            put(&mut out, key, value);
        }
    }
    for (key, value) in overlay {
        if !is_reserved_var(key) || LAUNCH_CONTEXT_VARS.contains(&key.as_str()) {
            put(&mut out, key.clone(), value.clone());
        }
    }
    for (key, value) in exports {
        put(&mut out, key.clone(), value.clone());
    }
    out
}

/// How a launch argv relates to the local installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchKind {
    /// A local shell at this argv index, possibly behind benign wrappers.
    Shell(usize),
    /// Another local program: it gets the instance environment.
    Local,
    /// A remote or confining launcher (ssh, container, sandbox): host paths
    /// and authority are not exported to it.
    Isolated,
}

const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "fish", "ksh", "mksh"];
const BENIGN_WRAPPERS: &[&str] = &[
    "systemd-run",
    "env",
    "nice",
    "ionice",
    "setsid",
    "taskset",
    "prlimit",
    "timeout",
    "stdbuf",
    "nohup",
];
const ISOLATING_LAUNCHERS: &[&str] = &[
    "ssh",
    "mosh",
    "mosh-client",
    "podman",
    "docker",
    "bwrap",
    "firejail",
    "nsjail",
    "sandbox-exec",
    "nsenter",
    "lxc",
    "incus",
    "kubectl",
    "apptainer",
    "singularity",
];

/// Final path component of a program word.
pub fn program_name(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

fn next_operand(argv: &[String], start: usize) -> usize {
    let mut index = start;
    while let Some(arg) = argv.get(index) {
        if matches!(arg.as_str(), "-u" | "-n" | "-c" | "-p" | "-C" | "-S") {
            index += 2;
        } else if arg.starts_with('-') || arg.contains('=') {
            index += 1;
        } else {
            break;
        }
    }
    index
}

/// Classify what `argv` launches, looking through benign wrappers such as
/// `systemd-run`, `env` and `nice`.
pub fn classify_launch(argv: &[String]) -> LaunchKind {
    let mut index = 0;
    while let Some(word) = argv.get(index) {
        let name = program_name(word);
        if ISOLATING_LAUNCHERS.contains(&name) {
            return LaunchKind::Isolated;
        }
        if SHELLS.contains(&name) {
            return LaunchKind::Shell(index);
        }
        if !BENIGN_WRAPPERS.contains(&name) {
            return LaunchKind::Local;
        }
        index = match argv.iter().skip(index + 1).position(|arg| arg == "--") {
            Some(offset) => index + 1 + offset + 1,
            None => next_operand(argv, index + 1),
        };
    }
    LaunchKind::Local
}

fn valid_var_name(key: &str) -> bool {
    key.bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Routing variables a shell must lose after rc processing: every instance
/// routing variable the selected instance does not itself set.
pub fn reassert_unset(exports: &[(String, String)]) -> Vec<&'static str> {
    INSTANCE_VARS
        .iter()
        .copied()
        .filter(|key| {
            !LAUNCH_CONTEXT_VARS.contains(key)
                && !exports.iter().any(|(set, _)| set.as_str() == *key)
        })
        .collect()
}

/// POSIX `sh` text that removes stale routing variables and re-exports
/// `exports`, once per shell, after rc files (for example home-manager session
/// vars) have reset them. The once-marker is a shell-local variable (never
/// exported, so every fresh shell restores again) and is read with `-`, so it
/// is safe under `set -u`.
pub fn reassert_snippet(exports: &[(String, String)]) -> String {
    let mut body = String::new();
    let unset = reassert_unset(exports);
    if !unset.is_empty() {
        body.push_str("unset -v ");
        body.push_str(&unset.join(" "));
        body.push_str("; ");
    }
    for (key, value) in exports {
        if !valid_var_name(key) {
            continue;
        }
        let quoted = value.replace('\'', "'\\''");
        body.push_str(&format!("export {key}='{quoted}'; "));
    }
    format!("if [ -z \"${{__thegn_reasserted-}}\" ]; then {body}__thegn_reasserted=1; fi")
}

/// The same restoration in fish syntax.
pub fn reassert_fish(exports: &[(String, String)]) -> String {
    let mut body = String::new();
    for key in reassert_unset(exports) {
        body.push_str(&format!("set -e {key}; "));
    }
    for (key, value) in exports {
        if !valid_var_name(key) {
            continue;
        }
        let quoted = value.replace('\\', "\\\\").replace('\'', "\\'");
        body.push_str(&format!("set -gx {key} '{quoted}'; "));
    }
    format!("if not set -q __thegn_reasserted; {body}set -g __thegn_reasserted 1; end")
}

/// A shell launch rewritten to restore the instance after rc processing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellEntry {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Index of the script operand of a `-c`-style invocation (`-c`, `-lc`, ...).
fn command_script_index(argv: &[String], start: usize) -> Option<usize> {
    for (index, arg) in argv.iter().enumerate().skip(start) {
        let flags = arg.strip_prefix('-')?;
        if arg == "--" {
            return None;
        }
        if flags.starts_with('-') {
            continue;
        }
        if flags.chars().all(|c| c.is_ascii_alphabetic()) && flags.contains('c') {
            return (index + 1 < argv.len()).then_some(index + 1);
        }
    }
    None
}

/// Install the restoration at the shell at `shell_index` of `argv`.
///
/// * A command invocation (`sh -lc CMD`, which never shows a prompt) gets the
///   restoration prepended to its script, which runs after login files.
/// * Interactive bash prepends it to the inherited `PROMPT_COMMAND`
///   (`existing_prompt_command`), preserving prompt hooks.
/// * Interactive zsh points `ZDOTDIR` at `zdotdir`, whose `.zshenv` installs a
///   first-prompt hook; `user_zdotdir` is the user's own directory.
/// * Interactive fish runs it as an init command, which fish evaluates after
///   `config.fish`.
pub fn shell_entry(
    argv: &[String],
    shell_index: usize,
    exports: &[(String, String)],
    existing_prompt_command: Option<&str>,
    zdotdir: Option<&Path>,
    user_zdotdir: Option<&str>,
) -> ShellEntry {
    let posix = reassert_snippet(exports);
    let name = argv.get(shell_index).map_or("", |word| program_name(word));
    let mut out = argv.to_vec();
    let mut env = vec![(REASSERT_VAR.to_owned(), posix.clone())];
    let args_start = shell_index + 1;
    if let Some(script) = command_script_index(&out, args_start) {
        let prefix = if name == "fish" {
            reassert_fish(exports)
        } else {
            posix
        };
        out[script] = format!("{prefix}\n{}", out[script]);
        return ShellEntry { argv: out, env };
    }
    match name {
        "bash" => {
            let mut hook = String::from("eval \"${THEGN_ENV_REASSERT-}\"");
            if let Some(previous) = existing_prompt_command.filter(|v| !v.trim().is_empty()) {
                hook.push('\n');
                hook.push_str(previous);
            }
            env.push(("PROMPT_COMMAND".to_owned(), hook));
        }
        "fish" => {
            out.insert(args_start, reassert_fish(exports));
            out.insert(args_start, "-C".to_owned());
        }
        "zsh" => {
            if let Some(dir) = zdotdir {
                env.push(("ZDOTDIR".to_owned(), dir.to_string_lossy().into_owned()));
                env.push((
                    ZDOTDIR_USER_VAR.to_owned(),
                    user_zdotdir.unwrap_or_default().to_owned(),
                ));
            }
        }
        _ => {}
    }
    ShellEntry { argv: out, env }
}

/// `.zshenv` for the zsh integration directory: restore the user's `ZDOTDIR`,
/// run their `.zshenv`, then install a one-shot first-prompt restoration (zsh
/// has no `PROMPT_COMMAND`).
pub const ZSH_INTEGRATION_ZSHENV: &str = r#"# Generated by thegn: restores the selected instance after rc files.
ZDOTDIR="${THEGN_ZDOTDIR_USER:-$HOME}"
[[ -r "$ZDOTDIR/.zshenv" ]] && source "$ZDOTDIR/.zshenv"
__thegn_reassert_precmd() {
  eval "${THEGN_ENV_REASSERT-}"
  precmd_functions=(${precmd_functions:#__thegn_reassert_precmd})
  unset -f __thegn_reassert_precmd
}
precmd_functions=(__thegn_reassert_precmd $precmd_functions)
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// `NAME=value` as an environment pair: data only, nothing is exported.
    fn pair(entry: &str) -> (String, String) {
        let (key, value) = entry.split_once('=').expect("NAME=value");
        (key.to_owned(), value.to_owned())
    }

    fn get<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn composed_env_drops_inherited_and_overlay_routing_but_keeps_launch_context() {
        let inherited = vec![
            pair("PATH=/usr/bin"),
            pair("THEGN_CONTROL_TOKEN=secret"),
            pair("THEGN_ROUTE_TOKEN=secret"),
            pair("THEGN_DIR=/stale"),
            pair("THEGN_PROFILE=stale"),
            pair("XDG_CONFIG_HOME=/stale"),
            pair("THEGN_SESSION_ID=inherited"),
            (REASSERT_VAR.to_owned(), "stale".to_owned()),
            pair("LANG=C"),
        ];
        let overlay = vec![
            pair("THEGN_SESSION_ID=fresh"),
            pair("THEGN_CONTROL_SOCKET=/run/d.sock"),
            pair("THEGN_CONTROL_ADDR=stale"),
            pair("XDG_STATE_HOME=/stale"),
            pair("EXTRA=1"),
        ];
        let exports = vec![pair("XDG_STATE_HOME=/dev/state"), pair("PATH=/dev/bin")];
        let env = compose_launch_env(inherited, &overlay, &exports);
        assert_eq!(get(&env, "THEGN_CONTROL_TOKEN"), None);
        assert_eq!(get(&env, "THEGN_ROUTE_TOKEN"), None);
        assert_eq!(get(&env, "THEGN_DIR"), None);
        assert_eq!(get(&env, "THEGN_PROFILE"), None);
        assert_eq!(get(&env, "XDG_CONFIG_HOME"), None);
        assert_eq!(get(&env, "THEGN_CONTROL_ADDR"), None);
        assert_eq!(get(&env, REASSERT_VAR), None);
        assert_eq!(get(&env, "THEGN_SESSION_ID"), Some("fresh"));
        assert_eq!(get(&env, "THEGN_CONTROL_SOCKET"), Some("/run/d.sock"));
        assert_eq!(get(&env, "XDG_STATE_HOME"), Some("/dev/state"));
        assert_eq!(get(&env, "PATH"), Some("/dev/bin"));
        assert_eq!(get(&env, "LANG"), Some("C"));
        assert_eq!(get(&env, "EXTRA"), Some("1"));
    }

    #[test]
    fn launches_are_classified_through_benign_wrappers() {
        assert_eq!(
            classify_launch(&argv(&["/bin/bash", "-i"])),
            LaunchKind::Shell(0)
        );
        assert_eq!(
            classify_launch(&argv(&[
                "systemd-run",
                "--scope",
                "-p",
                "CPUQuota=50%",
                "--",
                "zsh",
                "-i"
            ])),
            LaunchKind::Shell(5)
        );
        assert_eq!(
            classify_launch(&argv(&["env", "-u", "GIT_DIR", "bash", "-i"])),
            LaunchKind::Shell(3)
        );
        assert_eq!(
            classify_launch(&argv(&["claude", "--print"])),
            LaunchKind::Local
        );
        assert_eq!(
            classify_launch(&argv(&["systemd-run", "--", "bwrap", "--", "bash"])),
            LaunchKind::Isolated
        );
        assert_eq!(
            classify_launch(&argv(&["ssh", "host"])),
            LaunchKind::Isolated
        );
    }

    #[test]
    fn reassert_snippet_unsets_stale_routing_quotes_values_and_is_set_u_safe() {
        let exports = vec![pair("A=it's"), pair("bad key=x"), pair("THEGN_DIR=/d")];
        let s = reassert_snippet(&exports);
        assert!(s.contains(r"export A='it'\''s';"), "{s}");
        assert!(!s.contains("bad key"));
        assert!(s.contains("${__thegn_reasserted-}"), "{s}");
        assert!(s.contains("unset -v "), "{s}");
        assert!(s.contains("THEGN_CONTROL_TOKEN"), "{s}");
        assert!(
            !s.contains(" THEGN_DIR "),
            "an exported key is not unset: {s}"
        );
        assert!(
            !s.contains("THEGN_SESSION_ID "),
            "context is never unset: {s}"
        );
        assert!(
            !s.contains("export __thegn_reasserted"),
            "marker stays local: {s}"
        );
    }

    #[test]
    fn shell_entry_prefixes_command_scripts_and_hooks_interactive_shells() {
        let exports = vec![pair("XDG_STATE_HOME=/dev/state")];
        let login = shell_entry(
            &argv(&["sh", "-lc", "echo hi"]),
            0,
            &exports,
            None,
            None,
            None,
        );
        assert_eq!(login.argv[..2], argv(&["sh", "-lc"])[..]);
        assert!(login.argv[2].starts_with("if [ -z "), "{:?}", login.argv);
        assert!(login.argv[2].ends_with("\necho hi"), "{:?}", login.argv);

        let bash = shell_entry(
            &argv(&["bash", "-i"]),
            0,
            &exports,
            Some("history -a"),
            None,
            None,
        );
        assert_eq!(bash.argv, argv(&["bash", "-i"]));
        let hook = get(&bash.env, "PROMPT_COMMAND").unwrap_or_default();
        assert!(
            hook.starts_with("eval \"${THEGN_ENV_REASSERT-}\""),
            "{hook}"
        );
        assert!(hook.ends_with("\nhistory -a"), "existing hook kept: {hook}");
        assert!(get(&bash.env, REASSERT_VAR).is_some());

        let fish = shell_entry(&argv(&["fish", "-i"]), 0, &exports, None, None, None);
        assert_eq!(fish.argv[..2], argv(&["fish", "-C"])[..]);
        assert!(fish.argv[2].contains("set -gx XDG_STATE_HOME '/dev/state'"));
        assert_eq!(fish.argv[3], "-i");

        let zdir = Path::new("/state/zsh");
        let zsh = shell_entry(
            &argv(&["zsh", "-i"]),
            0,
            &exports,
            None,
            Some(zdir),
            Some("/home/u"),
        );
        assert_eq!(get(&zsh.env, "ZDOTDIR"), Some("/state/zsh"));
        assert_eq!(get(&zsh.env, ZDOTDIR_USER_VAR), Some("/home/u"));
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
        assert!(
            check_root_markers(
                InstanceKind::Stable,
                [&roots[0], &roots[1], &roots[2]],
                [&defaults[0], &defaults[1], &defaults[2]],
                [Some(stable), Some(stable), Some(stable)],
                None,
            )
            .is_ok()
        );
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
        assert!(
            check_root_markers(
                InstanceKind::Stable,
                [&roots[0], &roots[1], &roots[2]],
                [&roots[0], &roots[1], &roots[2]],
                [Some(stable), None, Some(stable)],
                None,
            )
            .is_ok()
        );
        let custom = fixture_path("/custom/config");
        let error = check_root_markers(
            InstanceKind::Stable,
            [&roots[0], &custom, &roots[2]],
            [&roots[0], &roots[1], &roots[2]],
            [Some(stable), None, Some(stable)],
            None,
        )
        .unwrap_err();
        assert!(
            error.contains("legacy adoption requires all roots"),
            "{error}"
        );
    }

    /// Every cargo build and every process test runs from a path no installer
    /// manages; refusing those made the whole CLI exit 2 before doing anything.
    #[test]
    fn only_marked_or_default_roots_are_managed() {
        let paths = |base: &str| {
            [
                fixture_path(&format!("{base}/state")),
                fixture_path(&format!("{base}/config")),
                fixture_path(&format!("{base}/home")),
            ]
        };
        let (stable, dev, own) = (paths("/stable"), paths("/dev"), paths("/own"));
        fn refs(p: &[PathBuf; 3]) -> [&Path; 3] {
            [&p[0], &p[1], &p[2]]
        }
        let layouts = [refs(&stable), refs(&dev)];
        let none = [None; 3];
        let marker = "dev 00000000-0000-5000-8000-000000000001";

        // An unrecognised binary is free to use unmarked roots...
        assert!(roots_are_unmanaged(None, refs(&stable), layouts, none));
        assert!(roots_are_unmanaged(None, refs(&own), layouts, none));
        // ...but never an instance's marked one.
        for index in 0..3 {
            let mut markers = none;
            markers[index] = Some(marker);
            assert!(!roots_are_unmanaged(None, refs(&own), layouts, markers));
            assert!(!roots_are_unmanaged(
                Some(InstanceKind::Dev),
                refs(&own),
                layouts,
                markers
            ));
        }
        // A selected instance may run on throwaway roots, not on a mix.
        for kind in [InstanceKind::Stable, InstanceKind::Dev] {
            assert!(roots_are_unmanaged(Some(kind), refs(&own), layouts, none));
            assert!(!roots_are_unmanaged(Some(kind), refs(&dev), layouts, none));
            for (index, borrowed) in stable.iter().enumerate() {
                let mut mixed = refs(&own);
                mixed[index] = borrowed;
                assert!(!roots_are_unmanaged(Some(kind), mixed, layouts, none));
            }
        }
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
    fn release_identity_requires_approved_stamp_and_no_test_helpers() {
        assert!(!release_stamped(false, false), "unstamped optimized build");
        assert!(release_stamped(true, false), "authorized release build");
        assert!(!release_stamped(true, true), "test-utils veto");
        const { assert!(!RELEASE_STAMPED, "unit-test build must remain untrusted") };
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
        if cfg!(windows) {
            // Selected stable keeps its LOCALAPPDATA state location.
            assert!(!values.contains_key("THEGN_STATE_DIR"));
        } else {
            assert_eq!(
                PathBuf::from(values["THEGN_STATE_DIR"]),
                fixture_path("/home/example").join(".local/state")
            );
        }
        // Stable keeps the platform cache/data defaults.
        assert!(!values.contains_key("THEGN_CACHE_DIR"));
        assert!(!values.contains_key("THEGN_DATA_DIR"));
        assert!(resolved.unset.contains(&"THEGN_STATE_DIR"));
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
        let state_dir = resolved
            .set
            .iter()
            .find(|(key, _)| *key == "THEGN_STATE_DIR")
            .map(|(_, value)| PathBuf::from(value));
        assert_eq!(
            state_dir,
            Some(fixture_path("/home/example").join(".thegn-devel/state"))
        );
        for (key, leaf) in [
            ("THEGN_CACHE_DIR", ".thegn-devel/cache"),
            ("THEGN_DATA_DIR", ".thegn-devel/data"),
        ] {
            let value = resolved
                .set
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| PathBuf::from(value));
            assert_eq!(value, Some(fixture_path("/home/example").join(leaf)));
        }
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
        assert!(
            check(
                &dev,
                &temp.real_path().join("shared/worktrees"),
                Some(custom)
            )
            .is_err()
        );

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
        let state = home.join(layout_path("dev_root").unwrap()).join("state");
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
