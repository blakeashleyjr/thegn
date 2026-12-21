//! Personal home-config resolution for sandbox provisioning: which setup
//! commands and dotfiles ride into a fresh env (`[sandbox.home]`). Extracted
//! from `agent.rs` (kept flat); re-exported from
//! `crate::agent` so call sites are unchanged.

use std::io;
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
        let canonical_home = host_home.and_then(|home| Path::new(home).canonicalize().ok());
        match read_host_setup_script(Path::new(&host_path), canonical_home.as_deref()) {
            Ok(Some(body)) => cmds.push(body),
            Ok(None) => cmds.push(format!("sh {}", thegn_core::util::sh_quote(script))),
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

fn read_host_setup_script(
    path: &Path,
    canonical_home: Option<&Path>,
) -> std::io::Result<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        // A directory (e.g. bare `~`) is reported, never shipped as `sh <dir>`.
        Ok(meta) if meta.is_dir() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::IsADirectory,
                "setup script is a directory",
            ));
        }
        Ok(_) => {}
    }
    match select_dotfile_source(path, canonical_home) {
        Ok(Some(selected)) => {
            use std::io::Read;
            let mut file = selected.open()?;
            let mut body = String::new();
            file.read_to_string(&mut body)?;
            Ok(Some(body))
        }
        // The host path exists (a directory, symlink to one, or another
        // non-regular entry) but is not a readable script; report it instead
        // of falling back to `sh <path>` in the sandbox.
        Ok(None) => Err(std::io::Error::new(
            std::io::ErrorKind::IsADirectory,
            "setup script is not a regular file",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("setup script disappeared after discovery: {error}"),
        )),
        Err(error) => Err(error),
    }
}

pub(crate) type SelectedDotfiles =
    std::collections::HashMap<String, crate::platform::open_beneath::SelectedRegularFile>;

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
    let (dotfiles, roots, _) = resolve_personal_dotfiles_selected(home_dir, home, env_name);
    (dotfiles, roots)
}

pub(crate) fn resolve_personal_dotfiles_selected(
    home_dir: &Path,
    home: &thegn_core::config::HomeConfig,
    env_name: &str,
) -> (Vec<String>, Vec<String>, SelectedDotfiles) {
    use thegn_core::config::ShellStrategy;
    use thegn_core::envplan::{PitfallKind, scan_dotfile, store_roots_in};

    let candidates = if home.dotfiles.is_empty() {
        default_dotfiles()
    } else {
        home.dotfiles.clone()
    };
    let mut dotfiles = Vec::new();
    let mut roots: Vec<String> = Vec::new();
    let mut selections = SelectedDotfiles::new();
    // Only strategies that inspect the file contents need to read every
    // candidate; Clean uploads nothing and an unfiltered portable strategy
    // only needs the selected file identity.
    let wants_contents = match home.strategy {
        ShellStrategy::Clean => false,
        ShellStrategy::HostParity => true,
        ShellStrategy::Portable | ShellStrategy::ToolParity => home.portable_dotfiles_only,
    };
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
        let contents = if wants_contents {
            selected.as_ref().and_then(|selected| {
                use std::io::Read;
                let mut file = selected.open().ok()?;
                let mut contents = String::new();
                file.read_to_string(&mut contents).ok()?;
                Some(contents)
            })
        } else {
            None
        };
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
                if let Some(selected) = selected {
                    selections.insert(name.clone(), selected);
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
                if let Some(selected) = selected {
                    selections.insert(name.clone(), selected);
                }
                dotfiles.push(name);
            }
        }
    }
    (dotfiles, roots, selections)
}

fn select_dotfile_source(
    source: &Path,
    canonical_home: Option<&Path>,
) -> std::io::Result<Option<crate::platform::open_beneath::SelectedRegularFile>> {
    select_dotfile_source_with_store(source, canonical_home, Path::new("/nix/store"))
}

