//! Durable intent records for machine0 creates.
//!
//! A record means a create may have reached the provider, including when its
//! response or readiness result was lost. It remains on every ambiguous outcome
//! and is retired only after correlated acceptance plus complete inventory
//! visibility, a terminal refusal, or confirmed destroy.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct PendingCreate {
    pub(super) scope: String,
    pub(super) name: String,
    pub(super) generation: String,
    pub(super) request_id: u64,
    #[serde(default)]
    pub(super) accepted: bool,
    pub(super) created_at: u64,
    pub(super) owner_pid: u32,
}

fn next_ids() -> Result<(String, u64)> {
    let mut bytes = [0_u8; 24];
    getrandom::fill(&mut bytes).context("machine0: generate pending create identifiers")?;
    let generation = thegn_core::util::hex_lower(bytes);
    let request_id = u64::from_be_bytes(
        bytes[16..24]
            .try_into()
            .map_err(|_| anyhow::anyhow!("machine0: invalid random request id bytes"))?,
    );
    Ok((generation, request_id))
}

fn entry_name(scope: &str, name: &str) -> String {
    format!("{scope}--{name}.json")
}

/// Write a scoped pending intent atomically and owner-only. Its filename scopes
/// inventory counting; the record carries the operation generation and request
/// id needed to correlate an interrupted create.
pub(super) fn record_at(registry: &Path, scope: &str, name: &str) -> Result<PendingCreate> {
    crate::vps::registry::checked_name(name)?;
    if scope.len() != 64 || !scope.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        anyhow::bail!("machine0: invalid pending create scope");
    }
    let pending_dir = crate::vps::registry::ensure_machine0_pending_dir_at(registry)?;
    let (generation, request_id) = next_ids()?;
    let filename = entry_name(scope, name);
    anyhow::ensure!(
        !pending_dir
            .file_names()?
            .iter()
            .any(|entry| entry.to_str() == Some(filename.as_str())),
        "machine0: unresolved create generation already exists for {name}"
    );
    let record = PendingCreate {
        scope: scope.to_string(),
        name: name.to_string(),
        generation,
        request_id,
        accepted: false,
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs()),
        owner_pid: std::process::id(),
    };
    let bytes = serde_json::to_vec(&record).context("machine0: serialize pending create record")?;
    pending_dir
        .write_owner_only_atomic(&filename, &bytes)
        .context("machine0: write pending create record")?;
    Ok(record)
}

/// Read and validate the exact scoped record. Corrupt records are errors so
/// callers cannot adopt or retire them based on a filename alone.
pub(super) fn read_at(registry: &Path, scope: &str, name: &str) -> Result<Option<PendingCreate>> {
    crate::vps::registry::checked_name(name)?;
    let Some(directory) = crate::vps::registry::open_machine0_pending_dir_at(registry)? else {
        return Ok(None);
    };
    let filename = entry_name(scope, name);
    let Some(bytes) = directory
        .read_regular(&filename, 64 * 1024)
        .context("machine0: read pending create record")?
    else {
        return Ok(None);
    };
    let record: PendingCreate =
        serde_json::from_slice(&bytes).context("machine0: pending create record is corrupt")?;
    anyhow::ensure!(
        record.scope == scope && record.name == name,
        "machine0: pending create record identity mismatch"
    );
    anyhow::ensure!(
        record.generation.len() == 48
            && record
                .generation
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "machine0: pending create record has an invalid generation"
    );
    Ok(Some(record))
}

/// Retire only the generation observed by the caller. Must be called while the
/// shared machine0 create lock is held.
pub(super) fn remove_generation_at(
    registry: &Path,
    scope: &str,
    name: &str,
    generation: &str,
) -> Result<bool> {
    let Some(record) = read_at(registry, scope, name)? else {
        return Ok(false);
    };
    if record.generation != generation {
        return Ok(false);
    }
    remove_at(registry, scope, name)?;
    Ok(true)
}

