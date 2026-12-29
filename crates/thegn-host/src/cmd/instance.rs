//! Select an installation before startup resolves any instance paths.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::{Subcommand, ValueEnum};
use thegn_core::sandbox_backend::{HostOs, host_os};

use thegn_core::instance::{InstalledInstances, InstanceEnv};

const INSTANCE_VARS: &[&str] = thegn_core::instance::INSTANCE_VARS;

/// Set when the startup check found that this process belongs to no installed
/// instance (`thegn_core::instance::roots_are_unmanaged`).
static UNMANAGED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Record that this process belongs to no installed instance, so its panes are
/// not told that they do.
pub(crate) fn mark_unmanaged() {
    // Marking twice changes nothing.
    UNMANAGED.get_or_init(|| ());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Instance {
    Stable,
    Dev,
}

#[derive(Debug, Subcommand, Clone, PartialEq, Eq)]
pub enum Action {
    /// Print this instance's environment for scripts and hooks.
    Env {
        instance: String,
        /// Print a JSON object instead of shell commands.
        #[arg(long)]
        json: bool,
        /// Include commands to remove inherited instance variables.
        #[arg(long)]
        unset: bool,
    },
    /// Run a command with this instance's clean environment.
    Exec {
        instance: String,
        /// Command and arguments to execute.
        #[arg(last = true, required = true, value_name = "COMMAND")]
        command: Vec<OsString>,
    },
}

pub fn parse_instance(value: &str) -> Result<Instance> {
    match value {
        "stable" => Ok(Instance::Stable),
        "dev" => Ok(Instance::Dev),
        _ => Err(crate::cmd::NotFound(format!(
            "unknown instance {value:?}; known instances: stable, dev"
        ))
        .into()),
    }
}

pub fn take_selector(
    args: impl IntoIterator<Item = OsString>,
) -> Result<Option<(Instance, Vec<OsString>)>> {
    let args: Vec<_> = args.into_iter().collect();
    let mut instance = None;
    let mut remove = std::collections::BTreeSet::new();
    let mut index = 1;
    let mut command_seen = false;
    let mut late_selector = false;
    while index < args.len() {
        let Some(text) = args[index].to_str() else {
            // A non-UTF-8 token is still an option when its ASCII prefix starts
            // with `-` (for example `--config=<native path>`); only operands
            // mark the command as seen. The original OsString is forwarded.
            if !args[index].to_string_lossy().starts_with('-') {
                command_seen = true;
            }
            index += 1;
            continue;
        };
        if text == "--" {
            break;
        }
        if matches!(
            text,
            "--config" | "--log-level" | "--profile" | "--set" | "--connect"
        ) {
            index = (index + 2).min(args.len());
            continue;
        }
        if text == "--instance" {
            let value = args
                .get(index + 1)
                .context("--instance requires stable or dev")?;
            let parsed = parse_instance(
                value
                    .to_str()
                    .context("--instance requires stable or dev")?,
            )?;
            if instance.is_some() || late_selector {
                bail!("--instance may be specified only once");
            }
            if command_seen {
                late_selector = true;
            } else {
                instance = Some(parsed);
                remove.insert(index);
                remove.insert(index + 1);
            }
            index += 2;
            continue;
        }
        if let Some(value) = text.strip_prefix("--instance=") {
            let parsed = parse_instance(value)?;
            if instance.is_some() || late_selector {
                bail!("--instance may be specified only once");
            }
            if command_seen {
                late_selector = true;
            } else {
                instance = Some(parsed);
                remove.insert(index);
            }
            index += 1;
            continue;
        }
        if !text.starts_with('-') {
            command_seen = true;
        }
        index += 1;
    }
    let Some(instance) = instance else {
        if late_selector {
            bail!("--instance must appear before the command");
        }
        return Ok(None);
    };
    let forwarded = args
        .into_iter()
        .enumerate()
        .filter_map(|(index, arg)| (index > 0 && !remove.contains(&index)).then_some(arg))
        .collect();
    let target = Target::resolve(instance)?;
    if selected_environment_matches(&target) {
        return Ok(None);
    }
    Ok(Some((instance, forwarded)))
}

fn selected_environment_matches(target: &Target) -> bool {
    let Ok(current) = env::current_exe() else {
        return false;
    };
    let current = std::fs::canonicalize(&current).unwrap_or(current);
    let target_binary =
        std::fs::canonicalize(&target.binary).unwrap_or_else(|_| target.binary.clone());
    if current != target_binary {
        return false;
    }
    if target
        .exports
        .iter()
        .any(|(key, value)| env::var_os(key) != Some(value.clone()))
    {
        return false;
    }
    if env::var_os("THEGN_INSTANCE_SELECTED").as_deref() != Some(OsStr::new("1")) {
        return false;
    }
    if credential_vars()
        .iter()
        .any(|key| env::var_os(OsStr::new(key)).is_some())
    {
        return false;
    }
    INSTANCE_VARS.iter().all(|key| {
        *key == "THEGN_INSTANCE_SELECTED"
            || target.exports.iter().any(|(set_key, _)| set_key == key)
            || env::var_os(key).is_none()
    })
}

struct Target {
    binary: PathBuf,
    exports: Vec<(&'static str, OsString)>,
}

impl Target {
    fn resolve(instance: Instance) -> Result<Self> {
        let home = crate::platform::account_home()
            .or_else(|| {
                if host_os() == HostOs::Windows {
                    env::var_os("USERPROFILE")
                        .or_else(|| env::var_os("HOME"))
                        .map(PathBuf::from)
                } else {
                    None
                }
            })
            .filter(|path| path.is_absolute())
            .context("could not resolve the account home for instance selection")?;
        let path = env::var_os("PATH");
        let stable_binary = find_stable_binary(&home, path.as_deref())?;
        let exe = if host_os() == HostOs::Windows {
            "thegn.exe"
        } else {
            "thegn"
        };
        let dev_binary = home
            .join(
                thegn_core::instance::layout_path("dev_binary")
                    .context("missing dev_binary in instance-layout.txt")?,
            )
            .with_file_name(exe);
        let installed = InstalledInstances {
            home,
            stable_binary,
            dev_binary,
            path,
        };
        Self::from_env(
            thegn_core::instance::resolve_instance(instance_name(instance), &installed)
                .map_err(anyhow::Error::msg)?,
        )
    }

    #[cfg(test)]
    fn new(instance: Instance, home: &Path, path: Option<&OsStr>) -> Result<Self> {
        let exe = if host_os() == HostOs::Windows {
            "thegn.exe"
        } else {
            "thegn"
        };
        let dev_binary = home
            .join(
                thegn_core::instance::layout_path("dev_binary")
                    .context("missing dev_binary in instance-layout.txt")?,
            )
            .with_file_name(exe);
        let installed = InstalledInstances {
            home: home.to_path_buf(),
            stable_binary: find_stable_binary(home, path)?,
            dev_binary,
            path: path.map(OsStr::to_owned),
        };
        Self::from_env(
            thegn_core::instance::resolve_instance(instance_name(instance), &installed)
                .map_err(anyhow::Error::msg)?,
        )
    }

    fn from_env(env: InstanceEnv) -> Result<Self> {
        Ok(Self {
            binary: env.binary,
            exports: env.set,
        })
    }

    fn command(&self, program: &OsStr, args: &[OsString]) -> Command {
        let inherited: Vec<_> = env::vars_os().collect();
        self.command_with_env(program, args, &inherited)
    }

    fn command_with_env(
        &self,
        program: &OsStr,
        args: &[OsString],
        inherited: &[(OsString, OsString)],
    ) -> Command {
        let mut command = Command::new(program);
        command.args(args);
        for key in INSTANCE_VARS {
            command.env_remove(key);
        }
        let credential_names = credential_vars_for_names(
            inherited
                .iter()
                .map(|(key, _)| key.to_string_lossy().into_owned()),
        );
        for key in credential_names {
            command.env_remove(OsStr::new(&key));
        }
        for (key, _) in inherited {
            if is_secret_env_key(key.as_os_str()) {
                command.env_remove(key);
            }
        }
        command.envs(self.exports.iter().map(|(key, value)| (*key, value)));
        command
    }
}

fn instance_name(instance: Instance) -> &'static str {
    match instance {
        Instance::Stable => "stable",
        Instance::Dev => "dev",
    }
}

fn find_stable_binary(home: &Path, path: Option<&OsStr>) -> Result<PathBuf> {
    let exe = if host_os() == HostOs::Windows {
        "thegn.exe"
    } else {
        "thegn"
    };
    let managed = home
        .join(
            thegn_core::instance::layout_path("stable_binary")
                .context("missing stable_binary in instance-layout.txt")?,
        )
        .with_file_name(exe);
    if managed.is_file() {
        return Ok(managed);
    }
    // A relative entry (`.`, an empty one) names whatever directory the
    // caller happens to be in, and a drive-relative Windows entry names
    // whatever directory is on the caller's current drive; a `thegn` found
    // there is not an installation.
    let candidates = path
        .into_iter()
        .flat_map(env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(exe));
    let dev_root = home.join(
        thegn_core::instance::layout_path("dev_root")
            .context("missing dev_root in instance-layout.txt")?,
    );
    Ok(candidates
        .into_iter()
        .find(|candidate| candidate.is_file() && !candidate.starts_with(&dev_root))
        .unwrap_or(managed))
}

fn credential_vars() -> Vec<String> {
    credential_vars_for_names(env::vars_os().map(|(key, _)| key.to_string_lossy().into_owned()))
}

fn credential_vars_for_names<I: IntoIterator<Item = String>>(names: I) -> Vec<String> {
    thegn_core::profile::switch_env_vars_to_clear(names)
}

pub fn exec(instance: Instance, args: Vec<OsString>) -> Result<()> {
    let target = Target::resolve(instance)?;
    ensure_installed(instance, &target)?;
    let mut command = target.command(target.binary.as_os_str(), &args);
    command.env("THEGN_INSTANCE_SELECTED", "1");
    crate::platform::exec_command_noshell(command, 1).map_err(|error| {
        crate::cmd::NotFound(format!(
            "{} is unavailable; install the {} instance first ({error})",
            target.binary.display(),
            instance_name(instance)
        ))
        .into()
    })
}

pub fn exec_command(instance: Instance, mut args: Vec<OsString>) -> Result<()> {
    let target = Target::resolve(instance)?;
    let Some(program) = (!args.is_empty()).then(|| args.remove(0)) else {
        bail!("instance exec requires a command after --");
    };
    crate::platform::exec_command_noshell(target.command(&program, &args), 1).map_err(|error| {
        crate::cmd::NotFound(format!(
            "could not launch selected command {program:?}: {error}"
        ))
        .into()
    })
}

/// The instance this running process serves, from the resolved channel (which
/// already honours the `THEGN_CHANNEL` aliases, case and the build default).
fn running_instance() -> Instance {
    match crate::channel_state::current() {
        thegn_core::channel::Channel::Dev => Instance::Dev,
        thegn_core::channel::Channel::Stable => Instance::Stable,
    }
}

/// The selected instance's exports, plus any explicit state/config roots the
/// running daemon itself was started with (its own identity wins over the
/// layout default), plus `THEGN_INSTANCE`.
fn exports_with(
    instance: Instance,
    target: &Target,
    own: &dyn Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = target
        .exports
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.to_string_lossy().into_owned()))
        .collect();
    for key in ["XDG_STATE_HOME", "THEGN_DIR", "THEGN_CONFIG_DIR"] {
        if let Some(value) = own(key).filter(|value| Path::new(value).is_absolute()) {
            out.retain(|(existing, _)| existing.as_str() != key);
            out.push((key.to_owned(), value));
        }
    }
    out.push((
        thegn_core::instance::INSTANCE_NAME_VAR.to_owned(),
        instance_name(instance).to_owned(),
    ));
    out
}

