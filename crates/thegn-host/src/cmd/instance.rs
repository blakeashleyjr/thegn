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
            [
                "--connect",
                "https://daemon.example.invalid",
                "api",
                "call"
            ]
            .map(OsString::from)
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
}
