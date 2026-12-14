//! Personal home-config resolution for sandbox provisioning: which setup
//! commands and dotfiles ride into a fresh env (`[sandbox.home]`). Extracted
//! from `agent.rs` (kept flat); re-exported from
//! `crate::agent` so call sites are unchanged.

use std::path::Path;

use crate::agent::default_dotfiles;

/// The final personal setup commands: the inline `[sandbox.home] setup` list,
/// then `setup_script` resolved — if it names an existing HOST file, its contents
/// are inlined (so no upload is needed); otherwise it's treated as an in-sandbox
/// path and run with `sh`. Bring-your-own escape hatch (agent CLIs, internal
/// tooling, anything not a package).
///
/// Only a host path that does not exist falls back to the in-sandbox `sh`
/// form. A host file that exists but cannot be read (permissions, a
/// directory, non-UTF-8 contents) is an `Err` naming the path, so a broken
/// host script is reported instead of silently running something else in
/// the sandbox. `~` and `~/…` expand against the host `$HOME`.
pub(crate) fn resolve_setup(home: &thegn_core::config::HomeConfig) -> anyhow::Result<Vec<String>> {
    let host_home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    resolve_setup_with_home(home, host_home.as_deref().and_then(|path| path.to_str()))
}

fn resolve_setup_with_home(
    home: &thegn_core::config::HomeConfig,
    host_home: Option<&str>,
) -> anyhow::Result<Vec<String>> {
    let mut cmds = home.setup.clone();
    let script = home.setup_script.trim();
    if !script.is_empty() {
        let host_path = match (script, host_home) {
            ("~", Some(h)) => h.to_string(),
            (_, Some(h)) if script.starts_with("~/") => {
                format!("{}/{}", h.trim_end_matches('/'), &script[2..])
            }
            _ => script.to_string(),
        };
        match std::fs::read_to_string(&host_path) {
            Ok(body) => cmds.push(body),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                cmds.push(format!("sh {}", thegn_core::util::sh_quote(script)));
            }
            Err(error) => anyhow::bail!(
                "[sandbox.home] setup_script {script:?}: host file {host_path:?} exists but \
                 cannot be read: {error}"
            ),
        }
    }
    Ok(cmds)
}

/// Resolve which host dotfiles to upload under the env's `ShellStrategy`, and
/// (for host-parity) the host `/nix/store` roots they reference.
///
/// - `Clean`: upload nothing (the plan drops the dotfiles step too).
/// - `Portable`/`ToolParity` with `portable_dotfiles_only` (the default): read each
///   candidate on the host and **skip** any that hard-codes absent store paths,
///   warning which file + why. Portable files (`.gitconfig`, …) still upload.
/// - `HostParity`: upload everything unfiltered and collect the store roots so the
///   provisioner can reproduce their closure before the upload.
///
/// `home_dir` is the host `$HOME` (a param so it's unit-testable with a fixture).
pub(crate) fn resolve_personal_dotfiles(
    home_dir: &Path,
    home: &thegn_core::config::HomeConfig,
    env_name: &str,
) -> (Vec<String>, Vec<String>) {
    use thegn_core::config::ShellStrategy;
    use thegn_core::envplan::{PitfallKind, scan_dotfile, store_roots_in};

    let candidates = if home.dotfiles.is_empty() {
        default_dotfiles()
    } else {
        home.dotfiles.clone()
    };
    let mut dotfiles = Vec::new();
    let mut roots: Vec<String> = Vec::new();
    let canonical_home = match home_dir.canonicalize() {
        Ok(home) => Some(home),
        Err(error) => {
            tracing::debug!(
                target: "thegn::host",
                home = %home_dir.display(),
                %error,
                "cannot canonicalize host home while resolving dotfiles"
            );
            None
        }
    };
    for name in candidates {
        if !is_safe_dotfile_name(&name) {
            thegn_core::msg::warn(&format!(
                "[sandbox.home] skipping unsafe dotfile path {name:?}"
            ));
            continue;
        }
        let source = home_dir.join(&name);
        // Dotfiles may intentionally link into a package store (for example
        // home-manager); follow the link explicitly and select only files.
        let source_allowed = match std::fs::canonicalize(&source) {
            Ok(resolved) if std::fs::metadata(&resolved).is_ok_and(|md| md.is_file()) => {
                dotfile_source_allowed(&resolved, canonical_home.as_deref())
            }
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => false, // Keep selected; staging reports the read failure.
        };
        // Do not read through a symlink outside HOME or the Nix store while
        // scanning for portability pitfalls. Staging reports the unsafe source.
        let contents = source_allowed
            .then(|| std::fs::read_to_string(&source).ok())
            .flatten();
        match home.strategy {
            ShellStrategy::Clean => {} // nothing personal under clean
            ShellStrategy::HostParity => {
                if let Some(c) = &contents {
                    for r in store_roots_in(c) {
                        if !roots.contains(&r) {
                            roots.push(r);
                        }
                    }
                }
                dotfiles.push(name);
            }
            ShellStrategy::Portable | ShellStrategy::ToolParity => {
                if home.portable_dotfiles_only
                    && let Some(c) = &contents
                {
                    let absent: Vec<String> = scan_dotfile(&name, c, &home.tools)
                        .into_iter()
                        .filter(|p| p.kind == PitfallKind::AbsentStorePath)
                        .map(|p| p.detail)
                        .collect();
                    if !absent.is_empty() {
                        thegn_core::msg::warn(&format!(
                            "[sandbox.home] {name} references {} path(s) absent in env {env_name:?} \
                             (e.g. {}); skipping its upload (strategy=portable). Set \
                             strategy=\"host-parity\" to reproduce the closure, or make the rc \
                             portable (init tools by command name).",
                            absent.len(),
                            absent[0],
                        ));
                        continue;
                    }
                }
                dotfiles.push(name);
            }
        }
    }
    (dotfiles, roots)
}