/// The exports of a process that belongs to no installed instance: its own
/// binary, roots and channel. Naming an instance would make the same binary
/// check itself against an installation inside the pane and refuse to run.
fn unmanaged_exports(
    binary: &Path,
    path: Option<&OsStr>,
    [home, state, config, app_home]: [&Path; 4],
    channel: thegn_core::channel::Channel,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = [
        ("HOME", home),
        ("THEGN_BIN", binary),
        ("THEGN_CONFIG_DIR", config),
        ("THEGN_DIR", app_home),
        ("XDG_STATE_HOME", state),
        ("THEGN_STATE_DIR", state),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_string_lossy().into_owned()))
    .collect();
    if let Some(path) = path {
        out.push(("PATH".to_owned(), path.to_string_lossy().into_owned()));
    }
    out.push(("THEGN_CHANNEL".to_owned(), channel.as_str().to_owned()));
    out
}

/// The exact environment a pane, agent or hook of the running instance gets.
pub(crate) fn current_exports() -> Result<Vec<(String, String)>> {
    if UNMANAGED.get().is_some() {
        return Ok(unmanaged_exports(
            &env::current_exe()?,
            env::var_os("PATH").as_deref(),
            [
                &thegn_core::util::home(),
                &thegn_core::util::xdg_state_home(),
                &thegn_core::util::thegn_config_dir(),
                &thegn_core::util::thegn_dir(),
            ],
            crate::channel_state::current(),
        ));
    }
    let instance = running_instance();
    let target = Target::resolve(instance)?;
    Ok(exports_with(instance, &target, &|key| env::var(key).ok()))
}

