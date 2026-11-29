//! Host-side creation of missing agent executable-config pins.

use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

/// Create missing entries in one agent config directory. The host performs the
/// writes; core remains the source of the entries and read-only pin plan.
pub(crate) struct Preparation {
    pub(crate) notices: Vec<String>,
    pub(crate) failed: Vec<std::path::PathBuf>,
}

pub(crate) fn ensure_config_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

pub(crate) fn prepare(provider: &str, dir: &Path) -> Preparation {
    use thegn_core::sandbox_mounts::AgentExecConfigKind;

    let entries = thegn_core::sandbox_mounts::agent_exec_config_entries(provider);
    if entries.is_empty() {
        return Preparation {
            notices: Vec::new(),
            failed: Vec::new(),
        };
    }
    let mut notices = Vec::new();
    let mut failed = Vec::new();
    for entry in entries {
        let path = dir.join(entry.path);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                let notice = format!("could not inspect {}: {error}", path.display());
                tracing::warn!(target: "thegn::sandbox", %notice, "agent executable config preparation failed");
                notices.push(notice);
                failed.push(path);
                continue;
            }
        }

        let result = match entry.kind {
            AgentExecConfigKind::Directory => create_directory(&path),
            AgentExecConfigKind::File => create_file(&path, entry.placeholder.unwrap_or("")),
        };
        match result {
            Ok(true) => notices.push(format!(
                "created empty `{}` so a sandbox cannot add hooks there",
                path.display()
            )),
            // O_EXCL lost a race. Leave the winner untouched; normal pin
            // discovery immediately afterwards will include a suitable entry.
            Ok(false) => {}
            Err(error) => {
                let notice = format!("could not prepare {}: {error}", path.display());
                tracing::warn!(target: "thegn::sandbox", %notice, "agent executable config preparation failed; pin skipped");
                notices.push(notice);
                failed.push(path);
            }
        }
    }
    let (_, unpinnable) = thegn_core::sandbox_mounts::agent_exec_config_paths(provider, dir);
    notices.extend(unpinnable.into_iter().map(|path| {
        format!(
            "agent executable config `{}` is a symlink and cannot be pinned",
            path.display()
        )
    }));
    Preparation { notices, failed }
}

pub(crate) fn prepare_for_placement(provider: &str, dir: &Path, local: bool) -> Preparation {
    if local {
        prepare(provider, dir)
    } else {
        Preparation {
            notices: Vec::new(),
            failed: Vec::new(),
        }
    }
}

#[cfg(unix)]
fn create_directory(path: &Path) -> std::io::Result<bool> {
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn create_directory(path: &Path) -> std::io::Result<bool> {
    match std::fs::create_dir(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn create_file(path: &Path, contents: &str) -> std::io::Result<bool> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    match options.open(path) {
        Ok(mut file) => {
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn create_file(path: &Path, contents: &str) -> std::io::Result<bool> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    match options.open(path) {
        Ok(mut file) => {
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn isolated_dir() -> (crate::testenv::IsolatedState, PathBuf) {
        let state = crate::testenv::IsolatedState::new();
        let dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap()
            .join(".claude");
        std::fs::create_dir_all(&dir).unwrap();
        (state, dir)
    }

    #[cfg(unix)]
    #[test]
    fn missing_config_home_is_created_with_private_mode() {
        use std::os::unix::fs::PermissionsExt;
        let state = crate::testenv::IsolatedState::new();
        let dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap()
            .join(".claude");
        ensure_config_dir(&dir).unwrap();
        assert_eq!(
            std::fs::metadata(dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        drop(state);
    }

    #[cfg(unix)]
    #[test]
    fn missing_settings_local_gets_placeholder_then_pin() {
        let (_state, dir) = isolated_dir();
        let notices = prepare("claude", &dir).notices;
        let path = dir.join("settings.local.json");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            notices
                .iter()
                .any(|notice| notice.contains("settings.local.json"))
        );
        let (pins, _) = thegn_core::sandbox_mounts::agent_exec_config_paths("claude", &dir);
        assert!(pins.contains(&path));
    }

    #[cfg(unix)]
    #[test]
    fn missing_exec_config_dir_is_created_and_pinned() {
        let (_state, dir) = isolated_dir();
        let notices = prepare("claude", &dir).notices;
        let path = dir.join("hooks");
        let metadata = std::fs::metadata(&path).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        assert!(notices.iter().any(|notice| notice.contains("hooks")));
        let (pins, _) = thegn_core::sandbox_mounts::agent_exec_config_paths("claude", &dir);
        assert!(pins.contains(&path));
    }

    #[cfg(unix)]
    #[test]
    fn missing_codex_config_gets_placeholder_then_pin() {
        let state = crate::testenv::IsolatedState::new();
        let dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap()
            .join(".codex");
        std::fs::create_dir_all(&dir).unwrap();
        let notices = prepare("codex", &dir).notices;
        let path = dir.join("config.toml");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        assert!(notices.iter().any(|notice| notice.contains("config.toml")));
        let (pins, _) = thegn_core::sandbox_mounts::agent_exec_config_paths("codex", &dir);
        assert!(pins.contains(&path));
        drop(state);
    }

    #[cfg(unix)]
    #[test]
    fn placeholder_contents_are_valid() {
        let (_state, dir) = isolated_dir();
        prepare("claude", &dir);
        for name in [
            "settings.json",
            "settings.local.json",
            ".mcp.json",
            ".claude.json",
        ] {
            let value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(dir.join(name)).unwrap()).unwrap();
            assert_eq!(value, serde_json::json!({}));
        }
        assert_eq!(std::fs::read(dir.join("CLAUDE.md")).unwrap(), b"");
        let codex = dir.parent().unwrap().join(".codex");
        std::fs::create_dir_all(&codex).unwrap();
        prepare("codex", &codex);
        let _: toml::Value =
            toml::from_str(&std::fs::read_to_string(codex.join("config.toml")).unwrap()).unwrap();
        assert_eq!(std::fs::read(codex.join("AGENTS.md")).unwrap(), b"");
    }

    #[cfg(unix)]
    #[test]
    fn remote_placement_creates_no_placeholder() {
        let (_state, dir) = isolated_dir();
        assert!(
            prepare_for_placement("claude", &dir, false)
                .notices
                .is_empty()
        );
        assert!(!dir.join("settings.local.json").exists());
    }

    #[cfg(unix)]
    #[test]
    fn placeholder_created_once_o_excl() {
        let (_state, dir) = isolated_dir();
        let path = dir.join("settings.local.json");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let handles = ["{}", "user data"].map(|contents| {
            let path = path.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                create_file(&path, contents).unwrap()
            })
        });
        barrier.wait();
        let outcomes = handles.map(|handle| handle.join().unwrap());
        assert_eq!(outcomes.iter().filter(|created| **created).count(), 1);
        assert_eq!(outcomes.iter().filter(|created| !**created).count(), 1);
        let contents = std::fs::read_to_string(path).unwrap();
        assert!(contents == "{}" || contents == "user data");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_exec_config_is_reported() {
        let (_state, dir) = isolated_dir();
        std::os::unix::fs::symlink("absent-target", dir.join("settings.local.json")).unwrap();
        let notices = prepare("claude", &dir).notices;
        assert!(notices.iter().any(|notice| {
            notice.contains("settings.local.json") && notice.contains("symlink")
        }));
        let (_, unpinnable) = thegn_core::sandbox_mounts::agent_exec_config_paths("claude", &dir);
        assert!(unpinnable.contains(&dir.join("settings.local.json")));
    }
}
