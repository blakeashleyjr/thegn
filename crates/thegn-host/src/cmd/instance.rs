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

const INSTANCE_VARS: &[&str] = &[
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
    "XDG_STATE_HOME",
];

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
    let mut args = args.into_iter().skip(1);
    let Some(flag) = args.next() else {
        return Ok(None);
    };
    let instance = if flag == "--instance" {
        let value = args.next().context("--instance requires stable or dev")?;
        parse_instance(
            value
                .to_str()
                .context("--instance requires stable or dev")?,
        )?
    } else if let Some(value) = flag
        .to_str()
        .and_then(|flag| flag.strip_prefix("--instance="))
    {
        parse_instance(value)?
    } else {
        return Ok(None);
    };
    let forwarded: Vec<_> = args.collect();
    if forwarded
        .first()
        .and_then(|arg| arg.to_str())
        .is_some_and(|arg| arg == "--instance" || arg.starts_with("--instance="))
    {
        bail!("--instance may be specified only once");
    }
    Ok(Some((instance, forwarded)))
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
        Self::new(instance, &home, env::var_os("PATH").as_deref())
    }

    fn new(instance: Instance, home: &Path, path: Option<&OsStr>) -> Result<Self> {
        let dev_root = home.join(".thegn-devel");
        let bin_dir = match instance {
            Instance::Stable => home.join(".local/lib/thegn"),
            Instance::Dev => dev_root.join("bin"),
        };
        let binary = bin_dir.join(if host_os() == HostOs::Windows {
            "thegn.exe"
        } else {
            "thegn"
        });
        let path = env::join_paths(
            std::iter::once(bin_dir.clone()).chain(
                path.into_iter()
                    .flat_map(env::split_paths)
                    .filter(|dir| dir != &bin_dir),
            ),
        )
        .context("cannot prepend the instance binary directory to PATH")?;
        let mut exports = vec![
            ("HOME", home.as_os_str().to_owned()),
            ("THEGN_BIN", binary.as_os_str().to_owned()),
            ("PATH", path),
        ];
        if instance == Instance::Dev {
            exports.extend([
                ("XDG_STATE_HOME", dev_root.join("state").into_os_string()),
                ("THEGN_DIR", dev_root.join("home").into_os_string()),
                (
                    "THEGN_CONFIG_DIR",
                    home.join(".config/thegn-dev").into_os_string(),
                ),
                ("THEGN_NO_MIGRATE", OsString::from("1")),
                ("THEGN_CHANNEL", OsString::from("dev")),
            ]);
        }
        Ok(Self { binary, exports })
    }

    fn command(&self, args: Vec<OsString>) -> Command {
        let mut command = Command::new(&self.binary);
        command.args(args);
        for key in INSTANCE_VARS {
            command.env_remove(key);
        }
        for (key, _) in env::vars_os() {
            if is_secret_env_key(&key) {
                command.env_remove(key);
            }
        }
        command.envs(self.exports.iter().map(|(key, value)| (*key, value)));
        command
    }
}

pub fn exec(instance: Instance, args: Vec<OsString>) -> Result<()> {
    let target = Target::resolve(instance)?;
    ensure_installed(instance, &target)?;
    crate::platform::exec_command(target.command(args), 1)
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
                let value = if key.to_ascii_uppercase().contains("TOKEN")
                    || key.to_ascii_uppercase().contains("KEY")
                {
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
    names.extend(env::vars_os().filter_map(|(key, _)| {
        let name = key.to_string_lossy();
        (is_secret_env_key(&key)
            && name.bytes().enumerate().all(|(index, byte)| {
                byte == b'_'
                    || byte.is_ascii_alphanumeric() && (index > 0 || !byte.is_ascii_digit())
            }))
        .then(|| name.into_owned())
    }));
    names.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_consumes_only_the_leading_option() {
        for args in [
            ["thegn", "debug", "--", "--instance", "stable"],
            ["thegn", "debug", "run", "app", "--instance=dev"],
        ] {
            assert!(take_selector(args.map(OsString::from)).unwrap().is_none());
        }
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
        let args = ["thegn", "--instance=dev", "--instance=stable"].map(OsString::from);
        assert!(take_selector(args).is_err());
    }

    #[test]
    fn instance_variable_list_covers_documented_instance_context() {
        for key in [
            "THEGN_CHANNEL",
            "THEGN_CONFIG_DIR",
            "THEGN_DIR",
            "THEGN_CONTROL_SOCKET",
            "THEGN_WORKTREE",
            "THEGN_NO_MIGRATE",
            "THEGN_BIN",
            "THEGN_DEVEL_BIN",
            "THEGN_SESSION_ID",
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
        ] {
            assert!(INSTANCE_VARS.contains(&key), "missing {key}");
        }
    }

    #[test]
    fn selected_command_uses_installation_paths_and_clears_routing_overrides() {
        let home = Path::new("account-home");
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
            let target = Target::new(instance, home, None).unwrap();
            let command = target.command(args.to_vec());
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
            for (key, dev_value) in [
                ("THEGN_CONFIG_DIR", home.join(".config/thegn-dev")),
                ("XDG_STATE_HOME", home.join(".thegn-devel/state")),
                ("THEGN_DIR", home.join(".thegn-devel/home")),
                ("THEGN_NO_MIGRATE", PathBuf::from("1")),
                ("THEGN_CHANNEL", PathBuf::from("dev")),
            ] {
                assert_eq!(
                    vars[OsStr::new(key)].map(Path::new),
                    (instance == Instance::Dev).then_some(dev_value.as_path()),
                    "{key}"
                );
            }
            assert_eq!(vars.get(OsStr::new("THEGN_SANDBOX")), Some(&None));
            assert!(!vars.contains_key(OsStr::new("XDG_RUNTIME_DIR")));
        }
    }

    #[test]
    fn secret_values_are_removed_from_child_environments() {
        let target = Target::new(Instance::Stable, Path::new("account-home"), None).unwrap();
        let command = target.command(vec![OsString::from("true")]);
        let vars: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        for key in ["GH_TOKEN", "ANTHROPIC_API_KEY"] {
            if env::var_os(key).is_some() {
                assert_eq!(vars.get(OsStr::new(key)), Some(&None), "{key}");
            }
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

    #[cfg(unix)]
    #[test]
    fn child_keeps_argument_boundaries_and_exit_status() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let target = Target::new(Instance::Stable, home.path(), None).unwrap();
        std::fs::create_dir_all(target.binary.parent().unwrap()).unwrap();
        std::fs::write(
            &target.binary,
            b"#!/bin/sh\nprintf '%s\\n' \"$HOME\" \"$THEGN_BIN\" \"${THEGN_CONFIG_DIR-}\" \"${THEGN_CONTROL_SOCKET-}\" \"${XDG_STATE_HOME-}\" \"${THEGN_CHANNEL-}\" \"${THEGN_DIR-}\" \"$1\"\nexit 19\n",
        )
        .unwrap();
        std::fs::set_permissions(&target.binary, std::fs::Permissions::from_mode(0o700)).unwrap();

        let literal = "argument; $(must-not-run)";
        let output = target
            .command(vec![OsString::from(literal)])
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
                "",
                "",
                "",
                "",
                "",
                literal,
            ]
        );
    }
}
