use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attestation {
    pub version: u32,
    pub vm_name: String,
    pub vm_id: String,
    pub controller_id: String,
    pub provider_authority: String,
    pub flake_identity: String,
    pub attested_at: i64,
}

pub fn dir_in(root: &Path) -> PathBuf {
    root.join("machine0").join("attest")
}

/// The root to pass to [`dir_in`] / [`load_in`] / [`store_in`] / [`remove_in`]:
/// `$XDG_STATE_HOME/thegn` (THE-2057). A legacy `~/.thegn/machine0/attest`
/// directory is moved there once (see [`crate::state_promote::promote`]); when
/// that move fails the legacy root (`~/.thegn`) keeps serving.
pub fn state_root() -> PathBuf {
    let new_root = crate::state_promote::state_root();
    let legacy_root = thegn_core::util::thegn_dir();
    let chosen = crate::state_promote::promote(
        &dir_in(&legacy_root),
        &dir_in(&new_root),
        "machine0 attestations",
    );
    if chosen == dir_in(&new_root) {
        new_root
    } else {
        legacy_root
    }
}

pub fn load_in(root: &Path, vm_name: &str) -> Option<Attestation> {
    let checked = match crate::vps::registry::checked_name(vm_name) {
        Ok(name) => name,
        Err(error) => {
            tracing::warn!(%error, vm_name, "machine0: invalid provisioning attestation name");
            return None;
        }
    };
    let path = dir_in(root).join(format!("{checked}.json"));
    let mut file = match thegn_core::fsperm::open_regular_file_nofollow(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "machine0: cannot open provisioning attestation");
            return None;
        }
    };
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "machine0: cannot inspect provisioning attestation");
            return None;
        }
    };
    if !thegn_core::fsperm::owned_by_current_user(&metadata) {
        tracing::warn!(path = %path.display(), "machine0: provisioning attestation has a foreign owner");
        return None;
    }
    if let Err(error) = thegn_core::fsperm::ensure_single_link_regular_file(&metadata) {
        tracing::warn!(%error, path = %path.display(), "machine0: provisioning attestation has multiple links");
        return None;
    }
    if metadata.len() > 4096 {
        tracing::warn!(path = %path.display(), "machine0: provisioning attestation exceeds 4 KiB");
        return None;
    }
    let mut bytes = Vec::new();
    if let Err(error) = file.by_ref().take(4097).read_to_end(&mut bytes) {
        tracing::warn!(%error, path = %path.display(), "machine0: cannot read provisioning attestation");
        return None;
    }
    if bytes.len() > 4096 {
        tracing::warn!(path = %path.display(), "machine0: provisioning attestation exceeds 4 KiB");
        return None;
    }
    let record = match serde_json::from_slice::<Attestation>(&bytes) {
        Ok(record) => record,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "machine0: corrupt provisioning attestation");
            return None;
        }
    };
    if record.version != 2 || record.vm_name != checked {
        tracing::warn!(
            path = %path.display(),
            version = record.version,
            record_name = %record.vm_name,
            "machine0: provisioning attestation version or name does not match"
        );
        return None;
    }
    Some(record)
}

pub fn store_in(root: &Path, record: &Attestation) -> anyhow::Result<()> {
    let name = crate::vps::registry::checked_name(&record.vm_name)?;
    if !root.exists() {
        thegn_core::fsperm::ensure_private_dir(root)?;
    }
    let dir = thegn_core::fsperm::ensure_private_dir_beneath(root, Path::new("machine0/attest"))?;
    let bytes = serde_json::to_vec(record)?;
    dir.write_owner_only_atomic(&format!("{name}.json"), &bytes)?;
    Ok(())
}