/// The same exports, logging and returning nothing when the installation
/// cannot be resolved: a launch then carries no routing rather than a stale one.
pub(crate) fn current_exports_or_empty() -> Vec<(String, String)> {
    current_exports().unwrap_or_else(|error| {
        tracing::warn!(
            target: "thegn::instance",
            %error,
            "instance environment unresolved; launching without it"
        );
        Vec::new()
    })
}

/// Static zsh integration directory (its `.zshenv` restores the instance after
/// rc files); `None` when it cannot be written.
fn zsh_integration_dir() -> Option<PathBuf> {
    let dir = thegn_core::util::xdg_state_home()
        .join("thegn")
        .join("shell-integration")
        .join("zsh");
    std::fs::create_dir_all(&dir).ok()?;
    let file = dir.join(".zshenv");
    // A missing or unreadable file is simply rewritten.
    let current = std::fs::read(&file).unwrap_or_default();
    if current != thegn_core::instance::ZSH_INTEGRATION_ZSHENV.as_bytes() {
        std::fs::write(&file, thegn_core::instance::ZSH_INTEGRATION_ZSHENV).ok()?;
    }
    Some(dir)
}

/// Compose a launch's argv and environment from scratch. `inherited` is the
/// allowlist-filtered host environment; every instance routing variable is
/// removed from it and from `overlay`, then `exports` are installed, and a
/// local shell (possibly behind benign wrappers) is rewritten to restore them
/// after its rc files. Remote and confining launchers get no exports.
pub(crate) fn compose_launch(
    argv: &[String],
    inherited: Vec<(String, String)>,
    overlay: &[(String, String)],
    exports: &[(String, String)],
    zdotdir: &dyn Fn() -> Option<PathBuf>,
) -> (Vec<String>, Vec<(String, String)>) {
    use thegn_core::instance::{
        LaunchKind, classify_launch, compose_launch_env, program_name, shell_entry,
    };
    let kind = classify_launch(argv);
    let mut exports: Vec<(String, String)> = if kind == LaunchKind::Isolated {
        Vec::new()
    } else {
        exports.to_vec()
    };
    // The launch may pin the exact build that dispatched it (an agent's
    // `THEGN_BIN`) so a worker calls back into that build; only an absolute
    // path is honoured.
    let pinned_bin = overlay
        .iter()
        .rev()
        .find(|(key, value)| key.as_str() == "THEGN_BIN" && Path::new(value).is_absolute())
        .map(|(_, value)| value.clone());
    if let Some(bin) = pinned_bin
        && !exports.is_empty()
    {
        exports.retain(|(key, _)| key.as_str() != "THEGN_BIN");
        exports.push(("THEGN_BIN".to_owned(), bin));
    }
    let exports = exports.as_slice();
    let mut env = compose_launch_env(inherited, overlay, exports);
    let LaunchKind::Shell(index) = kind else {
        return (argv.to_vec(), env);
    };
    if exports.is_empty() {
        return (argv.to_vec(), env);
    }
    let current = |env: &[(String, String)], key: &str| {
        env.iter()
            .rev()
            .find(|(existing, _)| existing.as_str() == key)
            .map(|(_, value)| value.clone())
    };
    let zdir = (argv.get(index).map(|word| program_name(word)) == Some("zsh"))
        .then_some(zdotdir)
        .and_then(|provider| provider());
    let entry = shell_entry(
        argv,
        index,
        exports,
        current(&env, "PROMPT_COMMAND").as_deref(),
        zdir.as_deref(),
        current(&env, "ZDOTDIR")
            .or_else(|| current(&env, "HOME"))
            .as_deref(),
    );
    for (key, value) in entry.env {
        env.retain(|(existing, _)| *existing != key);
        env.push((key, value));
    }
    (entry.argv, env)
}

