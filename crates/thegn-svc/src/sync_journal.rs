//! Durable upload state for provider-backed worktree synchronization.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const JOURNAL_VERSION: u32 = 1;
pub const SSH_STAGING_VERSION: u32 = 1;

const MAX_ENTRY_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
/// Advisory lock serialising every journal write (and the read-modify-write in
/// [`set_state_at`]) across thegn processes.
const JOURNAL_LOCK: &str = ".journal.lock";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SyncState {
    Uploaded,
    Pulling,
    Failed { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncJournalEntry {
    pub version: u32,
    pub worktree: String,
    pub env_name: String,
    pub provider: String,
    pub sandbox: String,
    pub workdir: String,
    /// Path -> lowercase hex SHA-256 (the upload baseline,
    /// [`crate::provider::SyncBaseline`]).
    pub baseline: BTreeMap<String, String>,
    pub state: SyncState,
    pub uploaded_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Classification retained for an owned SSH staging attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshRetryClass {
    Retryable,
    Fatal,
}

/// Durable identity and retry policy for an SSH worktree staging transfer.
/// This is stored separately from provider pull-back records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshStagingEntry {
    pub version: u32,
    pub transfer_kind: SshTransferKind,
    pub worktree: String,
    pub target: String,
    pub staging_identity: String,
    pub retry_class: SshRetryClass,
    pub updated_at_ms: i64,
}

/// Transfer kind discriminator for versioned SSH journal records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshTransferKind {
    SshStaging,
}

/// Every readable journal entry plus the file names of entries that could not
/// be read (malformed, oversized, unsupported or not regular files).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncJournalView {
    pub entries: Vec<SyncJournalEntry>,
    pub unreadable: Vec<String>,
}

/// The canonical journal location: `$XDG_STATE_HOME/thegn/provider-sync`.
pub fn dir() -> PathBuf {
    thegn_core::util::xdg_state_home().join("thegn/provider-sync")
}

/// The on-disk path for one worktree's journal entry.
pub fn entry_path(directory: &Path, worktree: &str) -> PathBuf {
    directory.join(file_name(worktree))
}

/// Publish one SSH staging record without replacing a provider journal entry.
pub fn record_ssh_staging_at(directory: &Path, entry: &SshStagingEntry) -> Result<()> {
    let root = open_root(directory, true)?.ok_or_else(|| {
        anyhow::anyhow!("provider sync journal root was not opened after creation")
    })?;
    let _lock = lock_journal(&root)?;
    let bytes = serde_json::to_vec_pretty(entry).context("serialize SSH staging journal")?;
    root.write_owner_only_atomic(&ssh_file_name(&entry.worktree, &entry.target), &bytes)
        .context("publish SSH staging journal entry")?;
    Ok(())
}

/// Publish an initial staging record only when it does not replace another
/// attempt that already owns this target.
pub fn claim_ssh_staging_at(directory: &Path, entry: &SshStagingEntry) -> Result<()> {
    let root = open_root(directory, true)?.ok_or_else(|| {
        anyhow::anyhow!("provider sync journal root was not opened after creation")
    })?;
    let _lock = lock_journal(&root)?;
    let name = ssh_file_name(&entry.worktree, &entry.target);
    if let Some(current) = load_ssh_staging_in(&root, &name, &entry.worktree, &entry.target)?
        && current.staging_identity != entry.staging_identity
    {
        return Ok(());
    }
    write_ssh_staging_locked(&root, entry, &name)
}

/// Replace a staging owner after its remote destination claim succeeds.
pub fn record_ssh_staging_after_claim_at(directory: &Path, entry: &SshStagingEntry) -> Result<()> {
    let root = open_root(directory, true)?.ok_or_else(|| {
        anyhow::anyhow!("provider sync journal root was not opened after creation")
    })?;
    let _lock = lock_journal(&root)?;
    let name = ssh_file_name(&entry.worktree, &entry.target);
    write_ssh_staging_locked(&root, entry, &name)
}