pub fn remove_in(root: &Path, vm_name: &str) -> std::io::Result<()> {
    let name = crate::vps::registry::checked_name(vm_name).map_err(|error| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string())
    })?;
    // Cleanup must not create directories or change their permissions. Walk
    // only existing components without following links, and keep the unlink
    // relative to the checked directory.
    let Some(dir) =
        thegn_core::fsperm::open_existing_dir_beneath(root, Path::new("machine0/attest"))?
    else {
        return Ok(());
    };
    dir.remove_file(&format!("{name}.json"))?;
    Ok(())
}

pub fn attested(
    record: Option<&Attestation>,
    vm_id: &str,
    controller_id: &str,
    provider_authority: &str,
    flake_identity: &str,
) -> bool {
    !vm_id.is_empty()
        && !controller_id.is_empty()
        && !provider_authority.is_empty()
        && record.is_some_and(|record| {
            record.vm_id == vm_id
                && record.controller_id == controller_id
                && record.provider_authority == provider_authority
                && record.flake_identity == flake_identity
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Attestation {
        Attestation {
            version: 2,
            vm_name: "dev".to_string(),
            vm_id: "vm-1".to_string(),
            controller_id: "controller-1".to_string(),
            provider_authority: "https://app.machine0.io:443".to_string(),
            flake_identity: "tree:abc".to_string(),
            attested_at: 123,
        }
    }

    #[test]
    fn attested_requires_same_vm_controller_provider_and_flake_identity() {
        let record = sample();
        let cases = [
            (
                Some(&record),
                "vm-1",
                "controller-1",
                "https://app.machine0.io:443",
                "tree:abc",
                true,
            ),
            (
                Some(&record),
                "vm-2",
                "controller-1",
                "https://app.machine0.io:443",
                "tree:abc",
                false,
            ),
            (
                Some(&record),
                "vm-1",
                "controller-2",
                "https://app.machine0.io:443",
                "tree:abc",
                false,
            ),
            (
                Some(&record),
                "vm-1",
                "controller-1",
                "https://other.example:443",
                "tree:abc",
                false,
            ),
            (
                Some(&record),
                "vm-1",
                "controller-1",
                "https://app.machine0.io:443",
                "tree:def",
                false,
            ),
            (
                Some(&record),
                "",
                "controller-1",
                "https://app.machine0.io:443",
                "tree:abc",
                false,
            ),
            (
                Some(&record),
                "vm-1",
                "",
                "https://app.machine0.io:443",
                "tree:abc",
                false,
            ),
            (
                Some(&record),
                "vm-1",
                "controller-1",
                "",
                "tree:abc",
                false,
            ),
            (
                None,
                "vm-1",
                "controller-1",
                "https://app.machine0.io:443",
                "tree:abc",
                false,
            ),
        ];
        for (record, vm_id, controller_id, authority, identity, expected) in cases {
            assert_eq!(
                attested(record, vm_id, controller_id, authority, identity),
                expected
            );
        }
    }

    #[test]
    fn store_then_load_round_trips_owner_only() {
        let root = tempfile::tempdir().unwrap();
        let record = sample();
        store_in(root.path(), &record).unwrap();
        assert_eq!(load_in(root.path(), "dev"), Some(record));
        let mode = thegn_core::fsperm::mode_bits(&dir_in(root.path()).join("dev.json")).unwrap();
        assert!(mode.is_none() || mode == Some(0o600));
    }

    #[test]
    fn state_root_round_trips_under_the_xdg_state_home() {
        let state = thegn_core::testenv::IsolatedState::new();
        let root = state_root();
        assert_eq!(root, state.state_home().join("thegn"));
        store_in(&state_root(), &sample()).unwrap();
        assert_eq!(load_in(&state_root(), "dev"), Some(sample()));
        assert!(dir_in(&root).join("dev.json").exists());
        assert!(
            std::fs::symlink_metadata(dir_in(&state.thegn_dir())).is_err(),
            "nothing written at the legacy location"
        );
    }

    #[test]
    fn state_root_promotes_legacy_attestations_together() {
        let state = thegn_core::testenv::IsolatedState::new();
        let legacy_root = state.thegn_dir();
        let mut other = sample();
        other.vm_name = "other".to_string();
        store_in(&legacy_root, &sample()).unwrap();
        store_in(&legacy_root, &other).unwrap();

        let root = state_root();

        assert_eq!(root, state.state_home().join("thegn"));
        assert!(std::fs::symlink_metadata(dir_in(&legacy_root)).is_err());
        assert_eq!(load_in(&root, "dev"), Some(sample()));
        assert_eq!(load_in(&root, "other"), Some(other));
    }

    #[test]
    fn store_creates_a_missing_root_before_pinned_open() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("state");

        store_in(&root, &sample()).unwrap();

        assert_eq!(load_in(&root, "dev"), Some(sample()));
    }

    #[test]
    fn store_refuses_a_symlinked_attest_directory_without_touching_victim() {
        let root = tempfile::tempdir().unwrap();
        let machine0 = root.path().join("machine0");
        let dir = machine0.join("attest");
        let victim = root.path().join("victim");
        std::fs::create_dir(&machine0).unwrap();
        thegn_core::fsperm::restrict_dir_to_owner(&machine0).unwrap();
        std::fs::create_dir(&victim).unwrap();
        if let Err(error) = thegn_core::fsperm::create_symlink(&victim, &dir, true) {
            assert!(
                matches!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
                ),
                "unexpected symlink fixture error: {error}"
            );
            return;
        }

        assert!(store_in(root.path(), &sample()).is_err());
        assert!(std::fs::read_dir(&victim).unwrap().next().is_none());
    }

    #[test]
    fn store_tightens_a_preexisting_attest_directory() {
        let root = tempfile::tempdir().unwrap();
        let machine0 = root.path().join("machine0");
        let dir = machine0.join("attest");
        std::fs::create_dir(&machine0).unwrap();
        thegn_core::fsperm::restrict_dir_to_owner(&machine0).unwrap();
        std::fs::create_dir(&dir).unwrap();
        match thegn_core::fsperm::set_mode_for_test(&dir, 0o755) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("fixture mode: {error}"),
        }

        store_in(root.path(), &sample()).unwrap();

        assert!(
            thegn_core::fsperm::mode_bits(&dir)
                .unwrap()
                .is_none_or(|bits| bits == 0o700)
        );
    }

    #[test]
    fn load_refuses_a_symlinked_record() {
        let root = tempfile::tempdir().unwrap();
        let dir = dir_in(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.json");
        std::fs::write(&target, serde_json::to_vec(&sample()).unwrap()).unwrap();
        if cfg!(unix) {
            thegn_core::fsperm::create_symlink(&target, &dir.join("dev.json"), false).unwrap();
            assert!(load_in(root.path(), "dev").is_none());
        }
    }

    #[test]
    fn load_refuses_a_hard_linked_record() {
        if cfg!(unix) {
            let root = tempfile::tempdir().unwrap();
            let record = sample();
            store_in(root.path(), &record).unwrap();
            let path = dir_in(root.path()).join("dev.json");
            assert_eq!(load_in(root.path(), "dev"), Some(record));
            std::fs::hard_link(&path, dir_in(root.path()).join("other.json")).unwrap();
            assert!(load_in(root.path(), "dev").is_none());
        }
    }

    #[test]
    fn load_treats_corrupt_or_wrong_name_as_unattested() {
        let root = tempfile::tempdir().unwrap();
        let dir = dir_in(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dev.json");
        std::fs::write(&path, b"{").unwrap();
        assert!(load_in(root.path(), "dev").is_none());
        let mut record = sample();
        record.vm_name = "other".to_string();
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(load_in(root.path(), "dev").is_none());
    }

    #[test]
    fn load_treats_legacy_attestation_version_as_unattested() {
        let root = tempfile::tempdir().unwrap();
        let dir = dir_in(root.path());
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = serde_json::json!({
            "version": 1,
            "vm_name": "dev",
            "vm_id": "vm-1",
            "flake_identity": "tree:abc",
            "attested_at": 123
        });
        std::fs::write(dir.join("dev.json"), serde_json::to_vec(&legacy).unwrap()).unwrap();

        assert!(load_in(root.path(), "dev").is_none());
    }

    #[test]
    fn remove_is_idempotent() {
        let root = tempfile::tempdir().unwrap();
        store_in(root.path(), &sample()).unwrap();
        remove_in(root.path(), "dev").unwrap();
        remove_in(root.path(), "dev").unwrap();
        assert!(load_in(root.path(), "dev").is_none());
    }

    #[test]
    fn remove_without_an_attest_directory_is_ok_and_creates_nothing() {
        let root = tempfile::tempdir().unwrap();
        remove_in(root.path(), "dev").unwrap();
        assert!(std::fs::symlink_metadata(root.path().join("machine0")).is_err());
    }

    #[test]
    fn remove_does_not_change_existing_attest_directory_mode() {
        let root = tempfile::tempdir().unwrap();
        let machine0 = root.path().join("machine0");
        let dir = machine0.join("attest");
        std::fs::create_dir(&machine0).unwrap();
        thegn_core::fsperm::restrict_dir_to_owner(&machine0).unwrap();
        std::fs::create_dir(&dir).unwrap();
        match thegn_core::fsperm::set_mode_for_test(&dir, 0o755) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("fixture mode: {error}"),
        }

        remove_in(root.path(), "dev").unwrap();

        assert_eq!(thegn_core::fsperm::mode_bits(&dir).unwrap(), Some(0o755));
    }

    #[test]
    fn remove_refuses_a_symlinked_attest_directory_without_touching_victim() {
        let root = tempfile::tempdir().unwrap();
        let machine0 = root.path().join("machine0");
        let dir = machine0.join("attest");
        let victim = root.path().join("victim");
        std::fs::create_dir(&machine0).unwrap();
        thegn_core::fsperm::restrict_dir_to_owner(&machine0).unwrap();
        std::fs::create_dir(&victim).unwrap();
        std::fs::write(victim.join("dev.json"), b"victim").unwrap();
        if let Err(error) = thegn_core::fsperm::create_symlink(&victim, &dir, true) {
            assert!(
                matches!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
                ),
                "unexpected symlink fixture error: {error}"
            );
            return;
        }

        assert!(remove_in(root.path(), "dev").is_err());
        assert_eq!(std::fs::read(victim.join("dev.json")).unwrap(), b"victim");
    }

    #[test]
    fn remove_refuses_a_symlinked_machine0_directory_without_touching_victim() {
        let root = tempfile::tempdir().unwrap();
        let victim = root.path().join("victim");
        std::fs::create_dir_all(victim.join("attest")).unwrap();
        std::fs::write(victim.join("attest").join("dev.json"), b"victim").unwrap();
        if let Err(error) =
            thegn_core::fsperm::create_symlink(&victim, &root.path().join("machine0"), true)
        {
            assert!(
                matches!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
                ),
                "unexpected symlink fixture error: {error}"
            );
            return;
        }

        assert!(remove_in(root.path(), "dev").is_err());
        assert_eq!(
            std::fs::read(victim.join("attest").join("dev.json")).unwrap(),
            b"victim"
        );
    }

    #[test]
    fn store_replaces_an_existing_record_and_leaves_no_temporary() {
        // Positive control: this behavior also holds with the path writer at the base.
        let root = tempfile::tempdir().unwrap();
        let first = sample();
        store_in(root.path(), &first).unwrap();
        let mut second = first;
        second.attested_at += 1;

        store_in(root.path(), &second).unwrap();

        assert_eq!(load_in(root.path(), "dev"), Some(second));
        let dir = dir_in(root.path());
        let mode = thegn_core::fsperm::mode_bits(&dir).unwrap();
        assert!(mode.is_none_or(|bits| bits == 0o700));
        let entries = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0], std::ffi::OsString::from("dev.json"));
    }
}