/// `compose_launch` for the running instance, from the host environment.
pub(crate) fn pane_launch(
    argv: &[String],
    inherited: Vec<(String, String)>,
    overlay: &[(String, String)],
) -> (Vec<String>, Vec<(String, String)>) {
    compose_launch(
        argv,
        inherited,
        overlay,
        &current_exports_or_empty(),
        &zsh_integration_dir,
    )
}

/// The complete child environment for a launch built from scratch (the Lead
/// harness): curated host infrastructure, the selected instance and the
/// launch's own `overlay`, nothing else.
pub(crate) fn clean_command_env(
    argv: &[String],
    overlay: &[(String, String)],
) -> Vec<(String, String)> {
    pane_launch(argv, thegn_core::util::host_base_env(), overlay).1
}

/// Strip stale instance routing from an inheriting `command` and install the
/// selected instance when `install` (queued agent commands, which keep their
/// credential inheritance rules). Launch context variables are left to the
/// caller.
pub(crate) fn apply_to_command(command: &mut Command, install: bool) {
    for key in INSTANCE_VARS {
        if !thegn_core::instance::LAUNCH_CONTEXT_VARS.contains(key) {
            command.env_remove(key);
        }
    }
    for key in [
        thegn_core::instance::INSTANCE_NAME_VAR,
        thegn_core::instance::REASSERT_VAR,
        thegn_core::instance::ZDOTDIR_USER_VAR,
    ] {
        command.env_remove(key);
    }
    if install {
        command.envs(current_exports_or_empty());
    }
}

pub fn run_action(action: &Action) -> Result<()> {
    match action {
        Action::Env {
            instance,
            json,
            unset,
        } => print_env(parse_instance(instance)?, *json, *unset),
        Action::Exec { instance, command } => {
            exec_command(parse_instance(instance)?, command.clone())
        }
    }
}

pub fn refuse_schema_mismatch(observed: Option<i64>, supported: i64) -> Result<()> {
    if let Some(observed) = observed
        && observed != supported
    {
        bail!(
            "selected instance database schema mismatch: found v{observed}, this binary supports v{supported}; refusing to migrate the selected instance"
        );
    }
    Ok(())
}

fn ensure_installed(instance: Instance, target: &Target) -> Result<()> {
    if crate::platform::is_runnable_tool(&target.binary) {
        return Ok(());
    }
    let name = match instance {
        Instance::Stable => "stable",
        Instance::Dev => "dev",
    };
    Err(crate::cmd::NotFound(format!(
        "{} is not installed or executable; install the {name} instance first",
        target.binary.display()
    ))
    .into())
}

pub fn print_env(instance: Instance, json: bool, unset: bool) -> Result<()> {
    let target = Target::resolve(instance)?;
    if json {
        let set: std::collections::BTreeMap<_, _> = target
            .exports
            .iter()
            .map(|(key, value)| {
                let value = value.to_string_lossy();
                let value = if is_secret_env_key(OsStr::new(*key)) {
                    "[REDACTED]".into()
                } else {
                    value
                };
                ((*key).to_owned(), value.into_owned())
            })
            .collect();
        let unset_vars = if unset {
            shell_unset_vars()
        } else {
            Vec::new()
        };
        let value = serde_json::json!({
            "instance": match instance { Instance::Stable => "stable", Instance::Dev => "dev" },
            "set": set,
            "unset": unset_vars,
        });
        return crate::cmd::emit_json(&value);
    }
    let mut script = String::new();
    if unset {
        let unset_vars = shell_unset_vars();
        writeln!(script, "unset {}", unset_vars.join(" "))?;
    }
    for (key, value) in &target.exports {
        let value = value
            .to_str()
            .with_context(|| format!("{key} is not UTF-8"))?;
        writeln!(script, "export {key}={}", thegn_core::util::sh_quote(value))?;
    }
    std::io::stdout().lock().write_all(script.as_bytes())?;
    Ok(())
}

fn is_secret_env_key(key: &OsStr) -> bool {
    let key = key.to_string_lossy().to_ascii_uppercase();
    key.contains("TOKEN")
        || key.contains("KEY")
        || key.contains("SECRET")
        || key.contains("PASSWORD")
}

fn shell_unset_vars() -> Vec<String> {
    let mut names: std::collections::BTreeSet<String> =
        INSTANCE_VARS.iter().map(|key| (*key).to_owned()).collect();
    names.extend(
        credential_vars()
            .into_iter()
            .filter(|name| valid_shell_var_name(name)),
    );
    names.into_iter().collect()
}