/// Update retry classification only while this attempt still owns the target.
pub fn update_ssh_staging_owned_at(directory: &Path, entry: &SshStagingEntry) -> Result<bool> {
    let Some(root) = open_root(directory, false)? else {
        return Ok(false);
    };
    let _lock = lock_journal(&root)?;
    let name = ssh_file_name(&entry.worktree, &entry.target);
    let Some(current) = load_ssh_staging_in(&root, &name, &entry.worktree, &entry.target)? else {
        return Ok(false);
    };
    if current.staging_identity != entry.staging_identity {
        return Ok(false);
    }
    write_ssh_staging_locked(&root, entry, &name)?;
    Ok(true)
}

fn write_ssh_staging_locked(
    root: &thegn_core::fsperm::PrivateDir,
    entry: &SshStagingEntry,
    name: &str,
) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(entry).context("serialize SSH staging journal")?;
    root.write_owner_only_atomic(name, &bytes)
        .context("publish SSH staging journal entry")?;
    Ok(())
}

/// Load one SSH staging record; provider records remain accessible via `load_at`.
pub fn load_ssh_staging_at(
    directory: &Path,
    worktree: &str,
    target: &str,
) -> Result<Option<SshStagingEntry>> {
    let Some(root) = open_root(directory, false)? else {
        return Ok(None);
    };
    let name = ssh_file_name(worktree, target);
    let file = match root.open_regular_nofollow(&name) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("open SSH staging journal {name}"));
        }
    };
    load_ssh_staging_file(file, &name, worktree, target).map(Some)
}

fn load_ssh_staging_in(
    root: &thegn_core::fsperm::PrivateDir,
    name: &str,
    worktree: &str,
    target: &str,
) -> Result<Option<SshStagingEntry>> {
    let file = match root.open_regular_nofollow(name) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("open SSH staging journal {name}"));
        }
    };
    load_ssh_staging_file(file, name, worktree, target).map(Some)
}

fn load_ssh_staging_file(
    file: std::fs::File,
    name: &str,
    worktree: &str,
    target: &str,
) -> Result<SshStagingEntry> {
    let mut bytes = Vec::new();
    file.take((MAX_ENTRY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read SSH staging journal entry {name}"))?;
    anyhow::ensure!(
        bytes.len() <= MAX_ENTRY_BYTES,
        "SSH staging journal entry {name} is oversized"
    );
    let entry: SshStagingEntry = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse SSH staging journal entry {name}"))?;
    anyhow::ensure!(
        entry.version == SSH_STAGING_VERSION,
        "SSH staging journal entry {name} has unsupported version {}",
        entry.version
    );
    anyhow::ensure!(
        entry.worktree == worktree,
        "SSH staging journal entry names another worktree"
    );
    anyhow::ensure!(
        entry.target == target,
        "SSH staging journal entry names another target"
    );
    anyhow::ensure!(
        entry.transfer_kind == SshTransferKind::SshStaging,
        "SSH staging journal entry has an unsupported transfer kind"
    );
    Ok(entry)
}

/// Remove one SSH staging record. Removing an absent root or record is successful.
pub fn remove_ssh_staging_at(directory: &Path, worktree: &str, target: &str) -> Result<bool> {
    let Some(root) = open_root(directory, false)? else {
        return Ok(false);
    };
    let _lock = lock_journal(&root)?;
    root.remove_file(&ssh_file_name(worktree, target))
        .context("remove SSH staging journal entry")
}

/// Remove a staging record only while the supplied attempt still owns it.
pub fn remove_ssh_staging_owned_at(
    directory: &Path,
    worktree: &str,
    target: &str,
    staging_identity: &str,
) -> Result<bool> {
    let Some(root) = open_root(directory, false)? else {
        return Ok(false);
    };
    let _lock = lock_journal(&root)?;
    let name = ssh_file_name(worktree, target);
    let Some(current) = load_ssh_staging_in(&root, &name, worktree, target)? else {
        return Ok(false);
    };
    if current.staging_identity != staging_identity {
        return Ok(false);
    }
    root.remove_file(&name)
        .context("remove SSH staging journal entry")
}

/// Publish one journal entry atomically beneath an owner-only journal root.
pub fn record_at(directory: &Path, entry: &SyncJournalEntry) -> Result<()> {
    let root = open_root(directory, true)?.ok_or_else(|| {
        anyhow::anyhow!("provider sync journal root was not opened after creation")
    })?;
    let _lock = lock_journal(&root)?;
    write_locked(&root, entry)
}

/// Publish one entry. The caller holds the journal lock.
fn write_locked(root: &thegn_core::fsperm::PrivateDir, entry: &SyncJournalEntry) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(entry).context("serialize provider sync journal")?;
    root.write_owner_only_atomic(&file_name(&entry.worktree), &bytes)
        .context("publish provider sync journal entry")?;
    Ok(())
}

/// Take the journal's exclusive advisory lock (released when the file drops).
fn lock_journal(root: &thegn_core::fsperm::PrivateDir) -> Result<std::fs::File> {
    let lock = root
        .open_or_create_regular_nofollow(JOURNAL_LOCK)
        .context("open the provider sync journal lock")?;
    lock.lock().context("take the provider sync journal lock")?;
    Ok(lock)
}

/// Load one entry. Only an absent root or absent entry is reported as `None`;
/// malformed, unsupported, or mismatched entries are errors.
pub fn load_at(directory: &Path, worktree: &str) -> Result<Option<SyncJournalEntry>> {
    let Some(root) = open_root(directory, false)? else {
        return Ok(None);
    };
    load_in(&root, worktree)
}

fn load_in(
    root: &thegn_core::fsperm::PrivateDir,
    worktree: &str,
) -> Result<Option<SyncJournalEntry>> {
    let name = file_name(worktree);
    let mut file = match root.open_regular_nofollow(&name) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("open provider sync journal entry {name}"));
        }
    };
    let entry = read_entry(&mut file, &name)?;
    Ok(Some(validate_entry(entry, worktree)?))
}

