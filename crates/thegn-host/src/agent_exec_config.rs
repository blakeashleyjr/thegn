//! Host-side creation of missing agent executable-config pins.

use crate::platform::private_fs;
use std::path::{Path, PathBuf};

/// Create missing entries in one agent config directory. The host performs the
/// writes; core remains the source of the entries and read-only pin plan. The
/// returned pin classification is reused by launch mount construction.
pub(crate) struct Preparation {
    pub(crate) notices: Vec<String>,
    pub(crate) failed: Vec<PathBuf>,
    pub(crate) pinned: Vec<PathBuf>,
    #[allow(dead_code)]
    pub(crate) unpinnable: Vec<PathBuf>,
}

pub(crate) fn ensure_config_dir(path: &Path) -> std::io::Result<()> {
    private_fs::create_private_dir_all(path)
}

pub(crate) fn prepare(provider: &str, dir: &Path) -> Preparation {
    prepare_with(
        provider,
        dir,
        &mut |path: &Path| thegn_core::sandbox_mounts::agent_exec_config_symlink_metadata(path),
        &mut |dir: &Path| thegn_core::sandbox_mounts::agent_exec_config_dir_entries(dir),
    )
}

fn prepare_with<M, R>(
    provider: &str,
    dir: &Path,
    symlink_metadata: &mut M,
    read_dir: &mut R,
) -> Preparation
where
    M: FnMut(&Path) -> std::io::Result<std::fs::Metadata>,
    R: FnMut(&Path) -> std::io::Result<std::fs::ReadDir>,
{
    use thegn_core::sandbox_mounts::{
        AgentExecConfigKind, AgentExecConfigPinStatus, agent_exec_config_pin_status,
        append_claude_extra_exec_config_pins,
    };

    let entries = thegn_core::sandbox_mounts::agent_exec_config_entries(provider);
    if entries.is_empty() {
        return Preparation {
            notices: Vec::new(),
            failed: Vec::new(),
            pinned: Vec::new(),
            unpinnable: Vec::new(),
        };
    }
    let mut notices = Vec::new();
    let mut failed = Vec::new();
    let mut pinned = Vec::new();
    let mut unpinnable = Vec::new();
    let mut inspected = Vec::new();
    for entry in entries {
        let path = dir.join(entry.path);
        inspected.push(path.clone());
        let status = match symlink_metadata(&path) {
            Ok(metadata) => agent_exec_config_pin_status(entry.kind, &metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let result = match entry.kind {
                    AgentExecConfigKind::Directory => private_fs::create_private_dir(&path),
                    AgentExecConfigKind::File => {
                        private_fs::create_private_file_excl(&path, entry.placeholder.unwrap_or(""))
                    }
                };
                match result {
                    Ok(true) => notices.push(format!(
                        "created empty `{}` so a sandbox cannot add hooks there",
                        path.display()
                    )),
                    // O_EXCL lost a race. Leave the winner untouched and
                    // classify whatever is now at the path.
                    Ok(false) => {}
                    Err(error) => {
                        let notice = format!("could not prepare {}: {error}", path.display());
                        tracing::warn!(target: "thegn::sandbox", %notice, "agent executable config preparation failed; pin skipped");
                        notices.push(notice);
                        failed.push(path);
                        continue;
                    }
                }
                match symlink_metadata(&path) {
                    Ok(metadata) => agent_exec_config_pin_status(entry.kind, &metadata),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => {
                        tracing::warn!(
                            target: "thegn::sandbox",
                            path = %path.display(),
                            %error,
                            "could not inspect agent executable config"
                        );
                        None
                    }
                }
            }
            Err(error) => {
                let notice = format!("could not inspect {}: {error}", path.display());
                tracing::warn!(target: "thegn::sandbox", %notice, "agent executable config preparation failed");
                notices.push(notice);
                failed.push(path);
                continue;
            }
        };
        match status {
            Some(AgentExecConfigPinStatus::Pinned) => pinned.push(path),
            Some(AgentExecConfigPinStatus::Unpinnable) => unpinnable.push(path),
            None => {}
        }
    }
    append_claude_extra_exec_config_pins(
        provider,
        dir,
        &inspected,
        &mut pinned,
        &mut unpinnable,
        symlink_metadata,
        read_dir,
    );
    notices.extend(unpinnable.iter().map(|path| {
        format!(
            "agent executable config `{}` is a symlink and cannot be pinned",
            path.display()
        )
    }));
    Preparation {
        notices,
        failed,
        pinned,
        unpinnable,
    }
}