fn valid_shell_var_name(name: &str) -> bool {
    name.bytes().enumerate().all(|(index, byte)| {
        byte == b'_' || byte.is_ascii_alphanumeric() && (index > 0 || !byte.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_home() -> PathBuf {
        if host_os() == HostOs::Windows {
            PathBuf::from("C:/account-home")
        } else {
            PathBuf::from("/account-home")
        }
    }

    #[test]
    fn selector_consumes_only_the_leading_option() {
        let args = ["thegn", "debug", "--", "--instance", "stable"];
        assert!(take_selector(args.map(OsString::from)).unwrap().is_none());
        let args = ["thegn", "debug", "run", "app", "--instance=dev"];
        assert!(take_selector(args.map(OsString::from)).is_err());
        let args = [
            "thegn",
            "--instance",
            "stable",
            "debug",
            "--",
            "--instance=dev",
        ];
        let (instance, forwarded) = take_selector(args.map(OsString::from)).unwrap().unwrap();
        assert_eq!(instance, Instance::Stable);
        assert_eq!(
            forwarded,
            ["debug", "--", "--instance=dev"].map(OsString::from)
        );
    }

    #[test]
    fn selector_accepts_equals_form_and_rejects_unknown_or_duplicate_instance() {
        let args = ["thegn", "--instance=dev", "info"].map(OsString::from);
        assert_eq!(take_selector(args).unwrap().unwrap().0, Instance::Dev);
        let args = ["thegn", "--instance", "other"].map(OsString::from);
        assert!(take_selector(args).is_err());
        assert!(
            parse_instance("other")
                .unwrap_err()
                .downcast_ref::<crate::cmd::NotFound>()
                .is_some()
        );
        let args = [
            "thegn",
            "--instance=dev",
            "--profile",
            "work",
            "--instance=stable",
        ]
        .map(OsString::from);
        assert!(take_selector(args).is_err());
        let args = [
            "thegn",
            "--profile",
            "work",
            "--instance",
            "stable",
            "api",
            "call",
        ]
        .map(OsString::from);
        let (_, forwarded) = take_selector(args).unwrap().unwrap();
        assert_eq!(
            forwarded,
            ["--profile", "work", "api", "call"].map(OsString::from)
        );
        let args = ["thegn", "api", "call", "--", "--instance=stable"].map(OsString::from);
        assert!(take_selector(args).unwrap().is_none());
        let args = [
            "thegn",
            "--connect",
            "https://daemon.example.invalid",
            "--instance",
            "dev",
            "api",
            "call",
        ]
        .map(OsString::from);
        let (instance, forwarded) = take_selector(args).unwrap().unwrap();
        assert_eq!(instance, Instance::Dev);
        assert_eq!(
            forwarded,
            ["--connect", "https://daemon.example.invalid", "api", "call"].map(OsString::from)
        );
    }

    #[test]
    fn non_utf8_operand_before_the_selector_counts_as_the_command() {
        let Some(non_utf8) = crate::platform::test_non_utf8_file_name() else {
            return;
        };
        let args = vec![
            OsString::from("thegn"),
            non_utf8,
            OsString::from("--instance"),
            OsString::from("dev"),
        ];
        let error = take_selector(args).unwrap_err().to_string();
        assert!(
            error.contains("--instance must appear before the command"),
            "{error}"
        );
    }

    #[test]
    fn non_utf8_attached_global_option_before_the_selector_is_forwarded() {
        let Some(non_utf8) = crate::platform::test_non_utf8_file_name() else {
            return;
        };
        let mut config_arg = OsString::from("--config=/tmp/");
        config_arg.push(&non_utf8);
        let args = vec![
            OsString::from("thegn"),
            config_arg.clone(),
            OsString::from("--instance"),
            OsString::from("dev"),
            OsString::from("info"),
        ];
        let (instance, forwarded) = take_selector(args).unwrap().unwrap();
        assert_eq!(instance, Instance::Dev);
        assert_eq!(
            forwarded,
            [config_arg, OsString::from("info")],
            "the original argument must be forwarded unchanged"
        );
    }

    #[test]
    fn instance_variable_list_covers_documented_instance_context() {
        let wrapper = include_str!("../../testdata/instance-lane-wrapper.env");
        let names: Vec<_> = wrapper
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name))
            .collect();
        for key in &names {
            assert!(
                INSTANCE_VARS.contains(key),
                "wrapper variable is not scrubbed: {key}"
            );
        }
        let home = fixture_home();
        let state_home = home.join(".local/state");
        let target = Target::new(Instance::Stable, &home, None).unwrap();
        let inherited: Vec<_> = names
            .iter()
            .map(|name| (OsString::from(*name), OsString::from("fixture-value")))
            .collect();
        let command = target.command_with_env(OsStr::new("true"), &[], &inherited);
        let vars: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        for key in names {
            match key {
                "THEGN_BIN" => assert_eq!(
                    vars.get(OsStr::new(key)),
                    Some(&Some(target.binary.as_os_str())),
                    "{key}"
                ),
                "XDG_STATE_HOME" => assert_eq!(
                    vars.get(OsStr::new(key)),
                    Some(&Some(state_home.as_os_str())),
                    "{key}"
                ),
                _ => assert_eq!(vars.get(OsStr::new(key)), Some(&None), "{key}"),
            }
        }
    }

    #[test]
    fn selected_command_uses_installation_paths_and_clears_routing_overrides() {
        let home = fixture_home();
        let args = ["api", "call", "issues.list", "arg; $(touch nope)"].map(OsString::from);
        let executable = if host_os() == HostOs::Windows {
            "thegn.exe"
        } else {
            "thegn"
        };
        for (instance, bin) in [
            (Instance::Stable, format!(".local/lib/thegn/{executable}")),
            (Instance::Dev, format!(".thegn-devel/bin/{executable}")),
        ] {
            let target = Target::new(instance, &home, None).unwrap();
            let command = target.command(target.binary.as_os_str(), &args);
            assert_eq!(Path::new(command.get_program()), home.join(bin));
            assert!(command.get_args().eq(args.iter().map(OsString::as_os_str)));
            let vars: std::collections::BTreeMap<_, _> = command.get_envs().collect();
            for key in [
                "THEGN_CONTROL_SOCKET",
                "THEGN_CONTROL_ADDR",
                "THEGN_CONTROL_TOKEN",
                "THEGN_PROFILE",
                "THEGN_DEFAULT_STATE_HOME",
                "THEGN_DEVEL_BIN",
                "THEGN_SESSION_ID",
            ] {
                assert_eq!(vars.get(OsStr::new(key)), Some(&None), "{key}");
            }
            let config_dir = if instance == Instance::Stable {
                home.join(".config/thegn")
            } else {
                home.join(".config/thegn-dev")
            };
            let state_home = if instance == Instance::Stable {
                home.join(".local/state")
            } else {
                home.join(".thegn-devel/state")
            };
            const STATE_HOME_KEY: &str = "XDG_STATE_HOME";
            const DEV_HOME_KEY: &str = "THEGN_DIR";
            for (key, expected_value) in [
                ("THEGN_CONFIG_DIR", config_dir),
                (STATE_HOME_KEY, state_home),
                (DEV_HOME_KEY, home.join(".thegn-devel/home")),
                ("THEGN_NO_MIGRATE", PathBuf::from("1")),
                ("THEGN_CHANNEL", PathBuf::from("dev")),
            ] {
                let expected = if instance == Instance::Stable
                    && matches!(key, "THEGN_DIR" | "THEGN_NO_MIGRATE" | "THEGN_CHANNEL")
                {
                    None
                } else {
                    Some(expected_value.as_path())
                };
                assert_eq!(vars[OsStr::new(key)].map(Path::new), expected, "{key}");
            }
            assert_eq!(
                vars[OsStr::new("THEGN_BIN")],
                Some(target.binary.as_os_str())
            );
            assert_eq!(vars.get(OsStr::new("THEGN_SANDBOX")), Some(&None));
            assert!(!vars.contains_key(OsStr::new("XDG_RUNTIME_DIR")));
        }
    }

    #[test]
    fn instance_exec_uses_first_operand_as_program_and_keeps_argument_boundaries() {
        let home = fixture_home();
        let target = Target::new(Instance::Stable, &home, None).unwrap();
        let args = ["git", "push", "argument; $(must-not-run)"].map(OsString::from);
        let command = target.command(OsStr::new("true"), &[]);
        let exec = target.command(&args[0], &args[1..]);
        assert_eq!(exec.get_program(), OsStr::new("git"));
        assert!(
            exec.get_args()
                .eq(args[1..].iter().map(OsString::as_os_str))
        );
        assert_ne!(command.get_program(), exec.get_program());
    }

    #[test]
    fn stable_binary_discovery_finds_home_manager_path_installations() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".nix-profile/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let name = if host_os() == HostOs::Windows {
            "thegn.exe"
        } else {
            "thegn"
        };
        let binary = bin.join(name);
        std::fs::write(&binary, b"fixture").unwrap();
        let path = env::join_paths([bin]).unwrap();
        assert_eq!(
            find_stable_binary(home.path(), Some(&path)).unwrap(),
            binary
        );
    }

    #[test]
    fn stable_binary_discovery_skips_relative_path_entries() {
        let home = tempfile::tempdir().unwrap();
        // A directory under the current one, named by a relative PATH entry.
        let here = tempfile::Builder::new()
            .prefix("relative-path-fixture")
            .tempdir_in(".")
            .unwrap();
        let name = if host_os() == HostOs::Windows {
            "thegn.exe"
        } else {
            "thegn"
        };
        std::fs::write(here.path().join(name), b"fixture").unwrap();
        let relative = PathBuf::from(here.path().file_name().unwrap());
        assert!(relative.join(name).is_file());
        let path = env::join_paths([relative]).unwrap();
        let found = find_stable_binary(home.path(), Some(&path)).unwrap();
        assert!(found.is_absolute(), "{}", found.display());
        assert!(found.starts_with(home.path()), "{}", found.display());
    }

    #[test]
    fn stable_binary_discovery_skips_windows_rooted_path_without_drive() {
        if !cfg!(windows) {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".nix-profile/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("thegn.exe"), b"fixture").unwrap();
        // A drive-relative path (`\...`) has a root but no drive prefix, so
        // it resolves on whichever drive the caller is on.
        let mut rooted = PathBuf::from("\\");
        for component in bin.components() {
            if let std::path::Component::Normal(part) = component {
                rooted.push(part);
            }
        }
        assert!(rooted.has_root());
        assert!(!rooted.is_absolute());
        let path = env::join_paths([rooted]).unwrap();
        let found = find_stable_binary(home.path(), Some(&path)).unwrap();
        assert_eq!(found, home.path().join(".local/lib/thegn/thegn.exe"));
    }

    #[test]
    fn selected_schema_guard_refuses_mismatch_without_changing_observed_version() {
        let version = 122;
        let error = refuse_schema_mismatch(Some(version), 123).unwrap_err();
        assert!(error.to_string().contains("refusing to migrate"));
        assert_eq!(version, 122);
        assert!(refuse_schema_mismatch(Some(123), 123).is_ok());
    }

    #[test]
    fn credential_cleanup_includes_auth_data_and_selectors() {
        let fixture = [
            "DOCKER_AUTH_CONFIG=fixture-docker-auth",
            "SSH_AUTH_SOCK=/tmp/fixture-ssh-agent.sock",
            "GH_CONFIG_DIR=/tmp/fixture-gh-config",
            "GH_TOKEN=fixture-token",
            "ANTHROPIC_API_KEY=fixture-key",
        ];
        let names = fixture
            .into_iter()
            .map(|pair| pair.split_once('=').unwrap().0.to_owned());
        let cleared = credential_vars_for_names(names);
        for key in [
            "DOCKER_AUTH_CONFIG",
            "SSH_AUTH_SOCK",
            "GH_CONFIG_DIR",
            "GH_TOKEN",
            "ANTHROPIC_API_KEY",
        ] {
            assert!(cleared.iter().any(|name| name == key), "{key}");
        }
    }

    #[test]
    fn missing_binary_is_a_not_found_error_with_an_install_hint() {
        let home = tempfile::tempdir().unwrap();
        let target = Target::new(Instance::Stable, home.path(), None).unwrap();
        let error = ensure_installed(Instance::Stable, &target).unwrap_err();
        assert!(error.downcast_ref::<crate::cmd::NotFound>().is_some());
        assert!(error.to_string().contains("install the stable instance"));
    }

    #[test]
    fn child_keeps_argument_boundaries_and_exit_status() {
        let home = tempfile::tempdir().unwrap();
        let target = Target::new(Instance::Stable, home.path(), None).unwrap();
        if !crate::platform::write_instance_fixture(&target.binary).unwrap() {
            return;
        }

        let literal = "argument; $(must-not-run)";
        #[expect(
            clippy::disallowed_methods,
            reason = "subprocess regression fixture is isolated from the event loop"
        )]
        let output = target
            .command(target.binary.as_os_str(), &[OsString::from(literal)])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(19));
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            [
                home.path().to_str().unwrap(),
                target.binary.to_str().unwrap(),
                home.path().join(".config/thegn").to_str().unwrap(),
                "",
                home.path().join(".local/state").to_str().unwrap(),
                "",
                "",
                literal,
            ]
        );
    }

    fn pair(key: &str, value: &str) -> (String, String) {
        (key.to_owned(), value.to_owned())
    }

    fn value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter()
            .rev()
            .find(|(existing, _)| existing == key)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn exports_name_the_instance_and_prefer_the_daemons_own_roots() {
        let home = fixture_home();
        let target = Target::new(Instance::Dev, &home, None).unwrap();
        let own_state = home.join("own-state");
        let own_state_text = own_state.to_string_lossy().into_owned();
        let exports = exports_with(Instance::Dev, &target, &|key| {
            (key == "XDG_STATE_HOME").then(|| own_state_text.clone())
        });
        assert_eq!(value(&exports, "THEGN_INSTANCE"), Some("dev"));
        assert_eq!(
            value(&exports, "XDG_STATE_HOME"),
            Some(own_state_text.as_str())
        );
        assert_eq!(value(&exports, "THEGN_CHANNEL"), Some("dev"));
        assert!(value(&exports, "HOME").is_some());
        assert!(Path::new(value(&exports, "THEGN_BIN").unwrap()).is_absolute());
        let stable = Target::new(Instance::Stable, &home, None).unwrap();
        let stable = exports_with(Instance::Stable, &stable, &|_| None);
        assert_eq!(value(&stable, "THEGN_INSTANCE"), Some("stable"));
        assert_eq!(value(&stable, "THEGN_CHANNEL"), None);
    }

    #[test]
    fn unmanaged_exports_carry_the_process_roots_and_name_no_instance() {
        let root = fixture_home();
        let [home, state, config, app] =
            ["home", "state", "config", "app"].map(|name| root.join(name));
        let binary = root.join("target/debug/thegn");
        let exports = unmanaged_exports(
            &binary,
            Some(OsStr::new("/usr/bin")),
            [&home, &state, &config, &app],
            thegn_core::channel::Channel::Dev,
        );
        for (key, expected) in [
            ("HOME", &home),
            ("XDG_STATE_HOME", &state),
            ("THEGN_STATE_DIR", &state),
            ("THEGN_CONFIG_DIR", &config),
            ("THEGN_DIR", &app),
            ("THEGN_BIN", &binary),
        ] {
            assert_eq!(value(&exports, key), expected.to_str(), "{key}");
        }
        assert_eq!(value(&exports, "PATH"), Some("/usr/bin"));
        assert_eq!(value(&exports, "THEGN_CHANNEL"), Some("dev"));
        // A pane told that it is `dev` checks its roots against that install.
        assert_eq!(value(&exports, "THEGN_INSTANCE"), None);
    }

    #[test]
    fn launch_env_is_built_from_the_allowlist_plus_the_selected_instance_only() {
        let home = fixture_home();
        let ambient = vec![
            pair("PATH", "/usr/bin"),
            pair("RANDOM_AMBIENT", "leak"),
            pair("AWS_SECRET_ACCESS_KEY", "leak"),
            pair("THEGN_ROUTE_TOKEN", "poison"),
            pair("THEGN_CONTROL_TOKEN", "poison"),
            pair("THEGN_PROFILE", "poison"),
            pair("XDG_STATE_HOME", "/poison"),
            pair("XDG_CONFIG_HOME", "/poison"),
        ];
        for (instance, name) in [(Instance::Stable, "stable"), (Instance::Dev, "dev")] {
            let target = Target::new(instance, &home, None).unwrap();
            let exports = exports_with(instance, &target, &|_| None);
            let inherited = thegn_core::util::filter_host_env(ambient.clone(), &[]);
            let overlay = vec![
                pair("THEGN_SESSION_ID", "agent-1"),
                pair("THEGN_DIR", "/poison"),
            ];
            let (argv, env) = compose_launch(
                &["claude".to_owned(), "--print".to_owned()],
                inherited,
                &overlay,
                &exports,
                &|| None,
            );
            assert_eq!(argv, ["claude", "--print"]);
            assert_eq!(value(&env, "THEGN_INSTANCE"), Some(name));
            assert_eq!(value(&env, "THEGN_SESSION_ID"), Some("agent-1"));
            for gone in [
                "RANDOM_AMBIENT",
                "AWS_SECRET_ACCESS_KEY",
                "THEGN_ROUTE_TOKEN",
                "THEGN_CONTROL_TOKEN",
                "THEGN_PROFILE",
                "XDG_CONFIG_HOME",
            ] {
                assert_eq!(value(&env, gone), None, "{name}: {gone}");
            }
            let state = exports_with(instance, &target, &|_| None);
            assert_eq!(
                value(&env, "XDG_STATE_HOME"),
                value(&state, "XDG_STATE_HOME")
            );
            assert_eq!(value(&env, "THEGN_DIR"), value(&state, "THEGN_DIR"));
        }
    }

    #[test]
    fn remote_and_confining_launchers_get_no_instance_exports() {
        let home = fixture_home();
        let target = Target::new(Instance::Dev, &home, None).unwrap();
        let exports = exports_with(Instance::Dev, &target, &|_| None);
        for argv in [
            vec!["ssh".to_owned(), "host".to_owned()],
            vec!["bwrap".to_owned(), "--".to_owned(), "bash".to_owned()],
        ] {
            let inherited = vec![pair("THEGN_CONTROL_TOKEN", "poison")];
            let (out, env) = compose_launch(&argv, inherited, &[], &exports, &|| None);
            assert_eq!(out, argv);
            assert_eq!(value(&env, "THEGN_CONTROL_TOKEN"), None);
            assert_eq!(value(&env, "THEGN_INSTANCE"), None);
            assert_eq!(value(&env, "XDG_STATE_HOME"), None);
            assert_eq!(value(&env, thegn_core::instance::REASSERT_VAR), None);
        }
    }

    #[test]
    fn a_wrapped_shell_is_rewritten_at_the_shell_not_the_wrapper() {
        let home = fixture_home();
        let target = Target::new(Instance::Dev, &home, None).unwrap();
        let exports = exports_with(Instance::Dev, &target, &|_| None);
        let argv: Vec<String> = ["systemd-run", "--scope", "--", "bash", "-lc", "echo hi"]
            .map(str::to_owned)
            .to_vec();
        let (out, env) = compose_launch(&argv, Vec::new(), &[], &exports, &|| None);
        assert_eq!(out[..5], argv[..5]);
        assert!(out[5].starts_with("if [ -z "), "{:?}", out[5]);
        assert!(out[5].ends_with("\necho hi"), "{:?}", out[5]);
        assert!(value(&env, thegn_core::instance::REASSERT_VAR).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_real_shell_restores_dev_after_an_rc_resets_state_and_path_and_keeps_prompt_hooks() {
        let home = tempfile::tempdir().unwrap();
        let target = Target::new(
            Instance::Dev,
            home.path(),
            Some(OsStr::new("/stable/bin:/usr/bin:/bin")),
        )
        .unwrap();
        let exports = exports_with(Instance::Dev, &target, &|_| None);
        let inherited = vec![
            pair("PATH", "/stable/bin:/usr/bin:/bin"),
            pair("THEGN_CONTROL_TOKEN", "poison"),
            pair("PROMPT_COMMAND", "echo prior"),
        ];
        let argv = vec!["bash".to_owned(), "-i".to_owned()];
        let (out, env) = compose_launch(&argv, inherited, &[], &exports, &|| None);
        assert_eq!(out, argv);
        let hook = value(&env, "PROMPT_COMMAND").unwrap();
        assert!(hook.ends_with("\necho prior"), "{hook}");
        // What a home-manager style rc does, followed by the first prompt's
        // hook (twice: it must be idempotent), under `set -u`.
        let script = format!(
            "set -u; XDG_STATE_HOME='{stable}/.local/state'; PATH=/rc/bin:\"$PATH\"; \
             THEGN_ROUTE_TOKEN=stale; export XDG_STATE_HOME PATH THEGN_ROUTE_TOKEN; \
             eval \"${{THEGN_ENV_REASSERT-}}\"; eval \"${{THEGN_ENV_REASSERT-}}\"; \
             printf '%s|%s|%s|%s|%s' \"$XDG_STATE_HOME\" \"${{PATH%%:*}}\" \
             \"${{THEGN_ROUTE_TOKEN-unset}}\" \"$THEGN_INSTANCE\" \"${{THEGN_CONTROL_TOKEN-unset}}\"",
            stable = home.path().display()
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "real-shell regression fixture is isolated from the event loop"
        )]
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .env_clear()
            .envs(env)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                // `thegn` on PATH stays stable's in a dev pane (dev is reached
                // as `thegn-dev`), so the restored PATH is the inherited one.
                "{}|/stable/bin|unset|dev|unset",
                home.path().join(".thegn-devel/state").display(),
            )
        );
    }
}