fn dotfile_source_allowed(resolved: &Path, canonical_home: Option<&Path>) -> bool {
    canonical_home.is_some_and(|home| resolved.starts_with(home))
        || resolved.starts_with("/nix/store")
}

/// Dotfile configuration names represent one item directly under HOME, never
/// a path expression. Reject separators and control characters before any
/// filesystem join so configuration cannot escape the selected home.
fn is_safe_dotfile_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.chars().any(char::is_control)
        && Path::new(name).components().count() == 1
        && Path::new(name)
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_dotfiles_must_be_single_safe_components() {
        use thegn_core::config::{HomeConfig, ShellStrategy};

        let home_dir = tempfile::tempdir().unwrap();
        std::fs::write(home_dir.path().join(".gitconfig"), "[user]\n").unwrap();
        let store_file = home_dir.path().join("store-file");
        std::fs::write(
            &store_file,
            "source /nix/store/abc123-zsh-syntax/share/x.zsh\n",
        )
        .unwrap();
        let linked_dir = home_dir.path().join("linked-dir-target");
        std::fs::create_dir(&linked_dir).unwrap();
        let mut has_file_link = false;
        let mut has_dir_link = false;
        if crate::platform::test_symlink_supported() {
            crate::platform::test_symlink(&store_file, &home_dir.path().join(".zshrc")).unwrap();
            crate::platform::test_symlink(&linked_dir, &home_dir.path().join("linked-dir"))
                .unwrap();
            has_file_link = true;
            has_dir_link = true;
        }
        let config = HomeConfig {
            strategy: ShellStrategy::HostParity,
            dotfiles: vec![
                ".gitconfig".into(),
                "../outside".into(),
                "/tmp/absolute".into(),
                "nested/.zshrc".into(),
                "..".into(),
                "bad\nname".into(),
                "nested\\file".into(),
                ".zshrc".into(),
                "linked-dir".into(),
            ],
            ..HomeConfig::default()
        };

        let (files, roots) = resolve_personal_dotfiles(home_dir.path(), &config, "test");
        let mut expected = vec![".gitconfig"];
        if has_file_link {
            expected.push(".zshrc");
        }
        assert_eq!(files, expected);
        if has_dir_link {
            assert!(!files.iter().any(|name| name == "linked-dir"));
        }
        if has_file_link {
            assert!(roots.contains(&"/nix/store/abc123-zsh-syntax".to_string()));
        } else {
            assert!(roots.is_empty());
        }
    }

    fn setup_config(script: &str) -> thegn_core::config::HomeConfig {
        thegn_core::config::HomeConfig {
            setup: vec!["echo inline".into()],
            setup_script: script.into(),
            ..thegn_core::config::HomeConfig::default()
        }
    }

    #[test]
    fn setup_script_inlines_host_file_and_falls_back_only_when_missing() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("setup.sh"), "echo host\n").unwrap();
        let home_str = home.path().to_str().unwrap();

        let cmds = resolve_setup_with_home(&setup_config("~/setup.sh"), Some(home_str)).unwrap();
        assert_eq!(cmds, vec!["echo inline".to_string(), "echo host\n".into()]);

        let cmds =
            resolve_setup_with_home(&setup_config("/opt/in-sandbox.sh"), Some(home_str)).unwrap();
        assert_eq!(cmds[1], "sh /opt/in-sandbox.sh");
    }

    #[test]
    fn setup_script_that_exists_but_is_unreadable_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        let script = home.path().join("setup.sh");
        std::fs::write(&script, [0xff_u8, 0xfe, 0x00, b'\n']).unwrap();
        let home_str = home.path().to_str().unwrap();

        let error = resolve_setup_with_home(&setup_config("~/setup.sh"), Some(home_str))
            .expect_err("a non-UTF-8 host script must not fall back to `sh <path>`");
        assert!(error.to_string().contains("setup.sh"), "{error}");
    }

    #[test]
    fn sandbox_only_setup_path_survives_host_file_in_intermediate_component() {
        let root = tempfile::tempdir().unwrap();
        let component = root.path().join("tool");
        std::fs::write(&component, "host file").unwrap();
        let script = format!("{}/tool/setup.sh", root.path().display());
        let cmds = resolve_setup_with_home(&setup_config(&script), None).unwrap();
        assert_eq!(cmds[1], format!("sh {}", thegn_core::util::sh_quote(&script)));
    }

    #[test]
    fn bare_tilde_setup_script_expands_to_host_home() {
        let home = tempfile::tempdir().unwrap();
        let home_str = home.path().to_str().unwrap();

        // `~` names the host HOME (a directory): reading it fails, which is
        // reported rather than shipped as `sh '~'` into the sandbox.
        let error = resolve_setup_with_home(&setup_config("~"), Some(home_str))
            .expect_err("bare ~ must resolve against the host HOME");
        assert!(error.to_string().contains(home_str), "{error}");
    }

    #[test]
    fn dotfile_source_policy_allows_home_and_nix_store_but_rejects_other_roots() {
        let home = Path::new("/home/test");
        assert!(dotfile_source_allowed(
            Path::new("/home/test/.zshrc"),
            Some(home)
        ));
        assert!(dotfile_source_allowed(
            Path::new("/nix/store/hash-package/share/zshrc"),
            Some(home)
        ));
        assert!(!dotfile_source_allowed(
            Path::new("/etc/passwd"),
            Some(home)
        ));
        assert!(!dotfile_source_allowed(Path::new("/tmp/outside"), None));
    }
}