/// Persist the fact that the provider returned a response correlated to this
/// generation's request id. This is the ownership evidence required for later
/// adoption; a same-name inventory row alone is insufficient.
pub(super) fn mark_accepted_at(
    registry: &Path,
    scope: &str,
    name: &str,
    generation: &str,
) -> Result<bool> {
    let Some(mut record) = read_at(registry, scope, name)? else {
        return Ok(false);
    };
    if record.generation != generation {
        return Ok(false);
    }
    record.accepted = true;
    let bytes =
        serde_json::to_vec(&record).context("machine0: serialize accepted create record")?;
    let directory = crate::vps::registry::ensure_machine0_pending_dir_at(registry)?;
    directory
        .write_owner_only_atomic(&entry_name(scope, name), &bytes)
        .context("machine0: persist accepted create record")?;
    Ok(true)
}

/// Remove the record; an absent record (or absent directory) is Ok.
pub(super) fn remove_at(registry: &Path, scope: &str, name: &str) -> Result<()> {
    crate::vps::registry::checked_name(name)?;
    if scope.len() != 64 || !scope.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        anyhow::bail!("machine0: invalid pending create scope");
    }
    let Some(pending_dir) = crate::vps::registry::open_machine0_pending_dir_at(registry)? else {
        return Ok(());
    };
    pending_dir
        .remove_file(&entry_name(scope, name))
        .context("machine0: remove pending create record")?;
    Ok(())
}

/// Explicitly reconcile an old `<name>.json` pending file. Ordinary scoped
/// lifecycle cleanup never calls this because the legacy file has no account
/// identity or generation to prove ownership.
pub(super) fn reconcile_legacy_at(registry: &Path, name: &str) -> Result<()> {
    crate::vps::registry::checked_name(name)?;
    let Some(directory) = crate::vps::registry::open_machine0_pending_dir_at(registry)? else {
        return Ok(());
    };
    directory
        .remove_file(&format!("{name}.json"))
        .map(|_| ())
        .context("machine0: reconcile legacy pending create record")
}

/// Every valid pending filename, even if its contents cannot be read or parsed.
/// Non-JSON entries are skipped; a `.json` entry with an invalid name stem is
/// foreign and ignored.
pub(super) fn names_at(registry: &Path, scope: &str) -> Result<Vec<String>> {
    if scope.len() != 64 || !scope.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        anyhow::bail!("machine0: invalid pending create scope");
    }
    let Some(pending_dir) = crate::vps::registry::open_machine0_pending_dir_at(registry)? else {
        return Ok(Vec::new());
    };
    let mut names = pending_dir
        .file_names()
        .context("machine0: list pending create records")?
        .into_iter()
        .filter_map(|entry| {
            let path = Path::new(&entry);
            if path.extension().is_none_or(|extension| extension != "json") {
                return None;
            }
            let stem = path.file_stem()?.to_str()?;
            if let Some(name) = stem.strip_prefix(&format!("{scope}--")) {
                return crate::vps::registry::checked_name(name)
                    .ok()
                    .map(str::to_owned);
            }
            // Pre-scope records carry no trustworthy account identity. Keep
            // counting them in every scope until explicit reconciliation.
            crate::vps::registry::checked_name(stem)
                .ok()
                .map(str::to_owned)
        })
        .collect::<Vec<_>>();
    names.sort_unstable();
    Ok(names)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Admission {
    Create,
    Adopt,
    Unresolved,
}

#[cfg(test)]
mod tests {
    use super::{
        names_at, read_at, reconcile_legacy_at, record_at, remove_at, remove_generation_at,
    };

