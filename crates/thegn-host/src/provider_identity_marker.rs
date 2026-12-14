use std::io::Read;
use std::path::Path;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const INDEX: &str = "identity-index.json";
const LOCK: &str = ".identity-index.lock";
const VERSION: u32 = 1;
const MAX_INDEX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct IdentityKey {
    pub(crate) derivation_version: u32,
    pub(crate) worktree_path: String,
    pub(crate) provider_kind: String,
    pub(crate) account_fingerprint: String,
    pub(crate) identity_template: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    version: u32,
    markers: Vec<Marker>,
    reservations: Vec<Reservation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Marker {
    key: IdentityKey,
    provider_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Reservation {
    provider_id: String,
    key_digest: String,
}

pub(crate) fn resolve_or_reserve(
    key: IdentityKey,
    legacy_key: IdentityKey,
    candidate: &str,
    legacy_candidate: &str,
    verify_candidate: impl Fn(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<String> {
    resolve_or_reserve_with_legacy_marker_check(
        key,
        legacy_key,
        candidate,
        legacy_candidate,
        false,
        verify_candidate,
    )
}

pub(crate) fn resolve_or_reserve_native(
    key: IdentityKey,
    legacy_key: IdentityKey,
    candidate: &str,
    legacy_candidate: &str,
    verify_candidate: impl Fn(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<String> {
    resolve_or_reserve_with_legacy_marker_check(
        key,
        legacy_key,
        candidate,
        legacy_candidate,
        true,
        verify_candidate,
    )
}

fn resolve_or_reserve_with_legacy_marker_check(
    key: IdentityKey,
    legacy_key: IdentityKey,
    candidate: &str,
    legacy_candidate: &str,
    verify_legacy_marker: bool,
    verify_candidate: impl Fn(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<String> {
    let state_home = thegn_core::util::xdg_state_home();
    let directory = thegn_core::fsperm::ensure_private_dir_beneath(
        &state_home,
        Path::new("thegn/vps/provider-identities"),
    )
    .context("open private provider identity registry")?;
    resolve_or_reserve_at_checked(
        &directory,
        key,
        legacy_key,
        candidate,
        legacy_candidate,
        verify_legacy_marker,
        verify_candidate,
    )
}

#[cfg(test)]
fn resolve_or_reserve_at(
    directory: &thegn_core::fsperm::PrivateDir,
    key: IdentityKey,
    legacy_key: IdentityKey,
    candidate: &str,
    legacy_candidate: &str,
    verify_candidate: impl Fn(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<String> {
    resolve_or_reserve_at_checked(
        directory,
        key,
        legacy_key,
        candidate,
        legacy_candidate,
        false,
        verify_candidate,
    )
}

fn resolve_or_reserve_at_checked(
    directory: &thegn_core::fsperm::PrivateDir,
    key: IdentityKey,
    legacy_key: IdentityKey,
    candidate: &str,
    legacy_candidate: &str,
    verify_legacy_marker: bool,
    verify_candidate: impl Fn(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<String> {
    thegn_core::envbuild::ProviderId::parse(candidate)
        .map_err(|_| anyhow::anyhow!("provider identity candidate is not canonical"))?;
    let lock = directory
        .open_or_create_regular_nofollow(LOCK)
        .context("open provider identity publication lock")?;
    lock.lock().context("lock provider identity publication")?;

    let mut index = read_index(directory)?;
    let digest = key_digest(&key)?;
    let matches = index
        .markers
        .iter()
        .filter(|marker| marker.key == key)
        .collect::<Vec<_>>();
    anyhow::ensure!(
        matches.len() <= 1,
        "provider identity marker is ambiguous for this exact owner"
    );
    if let Some(marker) = matches.first() {
        ensure_reservation(&index, &marker.provider_id, &digest)?;
        return Ok(marker.provider_id.clone());
    }

    // Upgrade an existing v1 marker in place. The reserved provider ID remains
    // authoritative, so its sandbox name does not change during migration.
    let legacy_matches = index
        .markers
        .iter()
        .enumerate()
        .filter(|(_, marker)| marker.key == legacy_key)
        .map(|(position, _)| position)
        .collect::<Vec<_>>();
    anyhow::ensure!(
        legacy_matches.len() <= 1,
        "legacy provider identity marker is ambiguous for this exact owner"
    );
    if let Some(position) = legacy_matches.first().copied()
        && (!verify_legacy_marker
            || verify_candidate(&index.markers[position].provider_id)
                .context("legacy marker ownership evidence is unavailable")?)
    {
        let provider_id = index.markers[position].provider_id.clone();
        let old_digest = key_digest(&legacy_key)?;
        let new_digest = key_digest(&key)?;
        let reservation = index
            .reservations
            .iter_mut()
            .find(|reservation| reservation.provider_id == provider_id)
            .context("legacy marker has no canonical reservation")?;
        anyhow::ensure!(
            reservation.key_digest == old_digest,
            "legacy marker reservation does not match its owner"
        );
        reservation.key_digest = new_digest;
        index.markers[position].key = key;
        write_index(directory, &index)?;
        return Ok(provider_id);
    }

    let selected = if legacy_candidate != candidate
        && verify_candidate(legacy_candidate)
            .context("legacy provider-local ownership evidence is unavailable")?
    {
        legacy_candidate
    } else {
        let _ = verify_candidate(candidate)
            .context("provider-local candidate ownership evidence is unavailable")?;
        candidate
    };
    ensure_reservation(&index, selected, &digest)?;
    index.markers.push(Marker {
        key,
        provider_id: selected.to_owned(),
    });
    index.reservations.push(Reservation {
        provider_id: selected.to_owned(),
        key_digest: digest,
    });
    write_index(directory, &index)?;
    Ok(selected.to_owned())
}

fn write_index(directory: &thegn_core::fsperm::PrivateDir, index: &Index) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(&index).context("serialize provider identity index")?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_INDEX_BYTES,
        "provider identity index would exceed the size limit"
    );
    directory
        .write_owner_only_atomic(INDEX, &bytes)
        .context("atomically publish provider identity marker and reservation")?;
    Ok(())
}

fn ensure_reservation(index: &Index, provider_id: &str, key_digest: &str) -> anyhow::Result<()> {
    let matches = index
        .reservations
        .iter()
        .filter(|reservation| reservation.provider_id == provider_id)
        .collect::<Vec<_>>();
    anyhow::ensure!(
        matches.len() <= 1,
        "canonical provider id {provider_id} has ambiguous reservations"
    );
    if let Some(reservation) = matches.first() {
        anyhow::ensure!(
            reservation.key_digest == key_digest,
            "canonical provider id {provider_id} is reserved by a different exact owner"
        );
    }
    Ok(())
}

fn read_index(directory: &thegn_core::fsperm::PrivateDir) -> anyhow::Result<Index> {
    if !directory
        .entry_exists_nofollow(INDEX)
        .context("inspect provider identity index")?
    {
        return Ok(Index {
            version: VERSION,
            ..Index::default()
        });
    }
    let mut file = directory
        .open_regular_nofollow(INDEX)
        .context("open provider identity index without following links")?;
    let metadata = file.metadata().context("inspect provider identity index")?;
    anyhow::ensure!(
        metadata.len() <= MAX_INDEX_BYTES,
        "provider identity index exceeds the size limit"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: geteuid has no preconditions and returns the calling user id.
        anyhow::ensure!(
            metadata.uid() == unsafe { libc::geteuid() }
                && metadata.permissions().mode() & 0o077 == 0,
            "provider identity index is not an owner-only file owned by this user"
        );
    }
    #[cfg(windows)]
    anyhow::ensure!(
        crate::platform::is_owner_only(&directory.path().join(INDEX)),
        "provider identity index is not an owner-only file"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.read_to_end(&mut bytes)
        .context("read provider identity index")?;
    let index: Index = serde_json::from_slice(&bytes).context("parse provider identity index")?;
    anyhow::ensure!(
        index.version == VERSION,
        "unsupported provider identity index version {}",
        index.version
    );
    for marker in &index.markers {
        anyhow::ensure!(
            matches!(marker.key.derivation_version, 1 | 2)
                && !marker.key.worktree_path.is_empty()
                && !marker.key.provider_kind.is_empty()
                && !marker.key.account_fingerprint.is_empty()
                && thegn_core::envbuild::ProviderId::parse(&marker.provider_id).is_ok(),
            "provider identity index contains an invalid marker"
        );
    }
    for reservation in &index.reservations {
        anyhow::ensure!(
            thegn_core::envbuild::ProviderId::parse(&reservation.provider_id).is_ok()
                && reservation.key_digest.len() == 64,
            "provider identity index contains an invalid reservation"
        );
    }
    validate_index(&index)?;
    Ok(index)
}

fn validate_index(index: &Index) -> anyhow::Result<()> {
    for (position, marker) in index.markers.iter().enumerate() {
        anyhow::ensure!(
            !index.markers[..position]
                .iter()
                .any(|previous| previous.key == marker.key),
            "provider identity index repeats an exact owner marker"
        );
        let digest = key_digest(&marker.key)?;
        let matches = index
            .reservations
            .iter()
            .filter(|reservation| reservation.provider_id == marker.provider_id)
            .collect::<Vec<_>>();
        anyhow::ensure!(
            matches.len() == 1 && matches[0].key_digest == digest,
            "provider identity marker is missing its matching canonical reservation"
        );
    }
    for (position, reservation) in index.reservations.iter().enumerate() {
        anyhow::ensure!(
            !index.reservations[..position]
                .iter()
                .any(|previous| previous.provider_id == reservation.provider_id),
            "provider identity index repeats a canonical name reservation"
        );
        anyhow::ensure!(
            index.markers.iter().any(|marker| {
                marker.provider_id == reservation.provider_id
                    && key_digest(&marker.key).is_ok_and(|digest| digest == reservation.key_digest)
            }),
            "provider identity index contains an unbound canonical reservation"
        );
    }
    Ok(())
}

fn key_digest(key: &IdentityKey) -> anyhow::Result<String> {
    let bytes = serde_json::to_vec(key).context("serialize provider identity owner key")?;
    Ok(Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;

    fn key(worktree_path: &str) -> IdentityKey {
        IdentityKey {
            derivation_version: VERSION,
            worktree_path: worktree_path.into(),
            provider_kind: "fly".into(),
            account_fingerprint: "acct1-synthetic".into(),
            identity_template: "{repo}-{worktree}".into(),
        }
    }

    #[test]
    fn marker_and_reservation_are_published_together_and_stable() {
        let root = tempfile::tempdir().unwrap();
        let directory =
            thegn_core::fsperm::ensure_private_dir_beneath(root.path(), Path::new("identity"))
                .unwrap();
        assert_eq!(
            resolve_or_reserve_at(
                &directory,
                key("/synthetic/worktree"),
                key("/synthetic/worktree"),
                "candidate",
                "legacy-candidate",
                |_| Ok(false),
            )
            .unwrap(),
            "candidate"
        );
        assert_eq!(
            resolve_or_reserve_at(
                &directory,
                key("/synthetic/worktree"),
                key("/synthetic/worktree"),
                "changed-candidate",
                "legacy-candidate",
                |_| bail!("existing marker should bypass evidence"),
            )
            .unwrap(),
            "candidate"
        );
        let index = read_index(&directory).unwrap();
        assert_eq!(index.markers.len(), 1);
        assert_eq!(index.reservations.len(), 1);
    }

    #[test]
    fn canonical_name_reservation_rejects_a_different_owner() {
        let root = tempfile::tempdir().unwrap();
        let directory =
            thegn_core::fsperm::ensure_private_dir_beneath(root.path(), Path::new("identity"))
                .unwrap();
        resolve_or_reserve_at(
            &directory,
            key("/synthetic/one"),
            key("/synthetic/one"),
            "same-id",
            "old-id",
            |_| Ok(false),
        )
        .unwrap();
        let error = resolve_or_reserve_at(
            &directory,
            key("/synthetic/two"),
            key("/synthetic/two"),
            "same-id",
            "old-id",
            |_| Ok(false),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("reserved by a different exact owner"));
    }

    #[test]
    fn legacy_marker_and_proven_legacy_id_are_adopted_without_renaming() {
        let root = tempfile::tempdir().unwrap();
        let directory =
            thegn_core::fsperm::ensure_private_dir_beneath(root.path(), Path::new("identity"))
                .unwrap();
        let legacy_key = key("/synthetic/worktree");
        resolve_or_reserve_at(
            &directory,
            legacy_key.clone(),
            legacy_key.clone(),
            "old-id",
            "old-id",
            |_| Ok(true),
        )
        .unwrap();
        let current_key = IdentityKey {
            derivation_version: 2,
            ..legacy_key.clone()
        };
        assert_eq!(
            resolve_or_reserve_at(
                &directory,
                current_key.clone(),
                legacy_key.clone(),
                "new-id",
                "old-id",
                |_| bail!("existing marker must remain authoritative"),
            )
            .unwrap(),
            "old-id"
        );
        let migrated = read_index(&directory).unwrap();
        assert_eq!(migrated.markers[0].key, current_key);

        let second_legacy_key = IdentityKey {
            worktree_path: "/synthetic/second".into(),
            ..legacy_key
        };
        let second_key = IdentityKey {
            derivation_version: 2,
            ..second_legacy_key.clone()
        };
        assert_eq!(
            resolve_or_reserve_at(
                &directory,
                second_key,
                second_legacy_key,
                "new-second-id",
                "old-second-id",
                |id| Ok(id == "old-second-id"),
            )
            .unwrap(),
            "old-second-id"
        );
    }

    #[cfg(unix)]
    #[test]
    fn lossy_legacy_id_is_adopted_only_for_its_native_worktree_owner() {
        let root = tempfile::tempdir().unwrap();
        let directory =
            thegn_core::fsperm::ensure_private_dir_beneath(root.path(), Path::new("identity"))
                .unwrap();
        use std::os::unix::ffi::OsStrExt;
        let worktree_a = Path::new(std::ffi::OsStr::from_bytes(b"/w/\xff/main"));
        let worktree_b = Path::new(std::ffi::OsStr::from_bytes(b"/w/\xfe/main"));
        assert_eq!(worktree_a.to_string_lossy(), worktree_b.to_string_lossy());
        let key_for = |path: &Path| {
            let encoded = path
                .as_os_str()
                .as_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            IdentityKey {
                derivation_version: 2,
                ..key(&format!("native-path-v1:{encoded}"))
            }
        };
        let owner_a = thegn_svc::vps::registry::worktree_owner(worktree_a.as_os_str().as_bytes());
        let owner_b = thegn_svc::vps::registry::worktree_owner(worktree_b.as_os_str().as_bytes());
        let key_a = key_for(worktree_a);
        let key_b = key_for(worktree_b);
        let old_marker_key = key(&worktree_a.to_string_lossy());
        let recorded_owner = owner_a.clone();
        resolve_or_reserve_at(
            &directory,
            old_marker_key.clone(),
            old_marker_key.clone(),
            "legacy-lossy-id",
            "legacy-lossy-id",
            |_| Ok(recorded_owner == owner_a),
        )
        .unwrap();

        let adopted = resolve_or_reserve_at_checked(
            &directory,
            key_a.clone(),
            old_marker_key.clone(),
            "new-a",
            "legacy-lossy-id",
            true,
            |candidate| Ok(candidate == "legacy-lossy-id" && recorded_owner == owner_a),
        )
        .unwrap();
        assert_eq!(adopted, "legacy-lossy-id");

        let second = resolve_or_reserve_at_checked(
            &directory,
            key_b,
            old_marker_key,
            "new-b",
            "legacy-lossy-id",
            true,
            |candidate| Ok(candidate == "legacy-lossy-id" && owner_b == owner_a),
        )
        .unwrap();
        assert_eq!(second, "new-b");
        assert_ne!(owner_a, owner_b);
    }

    #[test]
    fn missing_evidence_and_corrupt_marker_fail_closed() {
        let root = tempfile::tempdir().unwrap();
        let directory =
            thegn_core::fsperm::ensure_private_dir_beneath(root.path(), Path::new("identity"))
                .unwrap();
        let error = resolve_or_reserve_at(
            &directory,
            key("/synthetic/worktree"),
            key("/synthetic/worktree"),
            "candidate",
            "legacy-candidate",
            |_| bail!("missing owner authority"),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("ownership evidence is unavailable"));
        directory
            .write_owner_only_atomic(INDEX, b"not-json")
            .unwrap();
        let error = resolve_or_reserve_at(
            &directory,
            key("/synthetic/worktree"),
            key("/synthetic/worktree"),
            "candidate",
            "legacy-candidate",
            |_| Ok(false),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("parse provider identity index"));
    }
}