fn select_dotfile_source_with_store(
    source: &Path,
    canonical_home: Option<&Path>,
    nix_store: &Path,
) -> std::io::Result<Option<crate::platform::open_beneath::SelectedRegularFile>> {
    let resolved = std::fs::canonicalize(source)?;
    if !std::fs::metadata(&resolved)?.is_file() {
        return Ok(None);
    }
    let mut roots = Vec::new();
    if let Some(home) = canonical_home {
        roots.push(home.to_path_buf());
    }
    if nix_store.is_dir()
        && let Ok(root) = nix_store.canonicalize()
    {
        roots.push(root);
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

/// Read one host dotfile for a provider upload. Only a regular file whose
/// resolved target lies beneath the canonical host home or `/nix/store` is
/// read, through a handle whose identity is verified at open. Missing entries
/// and non-files are `Ok(None)`; confinement and read failures are errors.
pub(crate) fn load_dotfile(home_dir: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
    if !is_safe_dotfile_name(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe dotfile name",
        ));
    }
    load_home_relative(home_dir, name)
}

/// Read one host file beneath `home_dir` by a validated relative path. Like
/// [`load_dotfile`], only a regular file whose resolved target lies beneath
/// the canonical host home or `/nix/store` is read, through a handle whose
/// identity is verified at open. Missing entries and non-files are `Ok(None)`;
/// confinement and read failures are errors.
pub(crate) fn load_home_relative(home_dir: &Path, rel: &str) -> io::Result<Option<Vec<u8>>> {
    use std::io::Read;

    if !is_safe_relative_path(rel) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe relative path",
        ));
    }
    let canonical_home = home_dir.canonicalize()?;
    let selected = match select_dotfile_source(&home_dir.join(rel), Some(&canonical_home)) {
        Ok(Some(selected)) => selected,
        Ok(None) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut contents = Vec::new();
    selected.open()?.read_to_end(&mut contents)?;
    Ok(Some(contents))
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
    !name.contains('/') && is_safe_relative_path(name)
}

