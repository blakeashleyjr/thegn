use std::io::Read;
use std::path::Path;

use anyhow::{Context, bail};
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
    candidate: &str,
    verify_candidate: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<String> {
    let state_home = thegn_core::util::xdg_state_home();
    let directory = thegn_core::fsperm::ensure_private_dir_beneath(
        &state_home,
        Path::new("thegn/vps/provider-identities"),
    )
    .context("open private provider identity registry")?;
    resolve_or_reserve_at(&directory, key, candidate, verify_candidate)
}

fn resolve_or_reserve_at(
    directory: &thegn_core::fsperm::PrivateDir,
    key: IdentityKey,
    candidate: &str,
    verify_candidate: impl FnOnce() -> anyhow::Result<()>,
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

    verify_candidate().context("provider-local candidate ownership evidence is unavailable")?;
    ensure_reservation(&index, candidate, &digest)?;
    index.markers.push(Marker {
        key,
        provider_id: candidate.to_owned(),
    });
    index.reservations.push(Reservation {
        provider_id: candidate.to_owned(),
        key_digest: digest,
    });
    let bytes = serde_json::to_vec(&index).context("serialize provider identity index")?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_INDEX_BYTES,
        "provider identity index would exceed the size limit"
    );
    directory
        .write_owner_only_atomic(INDEX, &bytes)
        .context("atomically publish provider identity marker and reservation")?;
    Ok(candidate.to_owned())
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
            marker.key.derivation_version == VERSION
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
            resolve_or_reserve_at(&directory, key("/synthetic/worktree"), "candidate", || Ok(
                ()
            ))
            .unwrap(),
            "candidate"
        );
        assert_eq!(
            resolve_or_reserve_at(
                &directory,
                key("/synthetic/worktree"),
                "changed-candidate",
                || bail!("existing marker should bypass evidence"),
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
        resolve_or_reserve_at(&directory, key("/synthetic/one"), "same-id", || Ok(())).unwrap();
        let error = resolve_or_reserve_at(&directory, key("/synthetic/two"), "same-id", || Ok(()))
            .unwrap_err();
        assert!(format!("{error:#}").contains("reserved by a different exact owner"));
    }

    #[test]
    fn missing_evidence_and_corrupt_marker_fail_closed() {
        let root = tempfile::tempdir().unwrap();
        let directory =
            thegn_core::fsperm::ensure_private_dir_beneath(root.path(), Path::new("identity"))
                .unwrap();
        let error =
            resolve_or_reserve_at(&directory, key("/synthetic/worktree"), "candidate", || {
                bail!("missing owner authority")
            })
            .unwrap_err();
        assert!(format!("{error:#}").contains("ownership evidence is unavailable"));
        directory
            .write_owner_only_atomic(INDEX, b"not-json")
            .unwrap();
        let error =
            resolve_or_reserve_at(&directory, key("/synthetic/worktree"), "candidate", || {
                Ok(())
            })
            .unwrap_err();
        assert!(format!("{error:#}").contains("parse provider identity index"));
    }
}
