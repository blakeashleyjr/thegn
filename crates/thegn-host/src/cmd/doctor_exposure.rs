use std::path::{Path, PathBuf};

use thegn_core::config::Config;
use thegn_core::outln;

pub(crate) struct ExposureInput<'a> {
    pub runtime_dir: Option<&'a Path>,
    pub home: &'a Path,
    pub mounts: &'a [(String, String)],
}

fn mount_host(spec: &str, home: &Path) -> PathBuf {
    let host = spec.split(':').next().unwrap_or(spec);
    if home.as_os_str().is_empty() {
        return PathBuf::from(host);
    }
    // Same expansion as the sandbox mount parser: only `~` and `~/...`;
    // `~user/...` stays literal.
    PathBuf::from(thegn_core::util::expand_tilde_in(host, home))
}

fn covers_login_runtime_dir(path: &Path) -> bool {
    Path::new("/run/user").starts_with(path) || path.starts_with("/run/user")
}

fn real_path(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// The sandbox binds the host path as the kernel resolves it, so a symlinked
/// host (`/var/run` → `/run`) exposes whatever it points at: check the
/// resolved path too. Lazy: a mount is only resolved on disk when the
/// iterator reaches it.
fn covers_mounts<'a>(
    input: &ExposureInput<'a>,
    mut resolve: impl FnMut(&Path) -> Option<PathBuf>,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    let (mounts, home) = (input.mounts, input.home);
    mounts.iter().filter_map(move |(table, spec)| {
        let host = mount_host(spec, home);
        // The sandbox parser rejects relative hosts, so they expose nothing.
        if !host.is_absolute() {
            return None;
        }
        let covers = covers_login_runtime_dir(&host)
            || resolve(&host).is_some_and(|real| covers_login_runtime_dir(&real));
        covers.then_some((table.as_str(), spec.as_str()))
    })
}

pub(crate) fn warnings(input: &ExposureInput<'_>) -> Vec<String> {
    // Only the first covering mount is named: stop resolving there.
    warnings_given(input, || covers_mounts(input, real_path).next())
}

/// [`warnings`] over an already known first covering mount. `cover` is only
/// called when the runtime dir is overridden.
fn warnings_given<'a>(
    input: &ExposureInput<'a>,
    cover: impl FnOnce() -> Option<(&'a str, &'a str)>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(runtime_dir) = input.runtime_dir
        && !runtime_dir.starts_with("/run/user/")
        && let Some((table, spec)) = cover()
    {
        warnings.push(format!(
            "sandboxes mask the bus, systemd, podman and thegn control sockets only under XDG_RUNTIME_DIR={}; mount {}:{} exposes the login runtime dir unmasked (start this instance without overriding XDG_RUNTIME_DIR)",
            thegn_core::terminal_text::display_text(&runtime_dir.display().to_string()),
            thegn_core::terminal_text::display_text(table),
            thegn_core::terminal_text::display_text(spec),
        ));
    }
    if let Some(runtime_dir) = input.runtime_dir
        && !input.home.as_os_str().is_empty()
        && runtime_dir.starts_with(input.home)
    {
        warnings.push(format!(
            "this daemon's control socket lives under $HOME ({}); sandboxes of other instances that bind $HOME can reach it",
            thegn_core::terminal_text::display_text(&runtime_dir.display().to_string()),
        ));
    }
    warnings
}

fn configured_mounts(cfg: &Config) -> Vec<(String, String)> {
    let mut mounts = cfg
        .sandbox
        .mounts
        .iter()
        .cloned()
        .map(|mount| ("sandbox".to_string(), mount))
        .collect::<Vec<_>>();
    for (name, env) in &cfg.env {
        if let Some(env_mounts) = &env.sandbox.mounts {
            mounts.extend(
                env_mounts
                    .iter()
                    .cloned()
                    .map(|mount| (format!("env.{name}"), mount)),
            );
        }
    }
    mounts
}

fn canonicalize_best_effort(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or(path)
}

fn config_input(cfg: &Config) -> (Option<PathBuf>, PathBuf, Vec<(String, String)>) {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let home = canonicalize_best_effort(
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default(),
    );
    let runtime_dir = runtime_dir.map(canonicalize_best_effort);
    let mounts = configured_mounts(cfg);
    (runtime_dir, home, mounts)
}