/// Update only the state and update timestamp of an existing entry. The read
/// and the write happen under the journal lock, so a concurrent [`record_at`]
/// (a new upload baseline) is never overwritten with the entry read before it.
pub fn set_state_at(directory: &Path, worktree: &str, state: SyncState, now_ms: i64) -> Result<()> {
    set_state_with(directory, worktree, state, now_ms, || {})
}

fn set_state_with(
    directory: &Path,
    worktree: &str,
    state: SyncState,
    now_ms: i64,
    after_read: impl FnOnce(),
) -> Result<()> {
    let absent = || anyhow::anyhow!("provider sync journal entry is absent");
    let root = open_root(directory, false)?.ok_or_else(absent)?;
    let _lock = lock_journal(&root)?;
    let mut entry = load_in(&root, worktree)?.ok_or_else(absent)?;
    after_read();
    entry.state = state;
    entry.updated_at_ms = now_ms;
    write_locked(&root, &entry)
}

/// Remove one entry. Removing an absent root or entry is successful and returns
/// `false`.
pub fn remove_at(directory: &Path, worktree: &str) -> Result<bool> {
    let Some(root) = open_root(directory, false)? else {
        return Ok(false);
    };
    let _lock = lock_journal(&root)?;
    root.remove_file(&file_name(worktree))
        .context("remove provider sync journal entry")
}

/// Load every readable journal entry and name the unreadable ones, refusing an
/// unexpectedly large store. Only a root or directory traversal failure (or
/// too many entries) fails the whole listing.
pub fn list_at(directory: &Path) -> Result<SyncJournalView> {
    list_with_after_enumeration(directory, || {})
}

