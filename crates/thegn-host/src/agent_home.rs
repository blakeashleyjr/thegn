//! Personal home-config resolution for sandbox provisioning: which setup
//! commands and dotfiles ride into a fresh env (`[sandbox.home]`). Extracted
//! from `agent.rs` (kept flat); re-exported from
//! `crate::agent` so call sites are unchanged.

use std::path::Path;
use std::{io, path::PathBuf};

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
        match std::fs::read_to_string(&host_path) {
            Ok(body) => cmds.push(body),
            Err(_) => cmds.push(format!("sh {}", thegn_core::util::sh_quote(script))),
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
    for name in candidates {
        if !is_safe_dotfile_name(&name) {
            thegn_core::msg::warn(&format!(
                "[sandbox.home] skipping unsafe dotfile path {name:?}"
            ));
            continue;
        }
        let source = match resolve_dotfile_source(home_dir, &name) {
            Ok(Some(source)) => source,
            Ok(None) => continue,
            Err(error) => {
                warn_dotfile_source(&name, &error);
                continue;
            }
        };
        // Read through a handle opened beneath the canonical allowed root. The
        // same bytes drive portability scanning; path replacement cannot
        // redirect either operation after resolution.
        let contents = match read_dotfile_source(&source) {
            Ok(contents) => contents,
            Err(error) => {
                warn_dotfile_source(&name, &error);
                continue;
            }
        };
        let text = match std::str::from_utf8(&contents) {
            Ok(text) => Some(text),
            Err(_) => None,
        };
        match home.strategy {
            ShellStrategy::Clean => {} // nothing personal under clean
            ShellStrategy::HostParity => {
                if let Some(c) = text {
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
                    && let Some(c) = text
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

/// A validated, canonical target path relative to its allowed root.
struct DotfileSource {
    root: PathBuf,
    relative: PathBuf,
}

/// Resolve a dotfile name to an allowed root and relative path. Missing entries
/// are ordinary; other resolution errors are returned for best-effort warnings.
fn resolve_dotfile_source(home_dir: &Path, name: &str) -> io::Result<Option<DotfileSource>> {
    if !is_safe_dotfile_name(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe dotfile name",
        ));
    }
    let src = home_dir.join(name);
    let resolved = match std::fs::canonicalize(&src) {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let canonical_home = home_dir.canonicalize()?;
    if !dotfile_source_allowed(&resolved, Some(&canonical_home)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "dotfile resolves outside the home directory and Nix store",
        ));
    }
    let (root, relative) = if let Ok(relative) = resolved.strip_prefix(&canonical_home) {
        (canonical_home, relative.to_path_buf())
    } else {
        let nix_store = Path::new("/nix/store").canonicalize()?;
        let Some(relative) = resolved.strip_prefix(&nix_store).ok() else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "dotfile resolves outside the home directory and Nix store",
            ));
        };
        (nix_store, relative.to_path_buf())
    };
    Ok(Some(DotfileSource { root, relative }))
}

/// Read a validated dotfile through a regular-file handle anchored beneath the
/// allowed root, so a replaced path cannot redirect the read after validation.
fn read_dotfile_source(source: &DotfileSource) -> io::Result<Vec<u8>> {
    use std::io::Read;

    let mut file = crate::platform::open_beneath::open_regular_beneath(
        &source.root,
        &source.relative,
    )?;
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)?;
    Ok(contents)
}

pub(crate) fn load_dotfile(home_dir: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
    let Some(source) = resolve_dotfile_source(home_dir, name)? else {
        return Ok(None);
    };
    read_dotfile_source(&source).map(Some)
}

pub(crate) fn warn_dotfile_source(name: &str, error: &io::Error) {
    thegn_core::msg::warn(&format!(
        "[sandbox.home] skipping dotfile {name:?}: source could not be read ({error})"
    ));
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
    fn dotfile_upload_refuses_symlink_escaping_home() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let home_dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, "hunter2").unwrap();
        crate::platform::test_symlink(&secret, &home_dir.path().join(".gitconfig")).unwrap();
        std::fs::write(home_dir.path().join(".vimrc"), "set nu\n").unwrap();

        assert!(resolve_dotfile_source(home_dir.path(), ".gitconfig").is_err());
        assert_eq!(
            load_dotfile(home_dir.path(), ".vimrc").unwrap(),
            Some(b"set nu\n".to_vec())
        );
        assert!(resolve_dotfile_source(home_dir.path(), "../x").is_err());
        assert_eq!(load_dotfile(home_dir.path(), ".absent").unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn dotfile_read_does_not_follow_entry_replaced_after_resolution() {
        use std::os::unix::fs::symlink;

        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let entry = home.path().join(".gitconfig");
        let original = home.path().join("original");
        let secret = outside.path().join("secret");
        std::fs::write(&original, "safe bytes").unwrap();
        std::fs::write(&secret, "outside secret").unwrap();
        std::fs::rename(&original, &entry).unwrap();

        let source = resolve_dotfile_source(home.path(), ".gitconfig")
            .unwrap()
            .unwrap();
        std::fs::remove_file(&entry).unwrap();
        symlink(&secret, &entry).unwrap();

        assert!(read_dotfile_source(&source).is_err());
        assert!(load_dotfile(home.path(), ".gitconfig").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn dotfile_resolution_distinguishes_absence_from_symlink_loop() {
        use std::os::unix::fs::symlink;

        let home = tempfile::tempdir().unwrap();
        assert_eq!(load_dotfile(home.path(), ".absent").unwrap(), None);
        symlink(".loop", home.path().join(".loop")).unwrap();
        assert!(load_dotfile(home.path(), ".loop").is_err());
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