pub(crate) fn prepare_for_placement(provider: &str, dir: &Path, local: bool) -> Preparation {
    if local {
        prepare(provider, dir)
    } else {
        Preparation {
            notices: Vec::new(),
            failed: Vec::new(),
            pinned: Vec::new(),
            unpinnable: Vec::new(),
        }
    }
}

/// Apply a completed preparation to a composed mount list: drop failed pins
/// and lower the classified pins read-only on top of writable parent mounts.
pub(crate) fn apply_prepared_mounts(
    mounts: &mut Vec<thegn_core::sandbox::Mount>,
    preparation: &Preparation,
) {
    for failed in &preparation.failed {
        let failed = failed.to_string_lossy();
        mounts.retain(|mount| mount.dest != failed);
    }
    for path in &preparation.pinned {
        if preparation.failed.contains(path) {
            continue;
        }
        let path = path.to_string_lossy().into_owned();
        if !mounts.iter().any(|mount| mount.dest == path) {
            mounts.push(thegn_core::sandbox::Mount {
                host: path.clone(),
                dest: path,
                ro: true,
                cache: false,
            });
        }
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

    #[test]
    fn missing_config_home_is_created_with_private_mode() {
        let state = crate::testenv::IsolatedState::new();
        let dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap()
            .join(".claude");
        ensure_config_dir(&dir).unwrap();
        if let Some(mode) = private_fs::mode_bits(&dir) {
            assert_eq!(mode, 0o700);
        }
        drop(state);
    }

    #[test]
    fn missing_settings_local_gets_placeholder_then_pin() {
        let (_state, dir) = isolated_dir();
        let notices = prepare("claude", &dir).notices;
        let path = dir.join("settings.local.json");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        if let Some(mode) = private_fs::mode_bits(&path) {
            assert_eq!(mode, 0o600);
        }
        assert!(
            notices
                .iter()
                .any(|notice| notice.contains("settings.local.json"))
        );
        let (pins, _) = thegn_core::sandbox_mounts::agent_exec_config_paths("claude", &dir);
        assert!(pins.contains(&path));
    }

    #[test]
    fn missing_exec_config_dir_is_created_and_pinned() {
        let (_state, dir) = isolated_dir();
        let notices = prepare("claude", &dir).notices;
        let path = dir.join("hooks");
        assert!(path.is_dir());
        if let Some(mode) = private_fs::mode_bits(&path) {
            assert_eq!(mode, 0o700);
        }
        assert!(notices.iter().any(|notice| notice.contains("hooks")));
        let (pins, _) = thegn_core::sandbox_mounts::agent_exec_config_paths("claude", &dir);
        assert!(pins.contains(&path));
    }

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
                private_fs::create_private_file_excl(&path, contents).unwrap()
            })
        });
        barrier.wait();
        let outcomes = handles.map(|handle| handle.join().unwrap());
        assert_eq!(outcomes.iter().filter(|created| **created).count(), 1);
        assert_eq!(outcomes.iter().filter(|created| !**created).count(), 1);
        let contents = std::fs::read_to_string(path).unwrap();
        assert!(contents == "{}" || contents == "user data");
    }

    #[test]
    fn symlinked_exec_config_is_reported() {
        let (_state, dir) = isolated_dir();
        if !private_fs::symlink_for_test("absent-target", &dir.join("settings.local.json")).unwrap()
        {
            return;
        }
        let preparation = prepare("claude", &dir);
        assert!(preparation.notices.iter().any(|notice| {
            notice.contains("settings.local.json") && notice.contains("symlink")
        }));
        assert!(
            preparation
                .unpinnable
                .contains(&dir.join("settings.local.json"))
        );
    }

    #[test]
    fn preparation_classifies_once_and_launch_consumes_pins() {
        use std::collections::BTreeMap;
        use thegn_core::sandbox::Mount;

        let (_state, dir) = isolated_dir();
        std::fs::write(dir.join("settings.json"), b"{}").unwrap();
        std::fs::create_dir(dir.join("hooks")).unwrap();
        std::fs::write(dir.join("settings.extra.json"), b"{}").unwrap();
        if !private_fs::symlink_for_test("absent-target", &dir.join("settings.link.json")).unwrap()
            || !private_fs::symlink_for_test("settings.json", &dir.join("CLAUDE.md")).unwrap()
        {
            return;
        }

        let (preparation, inspections, directory_scans) = {
            let mut inspections: BTreeMap<PathBuf, usize> = BTreeMap::new();
            let mut directory_scans = 0usize;
            let preparation = {
                let mut metadata = |path: &Path| {
                    *inspections.entry(path.to_path_buf()).or_insert(0) += 1;
                    std::fs::symlink_metadata(path)
                };
                let mut read_dir = |path: &Path| {
                    directory_scans += 1;
                    thegn_core::sandbox_mounts::agent_exec_config_dir_entries(path)
                };
                prepare_with("claude", &dir, &mut metadata, &mut read_dir)
            };
            (preparation, inspections, directory_scans)
        };

        assert_eq!(directory_scans, 1);
        for existing in [
            dir.join("settings.json"),
            dir.join("hooks"),
            dir.join("settings.extra.json"),
            dir.join("settings.link.json"),
            dir.join("CLAUDE.md"),
        ] {
            assert_eq!(
                inspections.get(&existing),
                Some(&1),
                "{} should be inspected once",
                existing.display()
            );
        }

        for name in [
            "settings.json",
            "settings.local.json",
            "hooks",
            "commands",
            "settings.extra.json",
        ] {
            let path = dir.join(name);
            assert!(
                preparation.pinned.contains(&path),
                "{name} should be pinned"
            );
        }
        for name in ["CLAUDE.md", "settings.link.json"] {
            let path = dir.join(name);
            assert!(
                preparation.unpinnable.contains(&path),
                "{name} should be unpinnable"
            );
            assert!(
                !preparation.pinned.contains(&path),
                "{name} should not be pinned"
            );
            assert!(
                preparation
                    .notices
                    .iter()
                    .any(|notice| { notice.contains(name) && notice.contains("symlink") })
            );
        }

        // Mount consumption must use the classification returned by preparation,
        // not discover the filesystem again.
        std::fs::remove_dir_all(&dir).unwrap();
        let dir_string = dir.to_string_lossy().into_owned();
        let mut mounts = vec![Mount {
            host: dir_string.clone(),
            dest: dir_string,
            ro: false,
            cache: false,
        }];
        apply_prepared_mounts(&mut mounts, &preparation);
        let pinned_mount = |name: &str| {
            let path = dir.join(name).to_string_lossy().into_owned();
            mounts
                .iter()
                .find(|mount| mount.dest == path)
                .map(|mount| mount.ro)
        };
        for name in [
            "settings.json",
            "settings.local.json",
            "hooks",
            "commands",
            "settings.extra.json",
        ] {
            assert_eq!(
                pinned_mount(name),
                Some(true),
                "{name} should have a read-only mount"
            );
        }
        assert_eq!(pinned_mount("CLAUDE.md"), None);
        assert_eq!(pinned_mount("settings.link.json"), None);
    }

    #[test]
    fn prepared_mounts_filter_failed_pins() {
        use thegn_core::sandbox::Mount;

        let (_state, dir) = isolated_dir();
        let failed_path = dir.join("settings.local.json");
        let pinned_path = dir.join("hooks");
        let failed_string = failed_path.to_string_lossy().into_owned();
        let mut mounts = vec![Mount {
            host: failed_string.clone(),
            dest: failed_string.clone(),
            ro: true,
            cache: false,
        }];
        let preparation = Preparation {
            notices: Vec::new(),
            failed: vec![failed_path.clone()],
            pinned: vec![failed_path, pinned_path.clone()],
            unpinnable: Vec::new(),
        };
        apply_prepared_mounts(&mut mounts, &preparation);
        assert!(!mounts.iter().any(|mount| mount.dest == failed_string));
        let pinned_string = pinned_path.to_string_lossy().into_owned();
        assert!(
            mounts
                .iter()
                .any(|mount| mount.dest == pinned_string && mount.ro)
        );
    }
}