fn list_with_after_enumeration(
    directory: &Path,
    after_enumeration: impl FnOnce(),
) -> Result<SyncJournalView> {
    let Some(root) = open_root(directory, false)? else {
        return Ok(SyncJournalView::default());
    };
    let mut names = root
        .file_names()
        .context("list provider sync journal")?
        .into_iter()
        .filter_map(|name| {
            let name = name.to_str()?;
            if name.starts_with("ssh-") {
                return None;
            }
            Path::new(name)
                .extension()
                .is_some_and(|extension| extension == "json")
                .then_some(name.to_owned())
        })
        .collect::<Vec<_>>();
    anyhow::ensure!(
        names.len() <= MAX_ENTRIES,
        "provider sync journal contains more than {MAX_ENTRIES} entries"
    );
    names.sort_unstable();
    after_enumeration();

    let mut view = SyncJournalView::default();
    for name in names {
        let mut file = match root.open_regular_nofollow(&name) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                view.unreadable.push(name);
                continue;
            }
        };
        let entry = read_entry(&mut file, &name);
        match entry {
            Ok(entry) if file_name(&entry.worktree) == name => view.entries.push(entry),
            Ok(_) | Err(_) => view.unreadable.push(name),
        }
    }
    Ok(view)
}

pub fn baseline_to_hex(baseline: &crate::provider::SyncBaseline) -> BTreeMap<String, String> {
    baseline
        .iter()
        .map(|(path, digest)| (path.clone(), encode_hex(digest)))
        .collect()
}

pub fn baseline_from_hex(
    encoded: &BTreeMap<String, String>,
) -> Result<crate::provider::SyncBaseline> {
    encoded
        .iter()
        .map(|(path, value)| Ok((path.clone(), decode_digest(value)?)))
        .collect()
}

fn file_name(worktree: &str) -> String {
    let digest = Sha256::digest(worktree.as_bytes());
    format!("{}.json", encode_hex(&digest[..16]))
}

fn ssh_file_name(worktree: &str, target: &str) -> String {
    let digest = Sha256::digest([worktree.as_bytes(), b"\0", target.as_bytes()].concat());
    format!("ssh-{}.json", encode_hex(&digest[..16]))
}

fn open_root(directory: &Path, create: bool) -> Result<Option<thegn_core::fsperm::PrivateDir>> {
    if create {
        thegn_core::fsperm::ensure_private_dir(directory)
            .context("provider sync journal root is not an owned private directory")?;
        return thegn_core::fsperm::open_private_dir(directory)
            .map(Some)
            .context("provider sync journal root is not an owned private directory");
    }

    let metadata = match std::fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        !metadata.file_type().is_symlink()
            && metadata.is_dir()
            && thegn_core::fsperm::owned_by_current_user(&metadata),
        "provider sync journal root is not an owned real directory"
    );
    thegn_core::fsperm::restrict_dir_to_owner(directory)
        .context("provider sync journal root is not an owned private directory")?;
    thegn_core::fsperm::open_private_dir(directory)
        .map(Some)
        .context("provider sync journal root is not an owned private directory")
}

