//! Resolve environment values for a plugin immediately before it is started.
//!
//! Config-declared plugins may use the same typed secret references as other
//! host consumers. A plugin directory manifest cannot access the user's
//! secret broker.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use thegn_core::secretref::{BareAs, SecretRef};

use super::{LoadedPlugin, SpecProblem};

/// Host-owned location for persistent plugin state.
pub const PLUGIN_STATE_DIR_ENV: &str = "THEGN_PLUGIN_STATE_DIR";

/// Map key that marks a resolved environment as a trusted-native launch.
///
/// It contains `=`, so it can never name a real environment variable and is
/// never passed to the plugin. Its presence makes `apply_plugin_env` pass the
/// full ambient environment as `OsString` pairs, so variables whose name or
/// value is not UTF-8 (`LS_COLORS`, a Latin-1 project variable) survive.
pub(crate) const INHERIT_AMBIENT_KEY: &str = "=thegn-trusted-native-ambient";

/// Ambient names passed to plugins that are not trusted native code.
///
/// This excludes credentials, agent sockets, XDG runtime paths, thegn control
/// endpoints, and proxy settings. A trusted-native config entry receives the
/// full ambient environment at spawn time instead.
/// `LLVM_PROFILE_FILE` is a coverage-output path present only in instrumented builds, not a credential.
pub(crate) const AMBIENT_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "LC_NUMERIC",
    "LC_TIME",
    "LC_COLLATE",
    "LC_MONETARY",
    "TZ",
    "TERM",
    "TMPDIR",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "SYSTEMDRIVE",
    "LLVM_PROFILE_FILE",
];

/// Allowlisted ambient values, passed through as raw OS strings: a non-UTF-8
/// `PATH`, `HOME` or `TMPDIR` must reach the plugin rather than vanish.
pub(crate) fn ambient_allowlisted() -> Vec<(&'static str, OsString)> {
    allowlisted_from(|name| std::env::var_os(name))
}

fn allowlisted_from(
    mut lookup: impl FnMut(&str) -> Option<OsString>,
) -> Vec<(&'static str, OsString)> {
    AMBIENT_ALLOWLIST
        .iter()
        .filter_map(|name| lookup(name).map(|value| (*name, value)))
        .collect()
}

pub(crate) fn apply_plugin_env(cmd: &mut Command, env: &BTreeMap<String, String>) {
    apply_plugin_env_from(cmd, env, std::env::vars_os);
}

/// `apply_plugin_env` with the trusted-native ambient source injected.
fn apply_plugin_env_from<I>(
    cmd: &mut Command,
    env: &BTreeMap<String, String>,
    ambient: impl FnOnce() -> I,
) where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    cmd.env_clear();
    if env.contains_key(INHERIT_AMBIENT_KEY) {
        cmd.envs(ambient());
    } else {
        cmd.envs(ambient_allowlisted());
    }
    cmd.envs(
        env.iter()
            .filter(|(key, _)| key.as_str() != INHERIT_AMBIENT_KEY),
    );
}

/// Resolve the complete plugin environment beyond the fixed ambient allowlist.
/// For a trusted-native plugin the map holds the configured entries plus an
/// internal marker; the full ambient environment (including non-UTF-8
/// variables) is added when the process is spawned, and the configured entries
/// override it.
pub fn resolve_env(plugin: &LoadedPlugin) -> Result<BTreeMap<String, String>, SpecProblem> {
    resolve_env_with(plugin, crate::secret::resolve_ref)
}

/// Create and resolve the private state directory used by one plugin.
pub fn ensure_plugin_state_dir(anchor: &Path, plugin_id: &str) -> Result<PathBuf, SpecProblem> {
    let path = anchor.join("plugins").join(plugin_id);
    if plugin_id.is_empty()
        || plugin_id == "."
        || plugin_id == ".."
        || plugin_id.contains('/')
        || plugin_id.contains('\\')
    {
        return Err(private_state_refusal(plugin_id, &path, "invalid plugin id"));
    }
    std::fs::create_dir_all(anchor)
        .map_err(|error| private_state_refusal(plugin_id, &path, &error.to_string()))?;
    let relative = Path::new("plugins").join(plugin_id);
    let private = thegn_core::fsperm::ensure_private_dir_beneath(anchor, &relative)
        .map_err(|error| private_state_refusal(plugin_id, &path, &error.to_string()))?;
    Ok(private.path().to_path_buf())
}