fn json_for<'a>(
    input: &ExposureInput<'a>,
    resolve: impl FnMut(&Path) -> Option<PathBuf>,
) -> serde_json::Value {
    let runtime_dir_text = input.runtime_dir.map(|path| path.display().to_string());
    // Resolved once: the warning names the first of these same mounts.
    let covering = covers_mounts(input, resolve).collect::<Vec<_>>();
    let warnings = warnings_given(input, || covering.first().copied());
    let run_user_mounts = covering
        .iter()
        .map(|(table, mount)| serde_json::json!({ "table": table, "mount": mount }))
        .collect::<Vec<_>>();
    serde_json::json!({
        "runtime_dir": runtime_dir_text,
        "run_user_mounts": run_user_mounts,
        "warnings": warnings,
    })
}

pub(crate) fn json(cfg: &Config) -> serde_json::Value {
    let (runtime_dir, home, mounts) = config_input(cfg);
    let input = ExposureInput {
        runtime_dir: runtime_dir.as_deref(),
        home: &home,
        mounts: &mounts,
    };
    json_for(&input, real_path)
}

pub(crate) fn report(cfg: &Config) {
    let (runtime_dir, home, mounts) = config_input(cfg);
    let input = ExposureInput {
        runtime_dir: runtime_dir.as_deref(),
        home: &home,
        mounts: &mounts,
    };
    let warnings = warnings(&input);
    if warnings.is_empty() {
        outln!("  runtime exposure  ok");
    } else {
        for warning in warnings {
            outln!("  runtime exposure  {warning}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input<'a>(
        runtime_dir: Option<&'a str>,
        home: &'a str,
        mounts: &'a [(String, String)],
    ) -> ExposureInput<'a> {
        ExposureInput {
            runtime_dir: runtime_dir.map(Path::new),
            home: Path::new(home),
            mounts,
        }
    }

    #[test]
    fn exposure_warns_when_runtime_dir_is_overridden_and_run_user_is_mounted() {
        let mounts = vec![("sandbox".into(), "/run/user:/run/user".into())];
        let warnings = warnings(&input(Some("/tmp/thegn-runtime"), "/home/me", &mounts));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("mount sandbox:/run/user:/run/user"));
    }

    #[test]
    fn exposure_warns_on_a_root_mount() {
        let mounts = vec![("sandbox".into(), "/:/host".into())];
        let warnings = warnings(&input(Some("/tmp/rt"), "/home/me", &mounts));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("mount sandbox:/:/host"));
    }

    #[test]
    fn exposure_is_quiet_on_the_login_runtime_dir() {
        let mounts = vec![("sandbox".into(), "/run:/run".into())];
        assert!(warnings(&input(Some("/run/user/1000"), "/home/me", &mounts)).is_empty());
    }

    #[test]
    fn exposure_json_scans_each_eligible_mount_once_and_lists_covering_in_order() {
        let mounts = vec![
            ("sandbox".to_string(), "/data/a:/x".to_string()),
            ("env.one".to_string(), "/data/b:/x".to_string()),
            ("sandbox".to_string(), "/data/c:/x".to_string()),
            ("env.two".to_string(), "/data/d:/x".to_string()),
            ("sandbox".to_string(), ".:/x".to_string()),
        ];
        let resolved = std::cell::RefCell::new(Vec::<PathBuf>::new());
        // `/data/b` and `/data/d` are symlinks to `/`.
        let resolve = |path: &Path| {
            resolved.borrow_mut().push(path.to_path_buf());
            Some(if path.ends_with("b") || path.ends_with("d") {
                PathBuf::from("/")
            } else {
                path.to_path_buf()
            })
        };
        let input = input(Some("/tmp/rt"), "/home/me", &mounts);
        let value = json_for(&input, resolve);
        assert_eq!(
            *resolved.borrow(),
            [
                PathBuf::from("/data/a"),
                PathBuf::from("/data/b"),
                PathBuf::from("/data/c"),
                PathBuf::from("/data/d"),
            ]
        );
        assert_eq!(
            value["run_user_mounts"],
            serde_json::json!([
                { "table": "env.one", "mount": "/data/b:/x" },
                { "table": "env.two", "mount": "/data/d:/x" },
            ])
        );
        let warnings = value["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0]
                .as_str()
                .unwrap()
                .contains("mount env.one:/data/b:/x")
        );
    }

    #[test]
    fn exposure_resolves_mounts_only_up_to_the_first_covering_one() {
        let mounts: Vec<(String, String)> = ["/data/a", "/data/b", "/data/c", "/data/d"]
            .iter()
            .map(|host| ("sandbox".to_string(), format!("{host}:/x")))
            .collect();
        let resolved = std::cell::RefCell::new(Vec::<PathBuf>::new());
        // `/data/b` and `/data/d` are symlinks to `/`.
        let resolve = |path: &Path| {
            resolved.borrow_mut().push(path.to_path_buf());
            Some(if path.ends_with("b") || path.ends_with("d") {
                PathBuf::from("/")
            } else {
                path.to_path_buf()
            })
        };
        let input = input(Some("/tmp/rt"), "/home/me", &mounts);
        let first = covers_mounts(&input, resolve).next();
        assert_eq!(first, Some(("sandbox", "/data/b:/x")));
        assert_eq!(
            *resolved.borrow(),
            [PathBuf::from("/data/a"), PathBuf::from("/data/b")]
        );
        // The login runtime dir needs no mount scan at all.
        let login = self::input(Some("/run/user/1000"), "/home/me", &mounts);
        assert!(warnings_given(&login, || panic!("mounts must not be resolved")).is_empty());
    }

    #[test]
    fn exposure_warns_when_runtime_dir_is_under_home() {
        let warnings = warnings(&input(Some("/home/me/.local/run"), "/home/me", &[]));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("$HOME (/home/me/.local/run)"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exposure_resolves_a_symlinked_mount_host() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("rootlink");
        crate::platform::symlink_dir_for_test(Path::new("/"), &link).unwrap();
        let spec = format!("{}:/host", link.display());
        let mounts = vec![("sandbox".to_string(), spec.clone())];
        let warnings = warnings(&input(Some("/tmp/rt"), "/home/me", &mounts));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(&format!("mount sandbox:{spec}")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exposure_rejects_relative_mount_and_accepts_absolute_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("runtime-link");
        crate::platform::symlink_dir_for_test(Path::new("/"), &link).unwrap();
        let mounts = vec![
            ("sandbox".into(), ".:/host".into()),
            ("env.dev".into(), format!("{}:/runtime", link.display())),
        ];
        let warnings = warnings(&input(Some("/tmp/runtime"), "/home/me", &mounts));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("mount env.dev:"));
    }

    #[test]
    fn exposure_warning_sanitizes_mount_table_spec_and_runtime_path() {
        let mounts = vec![(
            "env\nmalicious".into(),
            "/run/user:/host\u{1b}unsafe".into(),
        )];
        let warnings = warnings(&input(Some("/tmp/rt\nmalicious"), "/home/me", &mounts));
        assert_eq!(warnings.len(), 1);
        assert!(!warnings[0].contains('\n'));
        assert!(!warnings[0].contains('\u{1b}'));
        assert!(warnings[0].contains('\u{fffd}'));
    }

    #[test]
    fn exposure_expands_tilde_and_ignores_unrelated_mounts() {
        let mounts = vec![
            ("env.dev".into(), "~/run:/run".into()),
            ("sandbox".into(), "/tmp:/tmp".into()),
        ];
        let warnings = warnings(&input(Some("/tmp/runtime"), "/run/user/1000", &mounts));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("mount env.dev:~/run:/run"));
    }

    #[test]
    fn exposure_leaves_tilde_user_mounts_literal_like_the_sandbox_parser() {
        let home = Path::new("/run");
        assert_eq!(
            mount_host("~user/1000:/x", home),
            PathBuf::from("~user/1000")
        );
        assert_eq!(mount_host("~:/x", home), PathBuf::from("/run"));
        assert_eq!(mount_host("~/user:/x", home), PathBuf::from("/run/user"));
        let mounts = vec![("sandbox".into(), "~user/1000:/x".into())];
        assert!(warnings(&input(Some("/tmp/rt"), "/run", &mounts)).is_empty());
    }
}