    const SCOPE: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn record_list_remove_roundtrip_is_owner_only() {
        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("vps");

        let record = record_at(&registry, SCOPE, "dev").unwrap();
        record_at(&registry, SCOPE, "web").unwrap();

        assert_eq!(
            names_at(&registry, SCOPE).unwrap(),
            vec!["dev".to_string(), "web".to_string()]
        );
        let record_path = registry
            .join(crate::vps::registry::MACHINE0_PENDING_DIR)
            .join(format!("{SCOPE}--dev.json"));
        assert_eq!(record.scope, SCOPE);
        assert_eq!(record.generation.len(), 48);
        assert!(!record.accepted);
        assert_ne!(record.owner_pid, 0);
        let next = record_at(&registry, SCOPE, "another").unwrap();
        assert_ne!(record.request_id, next.request_id);
        if let Some(mode) = thegn_core::fsperm::mode_bits(&record_path).unwrap() {
            assert_eq!(mode & 0o777, 0o600);
        }

        remove_at(&registry, SCOPE, "dev").unwrap();
        assert_eq!(
            names_at(&registry, SCOPE).unwrap(),
            vec!["another".to_string(), "web".to_string()]
        );
        remove_at(&registry, SCOPE, "absent").unwrap();
    }

    #[test]
    fn an_unparsable_pending_record_still_counts() {
        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("vps");
        let pending_dir = crate::vps::registry::ensure_machine0_pending_dir_at(&registry).unwrap();
        std::fs::write(pending_dir.path().join("broken.json"), b"{").unwrap();
        std::fs::write(pending_dir.path().join("tmp-record"), b"ignored").unwrap();

        assert_eq!(
            names_at(&registry, SCOPE).unwrap(),
            vec!["broken".to_string()]
        );
    }

    #[test]
    fn legacy_scoped_name_is_counted_as_an_unscoped_reservation() {
        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("vps");
        let pending_dir = crate::vps::registry::ensure_machine0_pending_dir_at(&registry).unwrap();
        std::fs::write(pending_dir.path().join("team--dev.json"), b"{").unwrap();

        assert_eq!(
            names_at(&registry, SCOPE).unwrap(),
            vec!["team--dev".to_string()]
        );
        reconcile_legacy_at(&registry, "team--dev").unwrap();
        assert!(names_at(&registry, SCOPE).unwrap().is_empty());
    }

    #[test]
    fn publication_refuses_to_replace_an_unresolved_generation() {
        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("vps");
        let original = record_at(&registry, SCOPE, "dev").unwrap();

        assert!(record_at(&registry, SCOPE, "dev").is_err());
        assert_eq!(read_at(&registry, SCOPE, "dev").unwrap(), Some(original));
    }

    #[test]
    fn stale_generation_cannot_retire_a_replacement_intent() {
        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("vps");
        let original = record_at(&registry, SCOPE, "dev").unwrap();
        remove_at(&registry, SCOPE, "dev").unwrap();
        let replacement = record_at(&registry, SCOPE, "dev").unwrap();

        assert!(!remove_generation_at(&registry, SCOPE, "dev", &original.generation).unwrap());
        assert_eq!(read_at(&registry, SCOPE, "dev").unwrap(), Some(replacement));
    }

    #[test]
    fn pending_intents_are_isolated_by_provider_account_scope() {
        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("vps");
        let other_scope = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

        record_at(&registry, SCOPE, "same-name").unwrap();
        record_at(&registry, other_scope, "other-name").unwrap();

        assert_eq!(
            names_at(&registry, SCOPE).unwrap(),
            vec!["same-name".to_string()]
        );
        assert_eq!(
            names_at(&registry, other_scope).unwrap(),
            vec!["other-name".to_string()]
        );
    }

    #[test]
    fn an_unavailable_pending_store_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("not-a-directory");
        std::fs::write(&registry, b"unavailable").unwrap();

        assert!(names_at(&registry, SCOPE).is_err());
    }

    #[test]
    fn an_absent_pending_dir_lists_nothing() {
        let root = tempfile::tempdir().unwrap();
        assert!(names_at(root.path(), SCOPE).unwrap().is_empty());
    }

    #[test]
    fn record_at_refuses_an_invalid_name() {
        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("vps");

        assert!(record_at(&registry, SCOPE, "../x").is_err());
        assert!(!registry.exists());
    }
}