fn private_state_refusal(plugin: &str, path: &Path, error: &str) -> SpecProblem {
    SpecProblem {
        plugin: plugin.to_string(),
        problem: format!(
            "refused: private state directory {}: {error}; plugin not started",
            path.display()
        ),
        rejection_kind: None,
    }
}

/// Resolve a plugin's launch environment and add its private persistent state directory.
pub fn resolve_launch_env(
    plugin: &LoadedPlugin,
    state_anchor: &Path,
) -> Result<BTreeMap<String, String>, SpecProblem> {
    resolve_launch_env_with(plugin, state_anchor, crate::secret::resolve_ref)
}

fn resolve_launch_env_with(
    plugin: &LoadedPlugin,
    state_anchor: &Path,
    resolve: impl FnMut(&SecretRef, &str) -> Option<String>,
) -> Result<BTreeMap<String, String>, SpecProblem> {
    let mut env = resolve_env_entries(plugin, resolve, true)?;
    let path = ensure_plugin_state_dir(state_anchor, plugin.spec.manifest.id.as_str())?;
    let path = path.to_str().ok_or_else(|| {
        private_state_refusal(
            plugin.spec.manifest.id.as_str(),
            &path,
            "path is not valid UTF-8",
        )
    })?;
    env.insert(PLUGIN_STATE_DIR_ENV.to_string(), path.to_string());
    Ok(env)
}

fn resolve_env_with(
    plugin: &LoadedPlugin,
    resolve: impl FnMut(&SecretRef, &str) -> Option<String>,
) -> Result<BTreeMap<String, String>, SpecProblem> {
    resolve_env_entries(plugin, resolve, false)
}

fn resolve_env_entries(
    plugin: &LoadedPlugin,
    mut resolve: impl FnMut(&SecretRef, &str) -> Option<String>,
    ignore_state_dir: bool,
) -> Result<BTreeMap<String, String>, SpecProblem> {
    let id = plugin.spec.manifest.id.as_str();
    let consumer = format!("plugin:{id}");
    let mut env = BTreeMap::new();
    if plugin.spec.trusted_native {
        env.insert(INHERIT_AMBIENT_KEY.to_string(), String::new());
    }
    for (key, raw) in &plugin.spec.env {
        if key == INHERIT_AMBIENT_KEY {
            return Err(SpecProblem {
                plugin: id.to_string(),
                problem: format!(
                    "refused: env key {key:?} is reserved by the host; plugin not started"
                ),
                rejection_kind: None,
            });
        }
        if ignore_state_dir && plugin.dir.is_none() && key == PLUGIN_STATE_DIR_ENV {
            continue;
        }
        let reference = SecretRef::parse(raw, BareAs::Literal);
        if reference.is_literal() {
            env.insert(key.clone(), raw.clone());
            continue;
        }
        if plugin.dir.is_some() {
            return Err(directory_refusal(id, key, &reference));
        }
        if !reference.is_configured() {
            return Err(empty_refusal(id, key, &reference));
        }
        match resolve(&reference, &consumer) {
            Some(value) => {
                env.insert(key.clone(), value);
            }
            None => return Err(unresolved_refusal(id, key, &reference)),
        }
    }
    Ok(env)
}

fn directory_refusal(plugin: &str, key: &str, reference: &SecretRef) -> SpecProblem {
    SpecProblem {
        plugin: plugin.to_string(),
        problem: format!(
            "refused: env {key}: secret reference {} in plugin.toml is not allowed; only a [[plugins]] entry in your config may use keyring:/env:/file: references. Move the env value to a [[plugins]] entry; plugin not started",
            reference.audit_name()
        ),
        rejection_kind: None,
    }
}

fn empty_refusal(plugin: &str, key: &str, reference: &SecretRef) -> SpecProblem {
    SpecProblem {
        plugin: plugin.to_string(),
        problem: format!(
            "refused: env {key}: secret reference {} has an empty name; set the variable/account/path or remove the entry; plugin not started",
            reference.audit_name()
        ),
        rejection_kind: None,
    }
}

