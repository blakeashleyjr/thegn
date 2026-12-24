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
            !LAUNCH_CONTEXT_VARS.contains(key) && !exports.iter().any(|(set, _)| set.as_str() == *key)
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

    fn pair(key: &str, value: &str) -> (String, String) {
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
            pair("PATH", "/usr/bin"),
            pair("THEGN_CONTROL_TOKEN", "secret"),
            pair("THEGN_ROUTE_TOKEN", "secret"),
            pair("THEGN_DIR", "/stale"),
            pair("THEGN_PROFILE", "stale"),
            pair("XDG_CONFIG_HOME", "/stale"),
            pair("THEGN_SESSION_ID", "inherited"),
            pair(REASSERT_VAR, "stale"),
            pair("LANG", "C"),
        ];
        let overlay = vec![
            pair("THEGN_SESSION_ID", "fresh"),
            pair("THEGN_CONTROL_SOCKET", "/run/d.sock"),
            pair("THEGN_CONTROL_ADDR", "stale"),
            pair("XDG_STATE_HOME", "/stale"),
            pair("EXTRA", "1"),
        ];
        let exports = vec![pair("XDG_STATE_HOME", "/dev/state"), pair("PATH", "/dev/bin")];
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
        assert_eq!(classify_launch(&argv(&["/bin/bash", "-i"])), LaunchKind::Shell(0));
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
        assert_eq!(classify_launch(&argv(&["claude", "--print"])), LaunchKind::Local);
        assert_eq!(
            classify_launch(&argv(&["systemd-run", "--", "bwrap", "--", "bash"])),
            LaunchKind::Isolated
        );
        assert_eq!(classify_launch(&argv(&["ssh", "host"])), LaunchKind::Isolated);
    }

    #[test]
    fn reassert_snippet_unsets_stale_routing_quotes_values_and_is_set_u_safe() {
        let exports = vec![pair("A", "it's"), pair("bad key", "x"), pair("THEGN_DIR", "/d")];
        let s = reassert_snippet(&exports);
        assert!(s.contains(r"export A='it'\''s';"), "{s}");
        assert!(!s.contains("bad key"));
        assert!(s.contains("${__thegn_reasserted-}"), "{s}");
        assert!(s.contains("unset -v "), "{s}");
        assert!(s.contains("THEGN_CONTROL_TOKEN"), "{s}");
        assert!(!s.contains(" THEGN_DIR "), "an exported key is not unset: {s}");
        assert!(!s.contains("THEGN_SESSION_ID "), "context is never unset: {s}");
        assert!(!s.contains("export __thegn_reasserted"), "marker stays local: {s}");
    }

    #[test]
    fn shell_entry_prefixes_command_scripts_and_hooks_interactive_shells() {
        let exports = vec![pair("XDG_STATE_HOME", "/dev/state")];
        let login = shell_entry(&argv(&["sh", "-lc", "echo hi"]), 0, &exports, None, None, None);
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
        assert!(hook.starts_with("eval \"${THEGN_ENV_REASSERT-}\""), "{hook}");
        assert!(hook.ends_with("\nhistory -a"), "existing hook kept: {hook}");
        assert!(get(&bash.env, REASSERT_VAR).is_some());

        let fish = shell_entry(&argv(&["fish", "-i"]), 0, &exports, None, None, None);
        assert_eq!(fish.argv[..2], argv(&["fish", "-C"])[..]);
        assert!(fish.argv[2].contains("set -gx XDG_STATE_HOME '/dev/state'"));
        assert_eq!(fish.argv[3], "-i");

        let zdir = Path::new("/state/zsh");
        let zsh = shell_entry(&argv(&["zsh", "-i"]), 0, &exports, None, Some(zdir), Some("/home/u"));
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
}