/// A relative path made only of plain path components: never absolute, never
/// `.`/`..`, never backslash-separated, and never containing control bytes.
fn is_safe_relative_path(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && !rel.contains('\\')
        && !rel.chars().any(char::is_control)
        && rel
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && Path::new(rel)
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_script_falls_back_only_when_host_candidate_is_missing() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let missing = read_host_setup_script(
            &outside.path().join("missing-script"),
            Some(&home.path().canonicalize().unwrap()),
        )
        .unwrap();
        assert!(missing.is_none());

        let discovered_path = outside.path().join("setup-script");
        std::fs::write(&discovered_path, "echo host script").unwrap();
        let error =
            read_host_setup_script(&discovered_path, Some(&home.path().canonicalize().unwrap()))
                .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    #[cfg(target_os = "linux")]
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
        assert_eq!(
            cmds[1],
            format!("sh {}", thegn_core::util::sh_quote(&script))
        );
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
    #[cfg(target_os = "linux")]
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
        let canonical_home = home.path().canonicalize().unwrap();
        let selected = match select_dotfile_source(&alias, Some(&canonical_home)) {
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
        let error = match select_dotfile_source(&external_alias, Some(&canonical_home)) {
            Err(error) => error,
            Ok(_) => panic!("alias resolving outside HOME must be rejected"),
        };
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn dotfile_source_selection_allows_a_canonical_store_alias() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let canonical_store = store.path().canonicalize().unwrap();
        let target = canonical_store.join("nix-config");
        std::fs::write(&target, "store config").unwrap();
        let alias = home.path().join(".zshrc");
        crate::platform::test_symlink(&target, &alias).unwrap();

        let canonical_home = home.path().canonicalize().unwrap();
        let selected =
            select_dotfile_source_with_store(&alias, Some(&canonical_home), &canonical_store)
                .unwrap()
                .unwrap();
        use std::io::Read;
        let mut contents = String::new();
        selected
            .open()
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, "store config");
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

        assert!(load_dotfile(home_dir.path(), ".gitconfig").is_err());
        assert_eq!(
            load_dotfile(home_dir.path(), ".vimrc").unwrap(),
            Some(b"set nu\n".to_vec())
        );
        assert!(load_dotfile(home_dir.path(), "../x").is_err());
        assert_eq!(load_dotfile(home_dir.path(), ".absent").unwrap(), None);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn dotfile_resolution_skips_content_reads_the_strategy_ignores() {
        use thegn_core::config::{HomeConfig, ShellStrategy};
        let home_dir = tempfile::tempdir().unwrap();
        let big = vec![b'#'; 512 * 1024];
        let source = home_dir.path().join(".bigrc");
        std::fs::write(&source, &big).unwrap();

        let canonical_home = home_dir.path().canonicalize().unwrap();
        let selected = select_dotfile_source(&source, Some(&canonical_home))
            .expect("fixture dotfile must be selectable")
            .expect("fixture dotfile must resolve to a regular file");
        use std::io::Read;
        let mut probe = Vec::new();
        selected
            .open()
            .expect("fixture dotfile must open")
            .read_to_end(&mut probe)
            .expect("fixture dotfile must be readable");
        assert_eq!(probe, big);

        let clean = HomeConfig {
            strategy: ShellStrategy::Clean,
            dotfiles: vec![".bigrc".into()],
            ..HomeConfig::default()
        };
        let ((files, roots), clean_counts) = crate::proc_workload_alloc::measure(|| {
            resolve_personal_dotfiles(home_dir.path(), &clean, "test")
        });
        assert!(files.is_empty() && roots.is_empty());
        assert!(
            clean_counts.requested_bytes < 64 * 1024,
            "clean strategy read the ignored dotfile contents: {} bytes allocated",
            clean_counts.requested_bytes
        );

        let portable_all = HomeConfig {
            strategy: ShellStrategy::Portable,
            portable_dotfiles_only: false,
            dotfiles: vec![".bigrc".into()],
            ..HomeConfig::default()
        };
        let ((files, _), portable_counts) = crate::proc_workload_alloc::measure(|| {
            resolve_personal_dotfiles(home_dir.path(), &portable_all, "test")
        });
        assert_eq!(files, vec![".bigrc".to_string()]);
        assert!(
            portable_counts.requested_bytes < 64 * 1024,
            "unfiltered portable strategy read the dotfile contents: {} bytes allocated",
            portable_counts.requested_bytes
        );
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
    fn relative_home_file_load_confines_paths_and_symlinks() {
        let home = tempfile::tempdir().unwrap();
        let nested = home.path().join(".local/share/atuin");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("key"), b"encryption-key").unwrap();
        assert_eq!(
            load_home_relative(home.path(), ".local/share/atuin/key").unwrap(),
            Some(b"encryption-key".to_vec())
        );
        assert_eq!(
            load_home_relative(home.path(), ".local/share/atuin/absent").unwrap(),
            None
        );
        for unsafe_rel in [
            "../outside",
            ".local/../../x",
            "/etc/passwd",
            "a//b",
            "a/./b",
            "a\\b",
        ] {
            assert!(
                load_home_relative(home.path(), unsafe_rel).is_err(),
                "{unsafe_rel}"
            );
        }
        if crate::platform::test_symlink_supported() {
            let outside = tempfile::tempdir().unwrap();
            let secret = outside.path().join("secret");
            std::fs::write(&secret, b"secret").unwrap();
            crate::platform::test_symlink(&secret, &nested.join("session")).unwrap();
            assert!(
                load_home_relative(home.path(), ".local/share/atuin/session").is_err()
            );
        }
    }

    #[test]
    fn setup_script_symlink_to_directory_is_reported_not_fallback() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        crate::platform::test_symlink(target.path(), &home.path().join("guard")).unwrap();
        let home_str = home.path().to_str().unwrap();
        let error = resolve_setup_with_home(&setup_config("~/guard"), Some(home_str))
            .expect_err("a host path that is a symlink to a directory must not fall back");
        assert!(error.to_string().contains("guard"), "{error}");
    }
}
