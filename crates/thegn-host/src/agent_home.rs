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
pub(crate) fn resolve_setup(home: &thegn_core::config::HomeConfig) -> Vec<String> {
    let mut cmds = home.setup.clone();
    let script = home.setup_script.trim();
    if !script.is_empty() {
        let host_path = if let Some(rest) = script.strip_prefix("~/") {
            std::env::var("HOME")
                .map(|h| format!("{h}/{rest}"))
                .unwrap_or_else(|_| script.to_string())
        } else {
            script.to_string()
        };
        let home_dir = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let canonical_home = home_dir
            .as_deref()
            .and_then(|home| home.canonicalize().ok());
        let body = select_dotfile_source(Path::new(&host_path), canonical_home.as_deref())
            .ok()
            .flatten()
            .and_then(|selected| {
                use std::io::Read;
                let mut file = selected.open().ok()?;
                let mut body = String::new();
                file.read_to_string(&mut body).ok()?;
                Some(body)
            });
        match body {
            Some(body) => cmds.push(body),
            None => cmds.push(format!("sh {}", thegn_core::util::sh_quote(script))),
        }
    }
    cmds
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
        let selected = match select_dotfile_source(&source, canonical_home.as_deref()) {
            Ok(Some(selected)) => Some(selected),
            Ok(None) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => None, // Keep selected; staging reports the read failure.
        };
        // Read through the permitted canonical root and verify the selected
        // file identity at open, including for deliberate HOME/store aliases.
        let contents = selected.and_then(|selected| {
            use std::io::Read;
            let mut file = selected.open().ok()?;
            let mut contents = String::new();
            file.read_to_string(&mut contents).ok()?;
            Some(contents)
        });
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

fn select_dotfile_source(
    source: &Path,
    canonical_home: Option<&Path>,
) -> std::io::Result<Option<crate::platform::open_beneath::SelectedRegularFile>> {
    let resolved = std::fs::canonicalize(source)?;
    if !std::fs::metadata(&resolved)?.is_file() {
        return Ok(None);
    }
    let mut roots = Vec::new();
    if let Some(home) = canonical_home {
        roots.push(home.to_path_buf());
    }
    let nix_store = Path::new("/nix/store");
    if nix_store.is_dir() {
        if let Ok(root) = nix_store.canonicalize() {
            roots.push(root);
        }
    }
    let Some(root) = roots.into_iter().find(|root| resolved.starts_with(root)) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "resolved source escapes its allowed roots",
        ));
    };
    let relative = resolved
        .strip_prefix(&root)
        .map_err(std::io::Error::other)?;
    crate::platform::open_beneath::select_regular_beneath(&root, relative).map(Some)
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

    #[test]
    fn dotfile_source_selection_follows_only_allowed_aliases() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = home.path().join("actual-config");
        std::fs::write(&target, "allowed").unwrap();
        let alias = home.path().join(".zshrc");
        if !crate::platform::test_symlink_supported() {
            return;
        }
        crate::platform::test_symlink(&target, &alias).unwrap();
        let selected = match select_dotfile_source(&alias, Some(home.path())) {
            Ok(Some(selected)) => selected,
            Ok(None) => panic!("alias resolving within HOME is permitted"),
            Err(error) => panic!("could not select HOME alias: {error}"),
        };
        use std::io::Read;
        let mut contents = String::new();
        selected
            .open()
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "allowed");

        let outside_file = outside.path().join("private-config");
        std::fs::write(&outside_file, "not allowed").unwrap();
        let external_alias = home.path().join(".external");
        crate::platform::test_symlink(&outside_file, &external_alias).unwrap();
        let error = match select_dotfile_source(&external_alias, Some(home.path())) {
            Err(error) => error,
            Ok(_) => panic!("alias resolving outside HOME must be rejected"),
        };
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }
}