fn unresolved_refusal(plugin: &str, key: &str, reference: &SecretRef) -> SpecProblem {
    SpecProblem {
        plugin: plugin.to_string(),
        problem: format!(
            "refused: env {key}: secret reference {} did not resolve (missing, empty, or keyring unavailable); plugin not started",
            reference.audit_name()
        ),
        rejection_kind: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::plugin_api::PluginSpec;

    fn make_plugin(env: &[(&str, &str)], dir: Option<std::path::PathBuf>) -> LoadedPlugin {
        let mut spec: PluginSpec = toml::from_str(include_str!(
            "../../../../examples/plugins/hello/plugin.toml"
        ))
        .unwrap();
        spec.env = env
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        LoadedPlugin {
            spec,
            dir,
            trusted_native_ignored: false,
        }
    }

    #[test]
    fn literals_are_passed_verbatim_and_refs_use_the_plugin_consumer() {
        let plugin = make_plugin(
            &[
                ("RUST_LOG", "info"),
                ("EMPTY", ""),
                ("SPACED", "  spaced  "),
                ("X", "env:FOO"),
            ],
            None,
        );
        let mut seen = None;
        let resolved = resolve_env_with(&plugin, |reference, consumer| {
            seen = Some((reference.audit_name(), consumer.to_string()));
            Some("resolved-value".into())
        })
        .unwrap();
        assert_eq!(resolved["RUST_LOG"], "info");
        assert_eq!(resolved["EMPTY"], "");
        assert_eq!(resolved["SPACED"], "  spaced  ");
        assert_eq!(resolved["X"], "resolved-value");
        assert_eq!(seen, Some(("env:FOO".into(), "plugin:hello".into())));
    }

    #[test]
    fn failed_and_empty_references_refuse_without_disclosing_values() {
        let sentinel = "PLAINTEXT-SENTINEL";
        let plugin = make_plugin(&[("API_TOKEN", "env:FOO"), ("OTHER", sentinel)], None);
        let result = resolve_env_with(&plugin, |_, _| None);
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("unresolved reference was accepted"),
        };
        assert_eq!(error.plugin, "hello");
        assert!(error.problem.contains("API_TOKEN"));
        assert!(error.problem.contains("env:FOO"));
        assert!(!error.problem.contains(sentinel));

        let empty = make_plugin(&[("API_TOKEN", "env:")], None);
        let mut called = false;
        let empty_result = resolve_env_with(&empty, |_, _| {
            called = true;
            Some("unexpected".into())
        });
        assert!(!called);
        let Err(empty_problem) = empty_result else {
            panic!("empty reference operand was accepted")
        };
        assert!(empty_problem.problem.contains("API_TOKEN"));
        assert!(empty_problem.problem.contains("env:"));
        assert!(empty_problem.problem.contains("empty"));
    }

    #[test]
    fn directory_manifest_references_refuse_without_calling_resolver() {
        let plugin = make_plugin(&[("TOKEN", "keyring:work")], Some("plugin-dir".into()));
        let mut called = false;
        let result = resolve_env_with(&plugin, |_, _| {
            called = true;
            Some("unexpected".into())
        });
        assert!(result.is_err());
        assert!(!called);
        let Err(problem) = result else {
            unreachable!("directory manifest reference must be refused")
        };
        assert_eq!(problem.plugin, "hello");
        assert!(problem.problem.contains("TOKEN"));
        assert!(problem.problem.contains("keyring:work"));
        assert!(problem.problem.contains("plugin.toml"));
        assert!(problem.problem.contains("[[plugins]]"));
    }

    #[test]
    fn real_resolver_reads_environment_and_keyring_fails_closed() {
        let _env = thegn_core::testenv::EnvGuard::set(&[("THEGN_B42_PLUGIN_ENV_FIXTURE", "v1")]);
        let plugin = make_plugin(&[("TOKEN", "env:THEGN_B42_PLUGIN_ENV_FIXTURE")], None);
        assert_eq!(resolve_env(&plugin).unwrap()["TOKEN"], "v1");

        let keyring = make_plugin(&[("TOKEN", "keyring:thegn-b42-no-resolver")], None);
        assert!(resolve_env(&keyring).is_err());
    }

    fn applied_env(cmd: &Command) -> BTreeMap<OsString, Option<OsString>> {
        cmd.get_envs()
            .map(|(key, value)| (key.to_os_string(), value.map(std::ffi::OsStr::to_os_string)))
            .collect()
    }

    #[test]
    fn trusted_native_plugin_inherits_the_ambient_environment() {
        let _env = thegn_core::testenv::EnvGuard::set(&[
            ("THEGN_B53_PLUGIN_SECRET", "ambient"),
            ("THEGN_B53_PLUGIN_OVERRIDE", "ambient"),
        ]);
        let mut plugin = make_plugin(&[("THEGN_B53_PLUGIN_OVERRIDE", "configured")], None);
        plugin.spec.trusted_native = true;

        let resolved = resolve_env(&plugin).unwrap();
        assert_eq!(resolved["THEGN_B53_PLUGIN_OVERRIDE"], "configured");
        let mut cmd = Command::new("true");
        apply_plugin_env(&mut cmd, &resolved);
        let applied = applied_env(&cmd);
        assert_eq!(
            applied[&OsString::from("THEGN_B53_PLUGIN_SECRET")],
            Some("ambient".into())
        );
        assert_eq!(
            applied[&OsString::from("THEGN_B53_PLUGIN_OVERRIDE")],
            Some("configured".into())
        );
        assert!(!applied.contains_key(&OsString::from(INHERIT_AMBIENT_KEY)));
    }

    /// THE-3329: a trusted-native launch used to snapshot the ambient
    /// environment into `String` pairs, silently dropping every variable whose
    /// name or value is not UTF-8.
    #[test]
    fn trusted_native_launch_keeps_non_utf8_ambient_variables() {
        let non_utf8 = crate::plugin::platform::non_utf8_path_for_test(Path::new("/tmp"))
            .and_then(|path| path.file_name().map(OsString::from));
        let Some(non_utf8) = non_utf8 else {
            return;
        };
        let latin1_value = non_utf8.clone();
        let latin1_key = non_utf8;
        let ambient = vec![
            (OsString::from("LS_COLORS"), latin1_value.clone()),
            (latin1_key.clone(), OsString::from("v")),
            (OsString::from("CONFIGURED"), OsString::from("ambient")),
        ];
        let mut plugin = make_plugin(&[("CONFIGURED", "configured")], None);
        plugin.spec.trusted_native = true;
        let resolved = resolve_env_with(&plugin, |_, _| None).unwrap();

        let mut cmd = Command::new("true");
        apply_plugin_env_from(&mut cmd, &resolved, || ambient);
        let applied = applied_env(&cmd);

        assert_eq!(applied[&OsString::from("LS_COLORS")], Some(latin1_value));
        assert_eq!(applied[&latin1_key], Some(OsString::from("v")));
        assert_eq!(
            applied[&OsString::from("CONFIGURED")],
            Some(OsString::from("configured"))
        );
        assert!(!applied.contains_key(&OsString::from(INHERIT_AMBIENT_KEY)));
    }

    #[test]
    fn directory_manifest_cannot_opt_into_ambient_environment() {
        let mut plugin = make_plugin(&[(INHERIT_AMBIENT_KEY, "")], Some(PathBuf::from("plugin")));
        plugin.spec.trusted_native = false;
        let result = resolve_env_with(&plugin, |_, _| None);
        assert!(result.is_err());
    }

    #[test]
    fn untrusted_launch_ignores_the_full_ambient_source() {
        let plugin = make_plugin(&[("PLUGIN_SETTING", "configured")], None);
        let resolved = resolve_env_with(&plugin, |_, _| None).unwrap();
        let mut cmd = Command::new("true");
        apply_plugin_env_from(&mut cmd, &resolved, || {
            vec![(
                OsString::from("THEGN_B53_PLUGIN_SECRET"),
                OsString::from("x"),
            )]
        });
        let applied = applied_env(&cmd);
        assert!(!applied.contains_key(&OsString::from("THEGN_B53_PLUGIN_SECRET")));
        assert_eq!(
            applied[&OsString::from("PLUGIN_SETTING")],
            Some(OsString::from("configured"))
        );
    }

    #[test]
    fn untrusted_plugin_map_carries_only_configured_entries() {
        let _env = thegn_core::testenv::EnvGuard::set(&[("THEGN_B53_PLUGIN_SECRET", "ambient")]);
        let plugin = make_plugin(&[("PLUGIN_SETTING", "configured")], None);

        let resolved = resolve_env(&plugin).unwrap();
        assert_eq!(
            resolved,
            BTreeMap::from([("PLUGIN_SETTING".into(), "configured".into())])
        );
        assert!(!resolved.contains_key("THEGN_B53_PLUGIN_SECRET"));
    }

    #[test]
    fn non_utf8_allowlisted_values_pass_through_and_others_stay_out() {
        let Some(home) = crate::plugin::platform::non_utf8_path_for_test(std::path::Path::new(
            "/home/example-host",
        )) else {
            return;
        };
        let home = home.into_os_string();
        let passed = allowlisted_from(|name| match name {
            "HOME" => Some(home.clone()),
            "PATH" => Some(OsString::from("/usr/bin")),
            "SSH_AUTH_SOCK" => Some(OsString::from("/tmp/agent.sock")),
            _ => None,
        });
        assert_eq!(
            passed,
            vec![("PATH", OsString::from("/usr/bin")), ("HOME", home)]
        );
    }

    #[test]
    fn state_dir_is_private_and_per_plugin() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path().join("state");

        let alpha = ensure_plugin_state_dir(&anchor, "alpha").unwrap();
        let beta = ensure_plugin_state_dir(&anchor, "beta").unwrap();
        let alpha_again = ensure_plugin_state_dir(&anchor, "alpha").unwrap();

        assert_eq!(alpha, anchor.join("plugins/alpha"));
        assert_eq!(beta, anchor.join("plugins/beta"));
        assert_ne!(alpha, beta);
        assert!(alpha.is_dir());
        assert!(beta.is_dir());
        assert_eq!(alpha_again, alpha);
    }

    #[test]
    fn state_dir_refuses_dot_ids_without_touching_the_filesystem() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path().join("state");

        for id in ["", ".", ".."] {
            let Err(problem) = ensure_plugin_state_dir(&anchor, id) else {
                panic!("invalid plugin id {id:?} was accepted")
            };
            assert!(problem.problem.contains("private state directory"));
            assert_eq!(problem.plugin, id);
            assert!(!anchor.exists());
        }
    }

    #[test]
    fn state_dir_refuses_a_symlinked_leaf() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path().join("state");
        let plugins = anchor.join("plugins");
        let other_dir = tmp.path().join("other");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::create_dir(&other_dir).unwrap();
        let link = plugins.join("gamma");
        if let Err(error) = thegn_core::fsperm::create_symlink(&other_dir, &link, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create symlink fixture: {error}");
        }

        let Err(problem) = ensure_plugin_state_dir(&anchor, "gamma") else {
            panic!("symlinked plugin state directory was accepted")
        };

        assert!(problem.problem.contains("private state directory"));
        assert!(std::fs::read_dir(&other_dir).unwrap().next().is_none());
    }

    #[test]
    fn launch_env_sets_the_state_dir_and_overrides_a_configured_value() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path().join("state");
        let plugin = make_plugin(
            &[
                (PLUGIN_STATE_DIR_ENV, "/elsewhere"),
                ("PLUGIN_SETTING", "configured"),
            ],
            None,
        );

        let resolved = resolve_launch_env(&plugin, &anchor).unwrap();

        assert_eq!(resolved["PLUGIN_SETTING"], "configured");
        assert_eq!(
            resolved[PLUGIN_STATE_DIR_ENV],
            anchor.join("plugins/hello").to_str().unwrap()
        );
    }

    #[test]
    fn launch_env_ignores_configured_state_dir_secret_reference() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path().join("state");
        let plugin = make_plugin(&[(PLUGIN_STATE_DIR_ENV, "env:UNSET")], None);
        let mut called = false;
        let resolved = resolve_launch_env_with(&plugin, &anchor, |_, _| {
            called = true;
            None
        })
        .unwrap();
        assert!(!called);
        assert_eq!(
            resolved[PLUGIN_STATE_DIR_ENV],
            anchor.join("plugins/hello").to_str().unwrap()
        );
    }

    #[test]
    fn launch_env_refuses_directory_manifest_state_dir_reference() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path().join("state");
        let plugin = make_plugin(
            &[(PLUGIN_STATE_DIR_ENV, "keyring:work")],
            Some("plugin-dir".into()),
        );
        let mut called = false;
        let result = resolve_launch_env_with(&plugin, &anchor, |_, _| {
            called = true;
            Some("unexpected".into())
        });
        assert!(!called);
        let Err(problem) = result else {
            panic!("directory manifest state-dir reference was accepted")
        };
        assert!(problem.problem.contains(PLUGIN_STATE_DIR_ENV));
        assert!(problem.problem.contains("plugin.toml"));
        assert!(problem.problem.contains("[[plugins]]"));
    }
}