fn read_entry(file: &mut std::fs::File, name: &str) -> Result<SyncJournalEntry> {
    let mut bytes = Vec::new();
    file.take((MAX_ENTRY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read provider sync journal entry {name}"))?;
    anyhow::ensure!(
        bytes.len() <= MAX_ENTRY_BYTES,
        "provider sync journal entry {name} exceeds {MAX_ENTRY_BYTES} bytes"
    );
    let entry: SyncJournalEntry = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse provider sync journal entry {name}"))?;
    anyhow::ensure!(
        entry.version == JOURNAL_VERSION,
        "provider sync journal entry {name} has unsupported version {}",
        entry.version
    );
    Ok(entry)
}

fn validate_entry(entry: SyncJournalEntry, worktree: &str) -> Result<SyncJournalEntry> {
    anyhow::ensure!(
        entry.worktree == worktree,
        "provider sync journal entry names another worktree"
    );
    Ok(entry)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn decode_digest(value: &str) -> Result<[u8; 32]> {
    anyhow::ensure!(
        value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "sync baseline digest must be exactly 64 hexadecimal characters"
    );
    let mut digest = [0u8; 32];
    for (index, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        digest[index] = (hex_nibble(pair[0]) << 4) | hex_nibble(pair[1]);
    }
    Ok(digest)
}

fn hex_nibble(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => unreachable!("validated hexadecimal input"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(worktree: &str) -> SyncJournalEntry {
        SyncJournalEntry {
            version: JOURNAL_VERSION,
            worktree: worktree.to_owned(),
            env_name: "env-a".to_owned(),
            provider: "sprites".to_owned(),
            sandbox: "sandbox-a".to_owned(),
            workdir: "/workspace".to_owned(),
            baseline: BTreeMap::from([("src/lib.rs".to_owned(), "00".repeat(32))]),
            state: SyncState::Uploaded,
            uploaded_at_ms: 100,
            updated_at_ms: 100,
        }
    }

    fn write_raw(directory: &Path, worktree: &str, bytes: &[u8]) {
        let root = thegn_core::fsperm::open_private_dir(directory).unwrap();
        root.write_owner_only_atomic(&file_name(worktree), bytes)
            .unwrap();
    }

    #[test]
    fn sync_journal_round_trips_an_entry() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        let original = entry("/worktrees/a");

        record_at(temp.path(), &original).unwrap();

        assert_eq!(
            load_at(temp.path(), &original.worktree).unwrap(),
            Some(original)
        );
    }

    #[test]
    fn sync_journal_reads_a_pre_change_provider_record() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        let worktree = "/worktrees/legacy";
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        write_raw(
            temp.path(),
            worktree,
            br#"{"version":1,"worktree":"/worktrees/legacy","env_name":"env-a","provider":"sprites","sandbox":"sandbox-a","workdir":"/workspace","baseline":{"src/lib.rs":"0000000000000000000000000000000000000000000000000000000000000000"},"state":{"state":"uploaded"},"uploaded_at_ms":100,"updated_at_ms":100}"#,
        );

        let loaded = load_at(temp.path(), worktree).unwrap().unwrap();
        assert_eq!(loaded, entry(worktree));
    }

    #[test]
    fn ssh_staging_records_round_trip_without_replacing_provider_records() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        let provider = entry("/worktrees/a");
        record_at(temp.path(), &provider).unwrap();

        for retry_class in [SshRetryClass::Retryable, SshRetryClass::Fatal] {
            let ssh = SshStagingEntry {
                version: SSH_STAGING_VERSION,
                transfer_kind: SshTransferKind::SshStaging,
                worktree: provider.worktree.clone(),
                target: "ssh:build-host-1|sandbox-a".to_owned(),
                staging_identity: "sha256-attempt-identity".to_owned(),
                retry_class,
                updated_at_ms: 200,
            };
            record_ssh_staging_at(temp.path(), &ssh).unwrap();

            assert_eq!(
                load_ssh_staging_at(temp.path(), &provider.worktree, &ssh.target).unwrap(),
                Some(ssh)
            );
            assert_eq!(
                load_at(temp.path(), &provider.worktree).unwrap(),
                Some(provider.clone())
            );
        }

        assert_eq!(list_at(temp.path()).unwrap().entries, vec![provider]);
    }

    #[test]
    fn sync_journal_files_are_owner_only() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        let original = entry("/worktrees/a");

        record_at(temp.path(), &original).unwrap();

        assert!(
            thegn_core::fsperm::mode_bits(temp.path())
                .unwrap()
                .is_none_or(|mode| mode == 0o700)
        );
        assert!(
            thegn_core::fsperm::mode_bits(&temp.path().join(file_name(&original.worktree)))
                .unwrap()
                .is_none_or(|mode| mode == 0o600)
        );
    }

    #[test]
    fn sync_journal_refuses_a_symlinked_root() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        let link = temp.path().join("link");
        std::fs::create_dir(&real).unwrap();
        if let Err(error) = thegn_core::fsperm::create_symlink(&real, &link, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create test symlink: {error}");
        }

        assert!(record_at(&link, &entry("/worktrees/a")).is_err());
        assert!(real.read_dir().unwrap().next().is_none());
    }

    #[test]
    fn sync_journal_corrupt_entry_is_an_error_not_absent() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        let original = entry("/worktrees/a");
        record_at(temp.path(), &original).unwrap();
        write_raw(temp.path(), &original.worktree, b"{");

        assert!(load_at(temp.path(), &original.worktree).is_err());
    }

    #[test]
    fn sync_journal_wrong_worktree_is_an_error() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        let original = entry("/worktrees/a");
        let requested = "/worktrees/b";
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        write_raw(
            temp.path(),
            requested,
            &serde_json::to_vec(&original).unwrap(),
        );

        assert!(load_at(temp.path(), requested).is_err());
    }

    #[test]
    fn sync_journal_list_keeps_valid_entries_and_reports_mismatched_files() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let healthy = entry("/worktrees/healthy");
        let mut failed = entry("/worktrees/failed");
        failed.state = SyncState::Failed {
            reason: "offline".to_owned(),
        };
        record_at(temp.path(), &healthy).unwrap();
        record_at(temp.path(), &failed).unwrap();
        // The file for /worktrees/b holds /worktrees/a's entry: load_at,
        // set_state_at and remove_at for /worktrees/a never reach it.
        write_raw(
            temp.path(),
            "/worktrees/b",
            &serde_json::to_vec(&entry("/worktrees/a")).unwrap(),
        );

        let listing = list_at(temp.path()).unwrap();
        assert_eq!(listing.entries.len(), 2);
        assert!(listing.entries.contains(&healthy));
        assert!(listing.entries.contains(&failed));
        let listed_failed = listing
            .entries
            .iter()
            .find(|entry| entry.worktree == failed.worktree)
            .unwrap();
        assert!(matches!(&listed_failed.state, SyncState::Failed { .. }));
        assert_eq!(listing.unreadable, vec![file_name("/worktrees/b")]);
        assert_eq!(
            load_at(temp.path(), &failed.worktree).unwrap(),
            Some(failed)
        );
        assert!(entry_path(temp.path(), "/worktrees/b").is_file());
    }

    #[test]
    fn sync_journal_set_state_updates_only_state_and_time() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        let original = entry("/worktrees/a");
        record_at(temp.path(), &original).unwrap();

        set_state_at(
            temp.path(),
            &original.worktree,
            SyncState::Failed {
                reason: "network".to_owned(),
            },
            200,
        )
        .unwrap();
        let updated = load_at(temp.path(), &original.worktree).unwrap().unwrap();

        assert_eq!(updated.version, original.version);
        assert_eq!(updated.worktree, original.worktree);
        assert_eq!(updated.env_name, original.env_name);
        assert_eq!(updated.provider, original.provider);
        assert_eq!(updated.sandbox, original.sandbox);
        assert_eq!(updated.workdir, original.workdir);
        assert_eq!(updated.baseline, original.baseline);
        assert_eq!(updated.uploaded_at_ms, original.uploaded_at_ms);
        assert_eq!(
            updated.state,
            SyncState::Failed {
                reason: "network".into()
            }
        );
        assert_eq!(updated.updated_at_ms, 200);
    }

    #[test]
    fn sync_journal_remove_is_idempotent() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        let original = entry("/worktrees/a");
        record_at(temp.path(), &original).unwrap();

        assert!(remove_at(temp.path(), &original.worktree).unwrap());
        assert!(!remove_at(temp.path(), &original.worktree).unwrap());
        assert_eq!(load_at(temp.path(), &original.worktree).unwrap(), None);
    }

    #[test]
    fn sync_journal_list_is_bounded() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let root = thegn_core::fsperm::open_private_dir(temp.path()).unwrap();
        for index in 0..=MAX_ENTRIES {
            let mut current = entry(&format!("/worktrees/{index}"));
            current.baseline.clear();
            root.write_owner_only_atomic(
                &file_name(&current.worktree),
                &serde_json::to_vec(&current).unwrap(),
            )
            .unwrap();
        }

        assert!(list_at(temp.path()).is_err());
    }

    #[test]
    fn sync_journal_set_state_keeps_a_baseline_recorded_while_it_runs() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        let original = entry("/worktrees/a");
        record_at(temp.path(), &original).unwrap();
        let mut newer = original.clone();
        newer.baseline = BTreeMap::from([("src/new.rs".to_owned(), "11".repeat(32))]);
        newer.uploaded_at_ms = 150;
        newer.updated_at_ms = 150;

        let directory = temp.path().to_path_buf();
        let root = thegn_core::fsperm::open_private_dir(temp.path()).unwrap();
        let lock_probe = root.open_regular_nofollow(JOURNAL_LOCK).unwrap();
        let mut writer = None;
        let mut journal_lock_held_during_update = false;
        set_state_with(
            temp.path(),
            &original.worktree,
            SyncState::Pulling,
            200,
            || {
                // Another process publishes a new upload between our read and write.
                let published = newer.clone();
                writer = Some(std::thread::spawn(move || {
                    record_at(&directory, &published).unwrap();
                }));
                journal_lock_held_during_update = match lock_probe.try_lock() {
                    Err(std::fs::TryLockError::WouldBlock) => true,
                    Ok(()) => {
                        lock_probe.unlock().unwrap();
                        false
                    }
                    Err(std::fs::TryLockError::Error(_)) => false,
                };
            },
        )
        .unwrap();
        writer.unwrap().join().unwrap();

        assert!(
            journal_lock_held_during_update,
            "record_at must wait for the journal lock held by set_state_at"
        );

        let stored = load_at(temp.path(), &original.worktree).unwrap().unwrap();
        assert_eq!(stored, newer, "the newer upload baseline must survive");
    }

    #[test]
    fn sync_journal_list_names_unreadable_entries_and_keeps_readable_ones() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        let good = entry("/worktrees/good");
        record_at(temp.path(), &good).unwrap();
        write_raw(temp.path(), "/worktrees/corrupt", b"{");
        let mut unsupported = entry("/worktrees/unsupported");
        unsupported.version = JOURNAL_VERSION + 1;
        write_raw(
            temp.path(),
            &unsupported.worktree,
            &serde_json::to_vec(&unsupported).unwrap(),
        );
        write_raw(
            temp.path(),
            "/worktrees/mismatched",
            &serde_json::to_vec(&entry("/worktrees/other")).unwrap(),
        );

        let view = list_at(temp.path()).unwrap();

        assert_eq!(view.entries, vec![good]);
        let mut expected = vec![
            file_name("/worktrees/corrupt"),
            file_name("/worktrees/unsupported"),
            file_name("/worktrees/mismatched"),
        ];
        expected.sort_unstable();
        assert_eq!(view.unreadable, expected);
    }

    #[test]
    fn sync_journal_list_skips_entry_removed_after_enumeration() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        let entry = entry("/worktrees/removed");
        record_at(temp.path(), &entry).unwrap();
        let path = entry_path(temp.path(), &entry.worktree);

        let view = list_with_after_enumeration(temp.path(), || {
            std::fs::remove_file(path).unwrap();
        })
        .unwrap();

        assert!(view.entries.is_empty());
        assert!(view.unreadable.is_empty());
    }

    #[test]
    fn sync_journal_list_cap_counts_only_entry_files() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let root = thegn_core::fsperm::open_private_dir(temp.path()).unwrap();
        for index in 0..MAX_ENTRIES {
            let mut current = entry(&format!("/worktrees/{index}"));
            current.baseline.clear();
            root.write_owner_only_atomic(
                &file_name(&current.worktree),
                &serde_json::to_vec(&current).unwrap(),
            )
            .unwrap();
        }
        // Leftovers from interrupted atomic writes and the lock file are not entries.
        root.write_owner_only_atomic(".leftover.tmp", b"partial")
            .unwrap();
        root.write_owner_only_atomic(JOURNAL_LOCK, b"").unwrap();

        let view = list_at(temp.path()).unwrap();

        assert_eq!(view.entries.len(), MAX_ENTRIES);
        assert!(view.unreadable.is_empty());
    }

    #[test]
    fn sync_journal_baseline_hex_round_trip() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let baseline = BTreeMap::from([
            ("a.txt".to_owned(), [0xab; 32]),
            ("b.txt".to_owned(), [0x01; 32]),
        ]);

        let encoded = baseline_to_hex(&baseline);
        assert_eq!(encoded["a.txt"], "ab".repeat(32));
        assert_eq!(baseline_from_hex(&encoded).unwrap(), baseline);
    }
}
