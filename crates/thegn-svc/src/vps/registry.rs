//! File-based VPS instance registry under `$XDG_STATE_HOME/thegn/vps/` — one
//! JSON file per instance name, plus the per-instance `known_hosts.d/` pins
//! and machine0 pending records. A ledger left at the legacy `~/.thegn/vps`
//! is promoted there on first use (see [`dir`]). This is the **leak-safety ledger**: a record is
//! written (state `creating`) *before* the create POST and finalized (state
//! `ready`, instance id + IP) after, so a crash between the two leaves an
//! intent record the reaper can reconcile against the provider's live list. It
//! doubles as the IP cache the `thegn vps-ssh` attach bridge reads (no API
//! call per pane/git-read).
//!
//! Files, not the DB, because both svc (the provider owns create/destroy) and
//! the host (attach bridge, reaper) read it — and every create/destroy flows
//! through the provider, so no call site can forget the bookkeeping.
//! Count-and-reserve is serialised by a lock file, and unreadable records count as occupied.
//! Machine0 create is serialised by its own lock file. Reads, listing and both locks are
//! resolved through the held registry root.

use std::io::Read;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const RESERVE_LOCK: &str = ".reserve.lock";
pub const MACHINE0_CREATE_LOCK: &str = ".machine0-create.lock";
pub const BAKE_NAME_PREFIX: &str = "tg-bake-";
pub const SCOPED_RECORDS_DIR: &str = "scoped.d";

#[cfg(test)]
static FAIL_SCOPED_RESERVATION_WRITE_FOR: Mutex<Option<String>> = Mutex::new(None);

#[cfg(test)]
pub fn fail_scoped_reservation_write_for_test(name: &str) {
    *FAIL_SCOPED_RESERVATION_WRITE_FOR.lock().unwrap() = Some(name.to_owned());
}

/// Complete identity for a VPS or Fly registry row. The fields are private so
/// callers cannot construct a key without passing the validation boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedKey {
    provider: String,
    authority: String,
    account: String,
    controller: String,
    name: String,
}

impl ScopedKey {
    pub fn new(
        provider: &str,
        authority: &str,
        account: &str,
        controller: &str,
        name: &str,
    ) -> Result<Self> {
        anyhow::ensure!(!provider.is_empty(), "vps registry: empty provider kind");
        let parsed_authority = reqwest::Url::parse(authority)
            .map_err(|_| anyhow::anyhow!("vps registry: invalid API authority"))?;
        anyhow::ensure!(
            parsed_authority.username().is_empty() && parsed_authority.password().is_none(),
            "vps registry: API authority must not contain credentials"
        );
        let authority = crate::provider::authority_key(authority)?;
        anyhow::ensure!(
            !account.is_empty(),
            "vps registry: empty account fingerprint"
        );
        anyhow::ensure!(!controller.is_empty(), "vps registry: empty controller id");
        checked_name(name)?;
        Ok(Self {
            provider: provider.to_owned(),
            authority,
            account: account.to_owned(),
            controller: controller.to_owned(),
            name: name.to_owned(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn account(&self) -> &str {
        &self.account
    }

    pub fn controller(&self) -> &str {
        &self.controller
    }
}

/// Scoped identity paired with the existing lifecycle payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedRecord {
    pub key: ScopedKey,
    pub record: VpsRecord,
}

/// Fresh provider evidence used to bind a legacy row to its full destination
/// scope and immutable provider resource ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyMigrationProof {
    pub key: ScopedKey,
    pub snapshot: VpsRecord,
    pub resource_id: String,
}

impl ScopedRecord {
    pub fn new(key: ScopedKey, record: VpsRecord) -> Result<Self> {
        anyhow::ensure!(
            record.name == key.name,
            "vps registry: scoped key name mismatch"
        );
        anyhow::ensure!(
            record.provider == key.provider,
            "vps registry: scoped provider mismatch"
        );
        anyhow::ensure!(
            record.account == key.account,
            "vps registry: scoped account mismatch"
        );
        Ok(Self { key, record })
    }
}

fn validate_scoped_record(row: &ScopedRecord) -> Result<()> {
    let key = ScopedKey::new(
        &row.key.provider,
        &row.key.authority,
        &row.key.account,
        &row.key.controller,
        &row.key.name,
    )?;
    anyhow::ensure!(key == row.key, "vps registry: malformed scoped identity");
    anyhow::ensure!(
        row.record.name == key.name,
        "vps registry: scoped key name mismatch"
    );
    anyhow::ensure!(
        row.record.provider == key.provider,
        "vps registry: scoped provider mismatch"
    );
    anyhow::ensure!(
        row.record.account == key.account,
        "vps registry: scoped account mismatch"
    );
    Ok(())
}

#[derive(Debug, Default)]
pub struct LedgerView {
    pub records: Vec<VpsRecord>,
    pub unreadable: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub enum ReserveScope {
    All,
    Provider(&'static str),
}

#[derive(Debug)]
pub enum ReserveError {
    AtCap { occupied: usize, cap: usize },
    OwnedByOther { name: String },
    OtherAccount { name: String },
    Store(anyhow::Error),
}

/// Removes a newly reserved intent if creation exits before a provider-side
/// resource-creating call can have taken effect.
pub struct IntentGuard {
    directory: PathBuf,
    record: Option<VpsRecord>,
    inherited: bool,
    armed: bool,
}

/// Removes a scoped reservation only while the exact scoped row still matches.
pub struct ScopedIntentGuard {
    directory: PathBuf,
    record: Option<ScopedRecord>,
    armed: bool,
}

impl ScopedIntentGuard {
    pub fn for_record_at(directory: &Path, record: &ScopedRecord) -> Self {
        Self {
            directory: directory.to_path_buf(),
            record: Some(record.clone()),
            armed: true,
        }
    }

    pub fn record(&self) -> Option<&ScopedRecord> {
        self.record.as_ref()
    }

    pub fn preserve(&mut self) {
        self.armed = false;
    }
}

impl Drop for ScopedIntentGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(record) = self.record.clone() else {
            return;
        };
        let directory = self.directory.clone();
        let cleanup = move || {
            if let Err(error) = compare_remove_scoped_at(&directory, &record.key, &record) {
                tracing::debug!(target: "thegn::vps", %error, "unable to remove matching scoped VPS intent");
            }
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            drop(runtime.spawn_blocking(cleanup));
        } else {
            cleanup();
        }
    }
}

impl IntentGuard {
    /// An armed guard bound to the exact intent written to the process-local ledger.
    pub fn for_record(record: &VpsRecord) -> Self {
        Self::for_record_at(&dir(), record)
    }

    /// An armed guard bound to the exact intent written to an explicit ledger directory.
    pub fn for_record_at(directory: &Path, record: &VpsRecord) -> Self {
        Self {
            directory: directory.to_path_buf(),
            record: Some(record.clone()),
            inherited: false,
            armed: true,
        }
    }

    /// A guard that never removes anything: for callers that recorded no
    /// intent (or whose intent must always survive).
    pub fn disarmed() -> Self {
        Self {
            directory: PathBuf::new(),
            record: None,
            inherited: false,
            armed: false,
        }
    }

    /// Reservation record retained for explicit, identity-checked rejection cleanup.
    pub fn record(&self) -> Option<&VpsRecord> {
        self.record.as_ref()
    }

    /// Whether the reservation replaced an ownership record from an earlier attempt.
    pub fn inherited(&self) -> bool {
        self.inherited
    }

    /// Mark this reservation as a retry of existing ownership evidence.
    pub(crate) fn mark_inherited(&mut self) {
        self.inherited = true;
        self.armed = false;
    }

    /// Keep the intent for reconciliation once a remote create may have begun.
    pub fn preserve(&mut self) {
        self.armed = false;
    }
}

impl Drop for IntentGuard {
    fn drop(&mut self) {
        if self.armed {
            let directory = self.directory.clone();
            let Some(expected) = self.record.clone() else {
                return;
            };
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                drop(runtime.spawn_blocking(move || remove_intent_if_matches(directory, expected)));
            } else {
                remove_intent_if_matches(directory, expected);
            }
        }
    }
}

fn remove_intent_if_matches(directory: PathBuf, expected: VpsRecord) {
    if let Err(error) = remove_locked_at(&directory, &expected.name, |current| {
        Ok(current == &expected)
    }) {
        tracing::debug!(target: "thegn::vps", %error, name = %expected.name, "unable to remove matching VPS intent");
    }
}

/// Remove the exact record under the ledger lock, preserving a replacement
/// installed after the caller reserved this name.
pub fn remove_record_if_matches_at(directory: &Path, expected: &VpsRecord) -> Result<bool> {
    remove_locked_at(directory, &expected.name, |current| Ok(current == expected))
}

impl std::fmt::Display for ReserveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AtCap { occupied, cap } => {
                write!(
                    formatter,
                    "registry capacity reached ({occupied} occupied; cap {cap})"
                )
            }
            Self::OwnedByOther { name } => write!(
                formatter,
                "vps registry: sandbox name {name} is bound to a different worktree; refusing to reuse it"
            ),
            Self::OtherAccount { name } => write!(
                formatter,
                "vps registry: sandbox name {name} is recorded under a different provider account; refusing to reuse it"
            ),
            Self::Store(error) => write!(formatter, "registry reservation failed: {error}"),
        }
    }
}

impl std::error::Error for ReserveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::AtCap { .. } => None,
            Self::OwnedByOther { .. } => None,
            Self::OtherAccount { .. } => None,
            Self::Store(error) => Some(error.as_ref()),
        }
    }
}

impl From<anyhow::Error> for ReserveError {
    fn from(error: anyhow::Error) -> Self {
        Self::Store(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VpsRecord {
    pub name: String,
    /// Provider kind, e.g. `"hetzner"`.
    pub provider: String,
    /// `"creating"` (intent written, instance may not exist yet) | `"ready"`.
    pub state: String,
    /// The provider's instance id (empty while `creating`).
    pub instance_id: String,
    /// Public IPv4 (empty while `creating`).
    pub ip: String,
    /// Unix seconds at intent time (the reaper's stale-`creating` clock).
    pub created_at: i64,
    /// Optional identity distinguishing this reservation from same-second replacements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_id: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner: String,
    /// Credential-free provider-account fingerprint; empty means legacy/unknown.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account: String,
    /// Local worktree path associated with this sandbox, when known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub worktree: String,
}

/// Mint a random identity for one creating reservation.
pub(crate) fn new_intent_id() -> Result<String> {
    let mut random = [0_u8; 16];
    getrandom::fill(&mut random).context("vps registry: cannot mint reservation identity")?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut id = String::with_capacity(random.len() * 2);
    for byte in random {
        id.push(HEX[(byte >> 4) as usize] as char);
        id.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(id)
}

/// Whether `name` is a bake source name: the fixed prefix and exactly sixteen
/// lowercase hexadecimal digits.
pub fn is_bake_name(name: &str) -> bool {
    name.strip_prefix(BAKE_NAME_PREFIX).is_some_and(|suffix| {
        suffix.len() == 16
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

/// The canonical registry location: `$XDG_STATE_HOME/thegn/vps` (THE-2050).
/// Machine state, not user config, so it lives beside the DB rather than under
/// `~/.thegn`, which a profile HOME can shadow.
pub fn state_dir() -> PathBuf {
    thegn_core::util::xdg_state_home().join("thegn/vps")
}

/// The pre-THE-2050 location (`~/.thegn/vps`), promoted by [`dir`].
fn legacy_dir() -> PathBuf {
    thegn_core::util::thegn_dir().join("vps")
}

/// The registry directory (created on demand by the writers):
/// `$XDG_STATE_HOME/thegn/vps`, see [`state_dir`].
///
/// A ledger still at the legacy `~/.thegn/vps` is moved there by one atomic
/// rename the first time this is called (records, `known_hosts.d` pins and
/// machine0 pending records travel together). A symlinked or foreign legacy
/// directory is never followed or moved. If the rename fails for any reason but
/// a lost race (e.g. EXDEV across filesystems) the legacy directory keeps
/// serving, with one warning per process. Not cached: the check is two stats
/// and the environment differs per test.
pub fn dir() -> PathBuf {
    let new = state_dir();
    #[cfg(test)]
    {
        // A test that forgot `IsolatedState` must never move the developer's
        // real ledger: resolve the path but skip the promotion.
        let ambient = thegn_core::testenv::ambient_state_roots();
        if thegn_core::testenv::is_real_state_path(&new, &thegn_core::util::home(), ambient) {
            return new;
        }
    }
    promote_legacy(&legacy_dir(), &new)
}

static PROMOTE_WARNED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Choose the registry root, moving `legacy` to `new` when only the legacy
/// directory exists and it is a real directory owned by the current user.
fn promote_legacy(legacy: &Path, new: &Path) -> PathBuf {
    if std::fs::symlink_metadata(new).is_ok() {
        return new.to_path_buf();
    }
    let movable = std::fs::symlink_metadata(legacy).is_ok_and(|metadata| {
        !metadata.file_type().is_symlink()
            && metadata.is_dir()
            && thegn_core::fsperm::owned_by_current_user(&metadata)
    });
    if !movable {
        return new.to_path_buf();
    }
    let result = match new.parent() {
        Some(parent) if std::fs::symlink_metadata(parent).is_err() => {
            thegn_core::fsperm::ensure_private_dir(parent)
        }
        _ => Ok(()),
    }
    .and_then(|()| std::fs::rename(legacy, new));
    match result {
        Ok(()) => new.to_path_buf(),
        // Another process promoted it first.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => new.to_path_buf(),
        Err(error) => {
            if PROMOTE_WARNED.set(()).is_ok() {
                tracing::warn!(
                    target: "thegn::vps",
                    %error,
                    legacy = %legacy.display(),
                    new = %new.display(),
                    "cannot move the VPS ledger to the state directory; still using the legacy location"
                );
            }
            legacy.to_path_buf()
        }
    }
}

/// The per-instance known_hosts file for the ssh transport, under
/// `$XDG_STATE_HOME/thegn/vps/known_hosts.d/` (see [`dir`] for the legacy
/// promotion): fresh VPSes mean
/// fresh host keys, so each sandbox gets its own file (`accept-new` pins the
/// first key) instead of polluting the global known_hosts. Invalid names are
/// refused; there is no shared fallback pin. Removed on destroy.
pub fn known_hosts_path(name: &str) -> Result<PathBuf> {
    let safe = checked_name(name)?;
    Ok(dir().join("known_hosts.d").join(safe))
}

/// The host-key pin for one complete provider identity. The opaque digest keeps
/// equal resource names in different provider accounts/controllers isolated.
pub fn scoped_known_hosts_path(key: &ScopedKey) -> Result<PathBuf> {
    validate_scoped_key(key)?;
    let bytes = serde_json::to_vec(key)?;
    let digest = Sha256::digest(bytes);
    let name = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(dir().join("known_hosts.d").join(format!("scoped-{name}")))
}

/// Remove only the known_hosts pin belonging to this provider identity.
pub fn remove_scoped_known_hosts_pin_at(d: &Path, key: &ScopedKey) -> Result<()> {
    let Some(root) = open_root(d, false)? else {
        return Ok(());
    };
    if !root.entry_exists_nofollow("known_hosts.d")? {
        return Ok(());
    }
    let directory = thegn_core::fsperm::open_private_dir(&d.join("known_hosts.d"))?;
    let path = scoped_path_for_pin(key)?;
    if directory.entry_exists_nofollow(&path)? {
        directory.remove_file(&path)?;
    }
    Ok(())
}

fn scoped_path_for_pin(key: &ScopedKey) -> Result<String> {
    validate_scoped_key(key)?;
    let bytes = serde_json::to_vec(key)?;
    let digest = Sha256::digest(bytes);
    let name = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!("scoped-{name}"))
}

fn validate_scoped_key(key: &ScopedKey) -> Result<()> {
    let checked = ScopedKey::new(
        &key.provider,
        &key.authority,
        &key.account,
        &key.controller,
        &key.name,
    )?;
    anyhow::ensure!(&checked == key, "vps registry: malformed scoped identity");
    Ok(())
}

/// Accept only a single provider name component using the RFC 1123 hostname
/// subset used by VPS admission.
pub fn checked_name(name: &str) -> Result<&str> {
    if name.is_empty() || name.len() > 63 || !name.split('.').all(valid_dns_label) {
        anyhow::bail!("vps registry: invalid provider name")
    }
    Ok(name)
}

fn valid_dns_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
}

fn open_root(d: &Path, create: bool) -> Result<Option<thegn_core::fsperm::PrivateDir>> {
    if create {
        thegn_core::fsperm::ensure_private_dir(d)
            .context("vps registry: registry root is not an owned private directory")?;
        return thegn_core::fsperm::open_private_dir(d)
            .map(Some)
            .context("vps registry: registry root is not an owned private directory");
    }

    let metadata = match std::fs::symlink_metadata(d) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        !metadata.file_type().is_symlink()
            && metadata.is_dir()
            && thegn_core::fsperm::owned_by_current_user(&metadata),
        "vps registry: registry root is not an owned real directory"
    );
    // A concurrent root swap could make this path-based chmod follow a new
    // symlink before open_private_dir's O_NOFOLLOW check; mutation requires
    // write access to the owner-only registry directory.
    thegn_core::fsperm::restrict_dir_to_owner(d)
        .context("vps registry: registry root is not an owned private directory")?;
    thegn_core::fsperm::open_private_dir(d)
        .map(Some)
        .context("vps registry: registry root is not an owned private directory")
}

/// Open a supported registry lock file without following symlinks.
pub fn open_lock_at(d: &Path, lock_name: &str) -> Result<std::fs::File> {
    anyhow::ensure!(
        matches!(lock_name, RESERVE_LOCK | MACHINE0_CREATE_LOCK),
        "vps registry: unsupported lock name"
    );
    let root = open_root(d, true)?.ok_or_else(|| {
        anyhow::anyhow!("vps registry: registry root was not opened after creation")
    })?;
    root.open_or_create_regular_nofollow(lock_name)
        .with_context(|| format!("vps registry: open {lock_name}"))
}

pub fn ensure_known_hosts_dir_at(d: &Path) -> Result<PathBuf> {
    let _root = open_root(d, true)?;
    thegn_core::fsperm::ensure_private_dir_beneath(d, Path::new("known_hosts.d"))
        .map(|directory| directory.path().to_path_buf())
        .context("vps registry: known_hosts.d is not an owned private directory")
}

pub fn ensure_known_hosts_dir() -> Result<PathBuf> {
    ensure_known_hosts_dir_at(&dir())
}

/// Subdirectory of the registry root holding scoped machine0 pending-create
/// records (`<scope>--<name>.json`).
pub const MACHINE0_PENDING_DIR: &str = "machine0-pending.d";

/// Create (owner-only, no-follow) and open the machine0 pending-create directory.
pub fn ensure_machine0_pending_dir_at(d: &Path) -> Result<thegn_core::fsperm::PrivateDir> {
    let root = open_root(d, true)?.ok_or_else(|| {
        anyhow::anyhow!("vps registry: registry root was not opened after creation")
    })?;
    let pending =
        thegn_core::fsperm::ensure_private_dir_beneath(d, Path::new(MACHINE0_PENDING_DIR))
            .context(
                "vps registry: machine0 pending directory is not an owned private directory",
            )?;
    // Persist the newly created child directory entry before its records can
    // authorize a provider request. Sync both levels for a freshly-created root.
    root.sync().context("vps registry: sync registry root")?;
    pending
        .sync()
        .context("vps registry: sync machine0 pending directory")?;
    Ok(pending)
}

/// Open the machine0 pending-create directory if it exists.
/// `Ok(None)` only when the registry root or subdirectory is absent; a symlinked,
/// foreign-owned or unreadable directory is an error.
pub fn open_machine0_pending_dir_at(d: &Path) -> Result<Option<thegn_core::fsperm::PrivateDir>> {
    let Some(root) = open_root(d, false)? else {
        return Ok(None);
    };
    if !root.entry_exists_nofollow(MACHINE0_PENDING_DIR)? {
        return Ok(None);
    }
    thegn_core::fsperm::open_private_dir(&d.join(MACHINE0_PENDING_DIR))
        .map(Some)
        .context("vps registry: machine0 pending directory is not an owned private directory")
}

/// Take the ledger's exclusive lock (the same one [`reserve_at`] holds), so a
/// read-modify-write of a record cannot interleave with another writer.
fn lock_ledger(root: &thegn_core::fsperm::PrivateDir) -> Result<std::fs::File> {
    let lock = root
        .open_or_create_regular_nofollow(RESERVE_LOCK)
        .context("vps registry: open the ledger lock")?;
    lock.lock().context("vps registry: take the ledger lock")?;
    Ok(lock)
}

fn scoped_path(key: &ScopedKey) -> Result<String> {
    let encoded = serde_json::to_vec(key)?;
    let digest = Sha256::digest(encoded);
    let file = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!("{file}.json"))
}

fn open_scoped_dir(
    root: &thegn_core::fsperm::PrivateDir,
    create: bool,
) -> Result<Option<thegn_core::fsperm::PrivateDir>> {
    if create {
        return root
            .ensure_private_child_dir(SCOPED_RECORDS_DIR)
            .map(Some)
            .context("vps registry: scoped records directory is not private");
    }
    root.open_child_nofollow(SCOPED_RECORDS_DIR)
        .map_err(anyhow::Error::from)
        .and_then(|directory| {
            if directory.is_none() && root.entry_exists_nofollow(SCOPED_RECORDS_DIR)? {
                anyhow::bail!("vps registry: scoped records directory is not private");
            }
            Ok(directory)
        })
        .context("vps registry: scoped records directory is not private")
}

fn read_scoped_in(
    directory: &thegn_core::fsperm::PrivateDir,
    key: &ScopedKey,
) -> Result<Option<ScopedRecord>> {
    let path = scoped_path(key)?;
    let mut file = match directory.open_regular_nofollow(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("vps registry: scoped record is unreadable"),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .context("vps registry: scoped record is unreadable")?;
    let row: ScopedRecord =
        serde_json::from_slice(&bytes).context("vps registry: scoped record is malformed")?;
    validate_scoped_record(&row)?;
    anyhow::ensure!(
        row.key == *key,
        "vps registry: scoped record identity mismatch"
    );
    Ok(Some(row))
}

fn write_scoped_in(directory: &thegn_core::fsperm::PrivateDir, row: &ScopedRecord) -> Result<()> {
    validate_scoped_record(row)?;
    let path = scoped_path(&row.key)?;
    let bytes = serde_json::to_vec_pretty(row)?;
    directory
        .write_owner_only_atomic(&path, &bytes)
        .context("vps registry: publish scoped record")
        .map(|_| ())
}

/// Strictly read the row for the complete provider/account/controller key.
pub fn read_scoped_at(d: &Path, key: &ScopedKey) -> Result<Option<ScopedRecord>> {
    let Some(root) = open_root(d, false)? else {
        return Ok(None);
    };
    let _lock = lock_ledger(&root)?;
    read_scoped_locked(&root, key)
}

/// Whether any scoped lifecycle row exists for this name. Interim name-only
/// reapers use this as a quarantine fence until they carry scoped identity.
pub fn has_scoped_name_at(d: &Path, name: &str) -> Result<bool> {
    checked_name(name)?;
    let Some(root) = open_root(d, false)? else {
        return Ok(false);
    };
    let _lock = lock_ledger(&root)?;
    let Some(directory) = open_scoped_dir(&root, false)? else {
        return Ok(false);
    };
    for file_name in directory.file_names()? {
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        if !file_name.ends_with(".json") {
            continue;
        }
        let mut file = directory.open_regular_nofollow(file_name)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let row: ScopedRecord = serde_json::from_slice(&bytes)?;
        if row.key.name() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Refresh an address only while the exact pre-inventory scoped snapshot is
/// still current. A legacy row at the same name is never replaced.
pub fn refresh_scoped_address_at(
    d: &Path,
    key: &ScopedKey,
    expected: Option<&ScopedRecord>,
    row: &ScopedRecord,
) -> Result<bool> {
    validate_scoped_record(row)?;
    anyhow::ensure!(row.key == *key, "scoped key mismatch");
    let root =
        open_root(d, true)?.ok_or_else(|| anyhow::anyhow!("registry root was not opened"))?;
    let _lock = lock_ledger(&root)?;
    let directory = open_scoped_dir(&root, true)?
        .ok_or_else(|| anyhow::anyhow!("scoped directory was not opened"))?;
    if read_checked_in(&root, &row.key.name)?.is_some() {
        return Ok(false);
    }
    match (read_scoped_in(&directory, key)?, expected) {
        (Some(mut current), Some(expected))
            if current == *expected && current.record.state == "ready" =>
        {
            if current.record.instance_id != row.record.instance_id {
                return Ok(false);
            }
            current.record.ip = row.record.ip.clone();
            write_scoped_in(&directory, &current).map(|()| true)
        }
        (None, None) => write_scoped_in(&directory, row).map(|()| true),
        _ => Ok(false),
    }
}

fn read_scoped_locked(
    root: &thegn_core::fsperm::PrivateDir,
    key: &ScopedKey,
) -> Result<Option<ScopedRecord>> {
    let Some(directory) = open_scoped_dir(root, false)? else {
        return Ok(None);
    };
    read_scoped_in(&directory, key)
}

/// Reserve a scoped row under the shared ledger lock, counting sibling
/// controllers in the same provider authority and account.
pub fn reserve_scoped_at(
    d: &Path,
    row: &ScopedRecord,
    cap: usize,
) -> std::result::Result<(), ReserveError> {
    validate_scoped_record(row).map_err(ReserveError::Store)?;
    let root = open_root(d, true)
        .map_err(ReserveError::Store)?
        .ok_or_else(|| ReserveError::Store(anyhow::anyhow!("registry root was not opened")))?;
    let _lock = lock_ledger(&root).map_err(ReserveError::Store)?;
    let directory = open_scoped_dir(&root, true)
        .map_err(ReserveError::Store)?
        .ok_or_else(|| ReserveError::Store(anyhow::anyhow!("scoped directory was not opened")))?;
    if read_scoped_in(&directory, &row.key)
        .map_err(ReserveError::Store)?
        .is_some()
    {
        return Err(ReserveError::Store(anyhow::anyhow!(
            "scoped resource name {} already has a reservation",
            row.key.name
        )));
    }
    let legacy_conflict = read_checked_in(&root, &row.key.name).map_err(ReserveError::Store)?;
    if legacy_conflict
        .as_ref()
        .is_some_and(|legacy| legacy_may_match_scope(legacy, &row.key))
    {
        return Err(ReserveError::Store(anyhow::anyhow!(
            "legacy resource name {} requires scoped migration before reservation",
            row.key.name
        )));
    }
    let occupied = scoped_occupied_at(&root, &directory, &row.key).map_err(ReserveError::Store)?;
    if occupied >= cap {
        return Err(ReserveError::AtCap { occupied, cap });
    }
    #[cfg(test)]
    let inject_failure = {
        let mut fail_for = FAIL_SCOPED_RESERVATION_WRITE_FOR.lock().unwrap();
        if fail_for.as_deref() == Some(row.key.name()) {
            fail_for.take().is_some()
        } else {
            false
        }
    };
    #[cfg(test)]
    if inject_failure {
        return Err(ReserveError::Store(anyhow::anyhow!(
            "injected scoped reservation storage failure"
        )));
    }
    write_scoped_in(&directory, row).map_err(ReserveError::Store)
}

fn legacy_may_match_scope(record: &VpsRecord, key: &ScopedKey) -> bool {
    record.provider == key.provider && (record.account.is_empty() || record.account == key.account)
}

fn scoped_occupied_at(
    root: &thegn_core::fsperm::PrivateDir,
    directory: &thegn_core::fsperm::PrivateDir,
    key: &ScopedKey,
) -> Result<usize> {
    let mut occupied = 0;
    for file_name in root.file_names()? {
        if Path::new(&file_name)
            .extension()
            .is_none_or(|extension| extension != "json")
        {
            continue;
        }
        let Some(name) = Path::new(&file_name).file_stem() else {
            occupied += 1;
            continue;
        };
        let Some(name) = name.to_str() else {
            occupied += 1;
            continue;
        };
        // Name-keyed rows do not carry authority or controller. Matching rows
        // and every unreadable row are therefore ambiguous members of scope.
        let legacy = match read_checked_in(root, name) {
            Ok(Some(record)) => legacy_may_match_scope(&record, key),
            Ok(None) | Err(_) => true,
        };
        if legacy {
            occupied += 1;
        }
    }
    for file_name in directory.file_names()? {
        if Path::new(&file_name)
            .extension()
            .is_none_or(|extension| extension != "json")
        {
            continue;
        }
        let Some(file_name_text) = file_name.to_str() else {
            occupied += 1;
            continue;
        };
        let mut file = match directory.open_regular_nofollow(file_name_text) {
            Ok(file) => file,
            Err(_) => {
                occupied += 1;
                continue;
            }
        };
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err() {
            occupied += 1;
            continue;
        }
        let row = match serde_json::from_slice::<ScopedRecord>(&bytes) {
            Ok(row) => row,
            Err(_) => {
                occupied += 1;
                continue;
            }
        };
        // Validate the row path against its complete key. Any row that cannot
        // be proven outside this account/authority is conservatively counted.
        let valid = validate_scoped_record(&row).is_ok()
            && scoped_path(&row.key).is_ok_and(|expected| expected == file_name_text);
        if !valid
            || (row.key.provider == key.provider
                && row.key.authority == key.authority
                && row.key.account == key.account)
        {
            occupied += 1;
        }
    }
    Ok(occupied)
}

/// Compare and update only when the complete key and expected row still match.
pub fn compare_update_scoped_at(
    d: &Path,
    key: &ScopedKey,
    expected: &ScopedRecord,
    replacement: &ScopedRecord,
) -> Result<bool> {
    anyhow::ensure!(
        expected.key == *key && replacement.key == *key,
        "scoped key mismatch"
    );
    let root =
        open_root(d, true)?.ok_or_else(|| anyhow::anyhow!("registry root was not opened"))?;
    let _lock = lock_ledger(&root)?;
    let directory = open_scoped_dir(&root, false)?;
    let Some(directory) = directory else {
        return Ok(false);
    };
    let Some(current) = read_scoped_in(&directory, key)? else {
        return Ok(false);
    };
    if current != *expected {
        return Ok(false);
    }
    write_scoped_in(&directory, replacement)?;
    Ok(true)
}

/// Compare and remove only the exact scoped row; a mismatch leaves it intact.
pub fn compare_remove_scoped_at(
    d: &Path,
    key: &ScopedKey,
    expected: &ScopedRecord,
) -> Result<bool> {
    anyhow::ensure!(expected.key == *key, "scoped key mismatch");
    let Some(root) = open_root(d, false)? else {
        return Ok(false);
    };
    let _lock = lock_ledger(&root)?;
    let Some(directory) = open_scoped_dir(&root, false)? else {
        return Ok(false);
    };
    let Some(current) = read_scoped_in(&directory, key)? else {
        return Ok(false);
    };
    if current != *expected {
        return Ok(false);
    }
    directory.remove_file(&scoped_path(key)?)?;
    Ok(true)
}

/// Migrate a legacy name row after revalidating the caller's fresh identity
/// proof against the locked snapshot. Publish first so interruption can only
/// leave duplicate occupied rows, never free capacity.
pub fn migrate_legacy_scoped_at(
    d: &Path,
    key: &ScopedKey,
    proof: &LegacyMigrationProof,
) -> Result<ScopedRecord> {
    migrate_legacy_scoped_with(
        d,
        key,
        proof,
        write_scoped_in,
        |root, directory| {
            root.sync()
                .context("vps registry: sync scoped directory entry")?;
            directory
                .sync()
                .context("vps registry: sync scoped records")
        },
        |root, name| {
            root.remove_file(name)
                .map(|_| ())
                .context("vps registry: retire migrated legacy row")
        },
    )
}

fn migrate_legacy_scoped_with(
    d: &Path,
    key: &ScopedKey,
    proof: &LegacyMigrationProof,
    publish: impl FnOnce(&thegn_core::fsperm::PrivateDir, &ScopedRecord) -> Result<()>,
    sync: impl FnOnce(&thegn_core::fsperm::PrivateDir, &thegn_core::fsperm::PrivateDir) -> Result<()>,
    retire: impl FnOnce(&thegn_core::fsperm::PrivateDir, &str) -> Result<()>,
) -> Result<ScopedRecord> {
    anyhow::ensure!(proof.key == *key, "legacy proof scope mismatch");
    anyhow::ensure!(
        !proof.resource_id.is_empty(),
        "legacy proof has no resource id"
    );
    anyhow::ensure!(
        proof.snapshot.name == key.name,
        "legacy proof name mismatch"
    );
    anyhow::ensure!(
        proof.snapshot.provider == key.provider,
        "legacy proof provider mismatch"
    );
    anyhow::ensure!(
        proof.snapshot.account == key.account,
        "legacy proof account mismatch"
    );
    let root = open_root(d, false)?.ok_or_else(|| anyhow::anyhow!("legacy registry is absent"))?;
    let _lock = lock_ledger(&root)?;
    let legacy = read_checked_in(&root, &key.name)?
        .ok_or_else(|| anyhow::anyhow!("legacy row is absent"))?;
    anyhow::ensure!(
        legacy == proof.snapshot && legacy.instance_id == proof.resource_id,
        "legacy row changed since identity proof was collected"
    );
    let directory = open_scoped_dir(&root, true)?
        .ok_or_else(|| anyhow::anyhow!("scoped directory was not opened"))?;
    let destination = ScopedRecord::new(key.clone(), legacy.clone())?;
    match read_scoped_in(&directory, key)? {
        Some(existing) if existing == destination => sync(&root, &directory)?,
        Some(_) => anyhow::bail!("scoped migration destination conflicts with legacy row"),
        None => {
            publish(&directory, &destination)?;
            sync(&root, &directory)?;
        }
    }
    retire(&root, &format!("{}.json", key.name))?;
    Ok(destination)
}

/// Write (atomically: tmp + fsync + rename) a record into `d`, under the ledger lock.
pub fn write_at(d: &Path, rec: &VpsRecord) -> Result<()> {
    checked_name(&rec.name)?;
    let root = open_root(d, true)?.ok_or_else(|| {
        anyhow::anyhow!("vps registry: registry root was not opened after creation")
    })?;
    let _lock = lock_ledger(&root)?;
    write_locked(&root, rec)
}

/// Read-modify-write one record. The caller must hold the ledger lock.
fn write_locked(root: &thegn_core::fsperm::PrivateDir, rec: &VpsRecord) -> Result<()> {
    let mut record = rec.clone();
    if record.owner.is_empty() || record.account.is_empty() {
        // One open: absent is `None`, anything else that cannot be parsed is real
        // corruption (writers publish by rename under this lock, so never torn).
        let field = if record.owner.is_empty() {
            "owner"
        } else {
            "account"
        };
        let existing = read_checked_in(root, &record.name).map_err(|error| {
            error.context(format!(
                "vps registry: cannot preserve {field} for unreadable existing record {}",
                record.name
            ))
        })?;
        if let Some(existing) = existing {
            if record.owner.is_empty() && !existing.owner.is_empty() {
                record.owner = existing.owner;
            }
            if record.account.is_empty() && !existing.account.is_empty() {
                record.account = existing.account;
            }
        }
    }
    let bytes = serde_json::to_vec_pretty(&record)?;
    root.write_owner_only_atomic(&format!("{}.json", rec.name), &bytes)
        .with_context(|| format!("publish VPS registry record {}", rec.name))?;
    Ok(())
}

pub fn write(rec: &VpsRecord) -> Result<()> {
    write_at(&dir(), rec)
}

/// Read-decide-write one record as a single step under the ledger lock: take
/// the lock once, read `name` strictly once, hand it to `decide`, and write
/// the record `decide` returns (`None` = write nothing) through
/// `write_locked` before the lock is released. `decide`'s error aborts
/// without writing. `decide` must not call back into this module's locking
/// functions (the lock is not re-entrant across descriptors).
pub fn update_locked_at(
    d: &Path,
    name: &str,
    decide: impl FnOnce(Option<VpsRecord>) -> Result<Option<VpsRecord>>,
) -> Result<()> {
    checked_name(name)?;
    let root = open_root(d, true)?.ok_or_else(|| {
        anyhow::anyhow!("vps registry: registry root was not opened after creation")
    })?;
    let _lock = lock_ledger(&root)?;
    let existing = read_checked_in(&root, name)?;
    let Some(record) = decide(existing)? else {
        return Ok(());
    };
    anyhow::ensure!(
        record.name == name,
        "vps registry: a locked update of {name} returned a record for another name"
    );
    write_locked(&root, &record)
}

/// Read-decide-remove one record as a single step under the ledger lock: take
/// the lock once, read `name` strictly once and, when a record exists and
/// `decide` returns `true`, remove it (and its known_hosts pin) before the
/// lock is released. An absent record (or registry) is `Ok(false)`; an
/// unreadable one is an error; `decide`'s error is returned unchanged.
pub fn remove_locked_at(
    d: &Path,
    name: &str,
    decide: impl FnOnce(&VpsRecord) -> Result<bool>,
) -> Result<bool> {
    checked_name(name)?;
    let Some(root) = open_root(d, false).context(
        "vps registry: registry root is not an owned real directory; refusing to remove from the ledger",
    )?
    else {
        return Ok(false);
    };
    let _lock = lock_ledger(&root)?;
    let Some(existing) = read_checked_in(&root, name)? else {
        return Ok(false);
    };
    if !decide(&existing)? {
        return Ok(false);
    }
    root.remove_file(&format!("{name}.json"))
        .with_context(|| format!("vps registry: cannot remove ledger record {name}"))?;
    if let Err(error) = remove_pin_in(&root, d, name) {
        tracing::debug!(target: "thegn::vps", %error, name, "unable to remove VPS known_hosts pin");
    }
    Ok(true)
}

/// Capacity is per provider account. Unknown-account records (legacy or unreadable)
/// count against every account, and an unstamped reservation counts everything.
/// Whether a readable `record` counts toward a cap under `scope` and `account`
/// (the `occupied_at` rule; an unreadable record always counts).
fn counts_toward_cap(record: &VpsRecord, scope: ReserveScope, account: &str) -> bool {
    let other_provider =
        matches!(scope, ReserveScope::Provider(provider) if record.provider != provider);
    let other_account =
        !account.is_empty() && !record.account.is_empty() && record.account != account;
    !other_provider && !other_account
}

fn occupied_at(
    root: &thegn_core::fsperm::PrivateDir,
    scope: ReserveScope,
    account: &str,
    excluded_name: Option<&str>,
) -> Result<usize> {
    let entries = root.file_names()?;
    let mut occupied = 0;
    for file_name in entries {
        if Path::new(&file_name)
            .extension()
            .is_none_or(|extension| extension != "json")
        {
            continue;
        }
        let stem = Path::new(&file_name)
            .file_stem()
            .and_then(|stem| stem.to_str());
        if stem == excluded_name {
            continue;
        }
        let other_record = if matches!(scope, ReserveScope::Provider(_)) || !account.is_empty() {
            stem.and_then(|name| read_in(root, name))
                .is_some_and(|record| !counts_toward_cap(&record, scope, account))
        } else {
            false
        };
        if !other_record {
            occupied += 1;
        }
    }
    Ok(occupied)
}

pub fn reserve_at(
    d: &Path,
    rec: &VpsRecord,
    cap: usize,
    scope: ReserveScope,
) -> std::result::Result<(), ReserveError> {
    reserve_checked_at(d, rec, cap, scope, |_| Ok(()))
}

/// [`reserve_at`] with an extra refusal `check` on the existing record, run
/// under the same lock and against the same single strict read as the owner
/// and account checks (so a caller's check cannot race a concurrent writer).
/// The existing record is read strictly once, and `check` is called when a
/// record exists; a `check` error is [`ReserveError::Store`].
pub fn reserve_checked_at(
    d: &Path,
    rec: &VpsRecord,
    cap: usize,
    scope: ReserveScope,
    check: impl FnOnce(&VpsRecord) -> Result<()>,
) -> std::result::Result<(), ReserveError> {
    reserve_checked_inner_at(d, rec, cap, scope, check, false, || {})
}

/// [`reserve_checked_at`] for a retry that may replace its own record. The
/// candidate is excluded from the occupancy scan after it passes `check`.
pub(crate) fn reserve_checked_replacement_at(
    d: &Path,
    rec: &VpsRecord,
    cap: usize,
    scope: ReserveScope,
    check: impl FnOnce(&VpsRecord) -> Result<()>,
) -> std::result::Result<(), ReserveError> {
    reserve_checked_inner_at(d, rec, cap, scope, check, true, || {})
}

fn reserve_checked_inner_at(
    d: &Path,
    rec: &VpsRecord,
    cap: usize,
    scope: ReserveScope,
    check: impl FnOnce(&VpsRecord) -> Result<()>,
    exclude_replacement: bool,
    after_existing_read: impl FnOnce(),
) -> std::result::Result<(), ReserveError> {
    checked_name(&rec.name).map_err(ReserveError::Store)?;
    let root = open_root(d, true)
        .map_err(ReserveError::Store)?
        .ok_or_else(|| {
            ReserveError::Store(anyhow::anyhow!(
                "vps registry: registry root was not opened after creation"
            ))
        })?;
    let _lock = lock_ledger(&root).map_err(ReserveError::Store)?;
    let mut replaced = false;
    {
        let field = if rec.owner.is_empty() {
            "account"
        } else {
            "owner"
        };
        let existing = read_checked_in(&root, &rec.name).map_err(|error| {
            ReserveError::Store(error.context(format!(
                "vps registry: cannot verify {field} for existing record {}",
                rec.name
            )))
        })?;
        if let Some(existing) = existing {
            if !rec.owner.is_empty() && !existing.owner.is_empty() && existing.owner != rec.owner {
                return Err(ReserveError::OwnedByOther {
                    name: rec.name.clone(),
                });
            }
            if !rec.account.is_empty()
                && !existing.account.is_empty()
                && existing.account != rec.account
            {
                return Err(ReserveError::OtherAccount {
                    name: rec.name.clone(),
                });
            }
            check(&existing).map_err(ReserveError::Store)?;
            replaced = exclude_replacement && counts_toward_cap(&existing, scope, &rec.account);
        }
    }
    after_existing_read();
    let occupied = occupied_at(
        &root,
        scope,
        &rec.account,
        replaced.then_some(rec.name.as_str()),
    )
    .map_err(ReserveError::Store)?;
    if occupied >= cap {
        return Err(ReserveError::AtCap { occupied, cap });
    }
    // Same lock still held: re-taking it from a second descriptor would self-deadlock.
    write_locked(&root, rec).map_err(ReserveError::Store)
}

/// Reserve capacity for a new provider create, refusing to replace any record
/// already using the resource name. This keeps retries after an ambiguous
/// provider response from issuing a second billable create under the same name.
pub fn reserve_new_at(
    d: &Path,
    rec: &VpsRecord,
    cap: usize,
    scope: ReserveScope,
) -> std::result::Result<(), ReserveError> {
    reserve_checked_at(d, rec, cap, scope, |existing| {
        anyhow::bail!(
            "resource name {} already has a {} reservation; reconcile or destroy it before retrying",
            existing.name,
            existing.state
        )
    })
}

pub fn reserve_new(
    rec: &VpsRecord,
    cap: usize,
    scope: ReserveScope,
) -> std::result::Result<(), ReserveError> {
    reserve_new_at(&dir(), rec, cap, scope)
}

/// A stable, versioned digest of the exact worktree path bytes.
pub fn worktree_owner(worktree: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(b"thegn.provider-owner.v1\0");
    digest.update(worktree);
    let bytes = digest.finalize();
    let digest_hex = bytes[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("wt1-{digest_hex}")
}

/// A stable, credential-free fingerprint for one provider account authority.
pub fn account_fingerprint(kind: &str, authority: &str, credential_ref: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"thegn.provider-account.v1\0");
    digest.update(kind.as_bytes());
    digest.update([0]);
    digest.update(authority.as_bytes());
    digest.update([0]);
    digest.update(credential_ref.as_bytes());
    let bytes = digest.finalize();
    let digest_hex = bytes[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("acct1-{digest_hex}")
}

pub fn check_owner_at(d: &Path, name: &str, owner: &str) -> Result<()> {
    checked_name(name)?;
    let Some(root) = open_root(d, false)? else {
        return Ok(());
    };
    // One open, not read-then-stat: a lenient read that misses the file and a
    // later existence check that sees a concurrent writer's rename would report
    // a healthy record as unverifiable.
    let record = read_checked_in(&root, name).map_err(|error| {
        error.context(format!(
            "vps registry: cannot verify owner for existing record {name}"
        ))
    })?;
    if let Some(record) = record.as_ref()
        && !record.owner.is_empty()
        && record.owner != owner
    {
        anyhow::bail!(ReserveError::OwnedByOther {
            name: name.to_owned()
        });
    }
    Ok(())
}

pub fn check_owner(name: &str, owner: &str) -> Result<()> {
    check_owner_at(&dir(), name, owner)
}

pub fn reserve(
    rec: &VpsRecord,
    cap: usize,
    scope: ReserveScope,
) -> std::result::Result<(), ReserveError> {
    reserve_at(&dir(), rec, cap, scope)
}

pub fn read_at(d: &Path, name: &str) -> Option<VpsRecord> {
    checked_name(name).ok()?;
    let root = open_root(d, false).ok()??;
    read_in(&root, name)
}

fn read_in(root: &thegn_core::fsperm::PrivateDir, name: &str) -> Option<VpsRecord> {
    checked_name(name).ok()?;
    let mut file = root.open_regular_nofollow(&format!("{name}.json")).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let rec: VpsRecord = serde_json::from_slice(&bytes).ok()?;
    (rec.name == name).then_some(rec)
}

/// Lenient read for display and tests; lifecycle decisions use [`read_checked`].
pub fn read(name: &str) -> Option<VpsRecord> {
    read_at(&dir(), name)
}

/// Read one ledger record without treating corruption or inaccessible state as absence.
pub fn read_checked_at(d: &Path, name: &str) -> Result<Option<VpsRecord>> {
    checked_name(name)?;
    let Some(root) = open_root(d, false).context(
        "vps registry: registry root is not an owned real directory; refusing to read the ledger",
    )?
    else {
        return Ok(None);
    };
    read_checked_in(&root, name)
}

/// Strict single-open read: `Ok(None)` only when the record is absent.
fn read_checked_in(root: &thegn_core::fsperm::PrivateDir, name: &str) -> Result<Option<VpsRecord>> {
    checked_name(name)?;
    let mut file = match root.open_regular_nofollow(&format!("{name}.json")) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("vps registry: ledger record {name} is unreadable"));
        }
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .with_context(|| format!("vps registry: ledger record {name} is unreadable"))?;
    let record: VpsRecord = serde_json::from_slice(&bytes)
        .with_context(|| format!("vps registry: ledger record {name} is malformed"))?;
    anyhow::ensure!(
        record.name == name,
        "vps registry: ledger record {name}.json names another instance"
    );
    Ok(Some(record))
}

/// Read the process-local VPS record, refusing an unreadable ledger entry.
pub fn read_checked(name: &str) -> Result<Option<VpsRecord>> {
    read_checked_at(&dir(), name)
}

/// Remove a record (and the instance's known_hosts pin). Idempotent.
pub fn remove_at(d: &Path, name: &str) {
    if checked_name(name).is_err() {
        return;
    }
    let root = match open_root(d, false) {
        Ok(Some(root)) => root,
        Ok(None) => return,
        Err(error) => {
            tracing::debug!(target: "thegn::vps", %error, path = %d.display(), "unable to open VPS registry for removal");
            return;
        }
    };
    if let Err(error) = root.remove_file(&format!("{name}.json")) {
        tracing::debug!(target: "thegn::vps", %error, name, "unable to remove VPS registry record");
    }
    if let Err(error) = remove_pin_in(&root, d, name) {
        tracing::debug!(target: "thegn::vps", %error, name, "unable to remove VPS known_hosts pin");
    }
}

pub fn remove(name: &str) {
    remove_at(&dir(), name)
}

fn remove_pin_from_held_dir(
    known_hosts: &thegn_core::fsperm::PrivateDir,
    name: &str,
) -> Result<()> {
    known_hosts
        .remove_file(name)
        .context("vps registry: cannot remove the known_hosts pin")?;
    Ok(())
}

fn remove_pin_in(root: &thegn_core::fsperm::PrivateDir, d: &Path, name: &str) -> Result<()> {
    if root.entry_exists_nofollow("known_hosts.d")? {
        let known_hosts = thegn_core::fsperm::open_private_dir(&d.join("known_hosts.d"))
            .context("vps registry: known_hosts.d is not an owned private directory")?;
        remove_pin_from_held_dir(&known_hosts, name)?;
    }
    Ok(())
}

/// Remove one known_hosts pin without touching the same-name VPS record.
pub fn remove_known_hosts_pin_at(d: &Path, name: &str) -> Result<()> {
    checked_name(name)?;
    let Some(root) = open_root(d, false)? else {
        return Ok(());
    };
    remove_pin_in(&root, d, name)
}

/// Remove one known_hosts pin from the active VPS registry without touching its record.
pub fn remove_known_hosts_pin(name: &str) -> Result<()> {
    remove_known_hosts_pin_at(&dir(), name)
}

/// Lenient view for display; reapers use `list_checked`.
pub fn list_at(d: &Path) -> Vec<VpsRecord> {
    let Ok(Some(root)) = open_root(d, false) else {
        return Vec::new();
    };
    records_in(&root).map_or_else(|_| Vec::new(), |(records, _)| records)
}

fn records_in(root: &thegn_core::fsperm::PrivateDir) -> Result<(Vec<VpsRecord>, Vec<String>)> {
    let mut records = Vec::new();
    let mut unreadable = Vec::new();
    for file_name in root.file_names()? {
        if Path::new(&file_name)
            .extension()
            .is_none_or(|extension| extension != "json")
        {
            continue;
        }
        let Some(stem) = Path::new(&file_name)
            .file_stem()
            .and_then(|stem| stem.to_str())
        else {
            continue;
        };
        if checked_name(stem).is_err() {
            continue;
        }
        match read_in(root, stem) {
            Some(record) => records.push(record),
            None => unreadable.push(stem.to_owned()),
        }
    }
    Ok((records, unreadable))
}

/// Strict ledger view for lifecycle decisions. A root or directory traversal
/// error invalidates the complete view; individual malformed records are named.
pub fn list_checked_at(d: &Path) -> Result<LedgerView> {
    let Some(root) = open_root(d, false).context(
        "vps registry: registry root is not an owned real directory; refusing to list the ledger",
    )?
    else {
        return Ok(LedgerView::default());
    };
    let (records, unreadable) =
        records_in(&root).context("vps registry: could not read registry directory")?;
    Ok(LedgerView {
        records,
        unreadable,
    })
}

pub fn list_checked() -> Result<LedgerView> {
    list_checked_at(&dir())
}

pub fn list() -> Vec<VpsRecord> {
    list_at(&dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(name: &str, state: &str) -> VpsRecord {
        VpsRecord {
            name: name.into(),
            provider: "hetzner".into(),
            state: state.into(),
            instance_id: String::new(),
            ip: String::new(),
            created_at: 1_700_000_000,
            intent_id: None,
            owner: String::new(),
            account: String::new(),
            worktree: String::new(),
        }
    }

    #[test]
    fn dir_promotes_the_legacy_ledger_into_the_state_dir() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let legacy = legacy_dir();
        write_at(&legacy, &rec("tg-moved", "ready")).unwrap();
        let pins = ensure_known_hosts_dir_at(&legacy).unwrap();
        std::fs::write(pins.join("x"), b"pin").unwrap();

        let chosen = dir();

        assert_eq!(chosen, state_dir());
        assert!(chosen.starts_with(thegn_core::util::xdg_state_home()));
        assert!(
            std::fs::symlink_metadata(&legacy).is_err(),
            "legacy dir is gone"
        );
        assert_eq!(read("tg-moved").unwrap().state, "ready");
        assert_eq!(
            std::fs::read(state_dir().join("known_hosts.d").join("x")).unwrap(),
            b"pin"
        );
        // Idempotent once promoted.
        assert_eq!(dir(), state_dir());
    }

    #[test]
    fn promote_legacy_prefers_an_existing_new_dir_and_leaves_legacy_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let legacy = tmp.path().join("legacy");
        let new = tmp.path().join("state/thegn/vps");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("old.json"), b"{}").unwrap();
        std::fs::create_dir_all(&new).unwrap();

        assert_eq!(promote_legacy(&legacy, &new), new);
        assert_eq!(std::fs::read(legacy.join("old.json")).unwrap(), b"{}");
        assert!(!new.join("old.json").exists());
    }

    #[test]
    fn promote_legacy_never_follows_or_moves_a_symlinked_legacy() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("rec.json"), b"{}").unwrap();
        let legacy = tmp.path().join("legacy");
        if thegn_core::fsperm::create_symlink(&target, &legacy, true).is_err() {
            return; // symlinks unavailable on this platform/account
        }
        let new = tmp.path().join("state/thegn/vps");

        assert_eq!(promote_legacy(&legacy, &new), new);
        assert!(
            std::fs::symlink_metadata(&legacy)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(target.join("rec.json").exists());
        assert!(
            std::fs::symlink_metadata(&new).is_err(),
            "nothing was moved"
        );
    }

    #[test]
    fn promote_legacy_falls_back_to_legacy_when_the_rename_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let legacy = tmp.path().join("legacy");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("rec.json"), b"{}").unwrap();
        let blocker = tmp.path().join("not-a-dir");
        std::fs::write(&blocker, b"").unwrap();
        let new = blocker.join("vps");

        assert_eq!(promote_legacy(&legacy, &new), legacy);
        assert!(legacy.join("rec.json").exists());
    }

    #[test]
    fn promote_legacy_without_legacy_returns_new_without_creating_it() {
        let tmp = tempfile::tempdir().unwrap();
        let new = tmp.path().join("state/thegn/vps");
        assert_eq!(promote_legacy(&tmp.path().join("absent"), &new), new);
        assert!(std::fs::symlink_metadata(&new).is_err());
    }

    #[test]
    fn known_hosts_path_lives_under_the_state_dir() {
        let _state = thegn_core::testenv::IsolatedState::new();
        let path = known_hosts_path("box").unwrap();
        assert!(path.starts_with(state_dir()), "{}", path.display());
        assert_eq!(path, state_dir().join("known_hosts.d").join("box"));
    }

    #[test]
    fn read_checked_absent_root_and_absent_record_are_none() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing");
        assert_eq!(read_checked_at(&missing, "x").unwrap(), None);

        std::fs::create_dir(&missing).unwrap();
        assert_eq!(read_checked_at(&missing, "x").unwrap(), None);
    }

    #[test]
    fn read_checked_returns_a_valid_record() {
        let tmp = tempfile::tempdir().unwrap();
        let record = rec("a", "ready");
        write_at(tmp.path(), &record).unwrap();

        assert_eq!(read_checked_at(tmp.path(), "a").unwrap(), Some(record));
    }

    #[test]
    fn read_checked_refuses_malformed_json() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.json"), b"not json").unwrap();

        let error = read_checked_at(tmp.path(), "a").unwrap_err();
        assert!(format!("{error:#}").contains("malformed"));
        assert!(read_at(tmp.path(), "a").is_none());
    }

    #[test]
    fn read_checked_refuses_a_record_naming_another_instance() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("b.json"),
            serde_json::to_vec(&rec("c", "ready")).unwrap(),
        )
        .unwrap();

        let error = read_checked_at(tmp.path(), "b").unwrap_err();
        assert!(format!("{error:#}").contains("another instance"));
    }

    #[test]
    fn read_checked_refuses_a_directory_in_place_of_the_record() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("a.json")).unwrap();

        let error = read_checked_at(tmp.path(), "a").unwrap_err();
        assert!(format!("{error:#}").contains("unreadable"));
    }

    #[test]
    fn read_checked_refuses_a_symlinked_root() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        let link = tmp.path().join("link");
        std::fs::create_dir(&real).unwrap();
        write_at(&real, &rec("a", "ready")).unwrap();
        if let Err(error) = thegn_core::fsperm::create_symlink(&real, &link, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create test symlink: {error}");
        }

        let error = read_checked_at(&link, "a").unwrap_err();
        assert!(format!("{error:#}").contains("registry root"));
    }

    #[test]
    fn checked_ledger_refuses_symlinked_root() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        let link = tmp.path().join("link");
        std::fs::create_dir(&real).unwrap();
        write_at(&real, &rec("a", "ready")).unwrap();
        if let Err(error) = thegn_core::fsperm::create_symlink(&real, &link, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create test symlink: {error}");
        }
        assert!(list_checked_at(&link).is_err());
        assert!(read_at(&link, "a").is_none());
        let listed = list_checked_at(&real).unwrap();
        assert_eq!(listed.records, vec![rec("a", "ready")]);
        assert!(listed.unreadable.is_empty());
    }

    #[test]
    fn checked_ledger_reports_corrupt_records() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        write_at(d, &rec("a", "ready")).unwrap();
        std::fs::write(d.join("junk.json"), b"not json").unwrap();
        std::fs::write(
            d.join("b.json"),
            serde_json::to_vec(&rec("c", "ready")).unwrap(),
        )
        .unwrap();
        std::fs::write(
            d.join("d.json"),
            serde_json::to_vec(&rec("../x", "ready")).unwrap(),
        )
        .unwrap();
        std::fs::write(d.join("readme.txt"), b"x").unwrap();
        std::fs::write(d.join(RESERVE_LOCK), b"").unwrap();

        let mut view = list_checked_at(d).unwrap();
        assert_eq!(view.records, vec![rec("a", "ready")]);
        view.unreadable.sort();
        assert_eq!(
            view.unreadable,
            vec!["b".to_owned(), "d".to_owned(), "junk".to_owned()]
        );
    }

    #[test]
    fn checked_ledger_missing_root_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let view = list_checked_at(&tmp.path().join("missing")).unwrap();
        assert!(view.records.is_empty());
        assert!(view.unreadable.is_empty());
    }

    #[test]
    fn intent_then_finalize_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        // Intent BEFORE create: the leak-safety window closes here.
        write_at(d, &rec("tg-dev-x1", "creating")).unwrap();
        let r = read_at(d, "tg-dev-x1").unwrap();
        assert_eq!(r.state, "creating");
        assert!(r.ip.is_empty());

        // Finalize after the poll: id + ip land, state flips.
        let mut done = r.clone();
        done.state = "ready".into();
        done.instance_id = "42".into();
        done.ip = "203.0.113.7".into();
        write_at(d, &done).unwrap();
        assert_eq!(read_at(d, "tg-dev-x1").unwrap(), done);

        assert_eq!(list_at(d).len(), 1);
        remove_at(d, "tg-dev-x1");
        assert!(read_at(d, "tg-dev-x1").is_none());
        assert!(list_at(d).is_empty());
        // Idempotent remove.
        remove_at(d, "tg-dev-x1");
    }

    #[test]
    fn list_skips_foreign_and_corrupt_files() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        write_at(d, &rec("a", "ready")).unwrap();
        std::fs::write(d.join("junk.json"), b"not json").unwrap();
        std::fs::write(d.join("readme.txt"), b"x").unwrap();
        let names: Vec<String> = list_at(d).into_iter().map(|r| r.name).collect();
        assert_eq!(names, vec!["a"]);
        // A missing dir lists empty, not an error.
        assert!(list_at(&d.join("nope")).is_empty());
    }

    #[test]
    fn list_skips_records_with_mismatched_or_unsafe_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        write_at(d, &rec("valid", "ready")).unwrap();
        std::fs::write(
            d.join("a.json"),
            serde_json::to_vec(&rec("b", "ready")).unwrap(),
        )
        .unwrap();
        std::fs::write(
            d.join("c.json"),
            serde_json::to_vec(&rec("../x", "ready")).unwrap(),
        )
        .unwrap();
        let names: Vec<String> = list_at(d).into_iter().map(|r| r.name).collect();
        assert_eq!(names, vec!["valid"]);
    }

    #[test]
    fn failed_rename_removes_staging_file() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::create_dir(d.join("blocked.json")).unwrap();
        std::fs::write(d.join("blocked.json/child"), b"keep directory nonempty").unwrap();
        assert!(write_at(d, &rec("blocked", "ready")).is_err());
        assert!(std::fs::read_dir(d).unwrap().all(|entry| {
            let path = entry.unwrap().path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            !name.starts_with(".secret.tmp-") && !name.ends_with(".tmp")
        }));
    }

    #[test]
    fn concurrent_writes_publish_complete_record_without_staging_debris() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().to_path_buf();
        let workers: Vec<_> = (0..8)
            .map(|index| {
                let d = d.clone();
                std::thread::spawn(move || {
                    let mut record = rec("shared", "ready");
                    record.instance_id = index.to_string();
                    write_at(&d, &record)
                        .map_err(|error| format!("writer {index} failed: {error:#}"))
                })
            })
            .collect();
        for (index, worker) in workers.into_iter().enumerate() {
            let outcome = worker
                .join()
                .unwrap_or_else(|_| panic!("writer {index} panicked"));
            if let Err(message) = outcome {
                panic!("{message}");
            }
        }
        let record = read_at(&d, "shared").unwrap();
        assert_eq!(record.name, "shared");
        assert_eq!(record.state, "ready");
        assert!(std::fs::read_dir(d).unwrap().all(|entry| {
            let path = entry.unwrap().path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            !name.starts_with(".secret.tmp-") && !name.ends_with(".tmp")
        }));
    }

    #[test]
    fn unsafe_names_cannot_write_outside_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("registry");
        std::fs::create_dir_all(d.join("a")).unwrap();
        let absolute = tmp.path().join("absolute");
        let absolute_json = absolute.with_extension("json");
        let parent = tmp.path().join("x.json");
        std::fs::write(absolute_json.as_path(), b"untouched").unwrap();
        std::fs::write(&parent, b"untouched").unwrap();
        for name in [absolute.to_str().unwrap(), "../x", "a/b", "", "."] {
            assert!(write_at(&d, &rec(name, "creating")).is_err(), "{name:?}");
        }
        assert_eq!(std::fs::read(absolute_json).unwrap(), b"untouched");
        assert_eq!(std::fs::read(parent).unwrap(), b"untouched");
        assert!(std::fs::read_dir(d).unwrap().all(|entry| {
            let entry = entry.unwrap();
            entry.path().is_dir()
        }));
    }

    #[test]
    fn invalid_remove_and_known_hosts_names_stay_within_owned_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("registry");
        std::fs::create_dir_all(&d).unwrap();
        let victim = tmp.path().join("victim.json");
        std::fs::write(&victim, b"untouched").unwrap();
        remove_at(&d, "../victim");
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");

        // Invalid names are refused outright, which is stronger than mapping
        // them beneath an owned root to a pin shared with other invalid names.
        assert!(known_hosts_path("../../x").is_err());
    }

    #[test]
    fn known_hosts_path_refuses_every_invalid_name() {
        let too_long_multibyte = format!("{}é", "a".repeat(62));
        let too_long = "a".repeat(64);
        let names = [
            "".to_string(),
            ".".to_string(),
            "..".to_string(),
            "../x".to_string(),
            "/abs".to_string(),
            "a/b".to_string(),
            "a\\b".to_string(),
            "a\0b".to_string(),
            "a\nb".to_string(),
            "a\u{7f}b".to_string(),
            "é".to_string(),
            "ａ".to_string(),
            "a\u{202e}b".to_string(),
            "-a".to_string(),
            "a-".to_string(),
            "a..b".to_string(),
            ".a".to_string(),
            "a.".to_string(),
            "a_b".to_string(),
            "a b".to_string(),
            too_long,
            too_long_multibyte,
        ];

        for name in names {
            assert!(
                known_hosts_path(&name).is_err(),
                "accepted invalid name {name:?}"
            );
        }
    }

    #[test]
    fn known_hosts_path_keeps_valid_names_beneath_the_pin_root() {
        let max_name = "a".repeat(63);
        for name in ["tg-dev-x1", max_name.as_str(), "a.b-c"] {
            let path = known_hosts_path(name).unwrap();
            assert!(path.starts_with(dir().join("known_hosts.d")));
            assert_eq!(path.file_name().and_then(|part| part.to_str()), Some(name));
        }
    }

    #[test]
    fn checked_name_matrix_matches_the_known_hosts_matrix() {
        let too_long_multibyte = format!("{}é", "a".repeat(62));
        let too_long = "a".repeat(64);
        let names = [
            "".to_string(),
            ".".to_string(),
            "..".to_string(),
            "../x".to_string(),
            "/abs".to_string(),
            "a/b".to_string(),
            "a\\b".to_string(),
            "a\0b".to_string(),
            "a\nb".to_string(),
            "a\u{7f}b".to_string(),
            "é".to_string(),
            "ａ".to_string(),
            "a\u{202e}b".to_string(),
            "-a".to_string(),
            "a-".to_string(),
            "a..b".to_string(),
            ".a".to_string(),
            "a.".to_string(),
            "a_b".to_string(),
            "a b".to_string(),
            too_long,
            too_long_multibyte,
        ];
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("registry");

        for name in names {
            assert!(
                checked_name(&name).is_err(),
                "checked_name accepted {name:?}"
            );
            assert!(
                write_at(&root, &rec(&name, "creating")).is_err(),
                "write_at accepted {name:?}"
            );
            assert!(
                !root.exists(),
                "invalid name {name:?} created registry files"
            );
        }
    }

    #[test]
    fn effective_provider_ids_pass_the_registry_grammar() {
        let wt = Path::new("/work/repo/main");
        let repeated_non_ascii = "é".repeat(40);
        let long = "x".repeat(200);
        let configured = [
            "",
            "{worktree}",
            "{repo}-{worktree}-{hash}",
            "/etc/passwd",
            "../x",
            "a\0b",
            "a\u{202e}b",
            "my_sprite",
            repeated_non_ascii.as_str(),
            long.as_str(),
        ];

        for config in configured {
            let id = thegn_core::envbuild::effective_provider_id(config, wt, Some("repo"));
            assert!(
                checked_name(&id).is_ok(),
                "effective id {id:?} from {config:?}"
            );
        }
    }

    #[test]
    fn provider_id_round_trips_across_registry_and_ssh_identity_surfaces() {
        let worktrees = [
            Path::new("/home/u/code/repo/worktrees/repo/main"),
            Path::new("/home/u/code/repo/worktrees/repo/feature-one"),
            Path::new("/srv/other/repo/worktrees/repo/main"),
        ];
        let templates = [
            "",
            "{worktree}",
            "{repo}-{worktree}",
            "{repo}-{worktree}-{hash}",
            "{slug}",
            "my_sprite",
            "../unsafe/{worktree}",
        ];
        let temp = tempfile::tempdir().unwrap();

        for (case, worktree) in worktrees.iter().enumerate() {
            for (template, configured) in templates.iter().enumerate() {
                let id = thegn_core::envbuild::effective_provider_id_typed(
                    configured,
                    worktree,
                    Some("repo"),
                );
                let id = id.as_str();
                assert_eq!(checked_name(id).unwrap(), id);

                let root = temp.path().join(format!("case-{case}-{template}"));
                write_at(&root, &rec(id, "creating")).unwrap();
                assert_eq!(read_at(&root, id).unwrap().name, id);

                let known_hosts = known_hosts_path(id).unwrap();
                assert_eq!(
                    known_hosts.file_stem().and_then(|stem| stem.to_str()),
                    Some(id)
                );

                let alias = thegn_core::hostkey::host_key_args(
                    thegn_core::hostkey::HostKeyClass::LoopbackTunneled,
                    &thegn_core::hostkey::HostKeyContext {
                        alias: Some(id.to_owned()),
                        ..Default::default()
                    },
                );
                assert!(
                    alias.iter().any(|arg| {
                        arg == &format!("{}={id}", thegn_core::hostkey::HOST_KEY_LITERALS[2])
                    }),
                    "host-key alias argv lost provider id {id:?}: {alias:?}"
                );
            }
        }
    }

    #[test]
    fn write_rejects_symlinked_registry_root() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        let link = tmp.path().join("link");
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
        assert!(write_at(&link, &rec("a", "ready")).is_err());
        assert!(!real.join("a.json").exists());
    }

    #[test]
    fn read_rejects_record_with_mismatched_body_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::write(
            d.join("a.json"),
            serde_json::to_vec(&rec("b", "ready")).unwrap(),
        )
        .unwrap();
        assert!(read_at(d, "a").is_none());
    }

    #[test]
    fn read_and_list_reject_symlinked_records() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("registry");
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&d).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(
            outside.join("x.json"),
            serde_json::to_vec(&rec("x", "ready")).unwrap(),
        )
        .unwrap();
        if let Err(error) =
            thegn_core::fsperm::create_symlink(&outside.join("x.json"), &d.join("x.json"), false)
        {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create test symlink: {error}");
        }
        assert!(read_at(&d, "x").is_none());
        assert!(list_at(&d).is_empty());
    }

    #[test]
    fn remove_does_not_follow_symlinked_known_hosts_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("registry");
        let victim = tmp.path().join("victim");
        std::fs::create_dir(&d).unwrap();
        std::fs::create_dir(&victim).unwrap();
        std::fs::write(victim.join("a"), b"keep").unwrap();
        if let Err(error) =
            thegn_core::fsperm::create_symlink(&victim, &d.join("known_hosts.d"), true)
        {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create test symlink: {error}");
        }
        remove_at(&d, "a");
        assert!(victim.join("a").exists());
    }

    #[test]
    fn remove_does_not_follow_symlinked_registry_root() {
        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("victim");
        let link = tmp.path().join("registry");
        std::fs::create_dir(&victim).unwrap();
        std::fs::write(victim.join("a.json"), b"keep").unwrap();
        if let Err(error) = thegn_core::fsperm::create_symlink(&victim, &link, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create test symlink: {error}");
        }
        remove_at(&link, "a");
        assert!(victim.join("a.json").exists());
    }

    #[test]
    fn concurrent_reserves_never_exceed_the_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(12));
        let workers: Vec<_> = (0..12)
            .map(|index| {
                let dir = dir.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let record = rec(&format!("n{index}"), "creating");
                    barrier.wait();
                    reserve_at(&dir, &record, 3, ReserveScope::All)
                })
            })
            .collect();
        let mut reserved = 0;
        let mut refused = 0;
        for worker in workers {
            match worker.join().unwrap() {
                Ok(()) => reserved += 1,
                Err(ReserveError::AtCap { .. }) => refused += 1,
                Err(ReserveError::OwnedByOther { .. }) => {
                    panic!("owner refusal is not expected for distinct names")
                }
                Err(ReserveError::OtherAccount { .. }) => {
                    panic!("account refusal is not expected for unstamped records")
                }
                Err(ReserveError::Store(error)) => panic!("reservation store error: {error}"),
            }
        }
        assert_eq!(reserved, 3);
        assert_eq!(refused, 9);
        assert_eq!(list_at(&dir).len(), 3);
    }

    #[test]
    fn new_create_reservation_refuses_an_existing_ambiguous_name() {
        let tmp = tempfile::tempdir().unwrap();
        let first = rec("tg-a-x1", "creating");
        reserve_new_at(tmp.path(), &first, 5, ReserveScope::All).unwrap();

        let retry = rec("tg-a-x1", "creating");
        let error = reserve_new_at(tmp.path(), &retry, 5, ReserveScope::All)
            .expect_err("an unresolved create must not be overwritten");
        assert!(matches!(error, ReserveError::Store(_)));
        assert_eq!(read_at(tmp.path(), "tg-a-x1"), Some(first));
    }

    #[test]
    fn new_create_reservation_reports_owner_conflicts_before_duplicate_name() {
        let tmp = tempfile::tempdir().unwrap();
        let existing = VpsRecord {
            owner: worktree_owner(b"/worktree/owner-a"),
            ..rec("tg-a-x1", "creating")
        };
        reserve_new_at(tmp.path(), &existing, 5, ReserveScope::All).unwrap();

        let candidate = VpsRecord {
            owner: worktree_owner(b"/worktree/owner-b"),
            ..rec("tg-a-x1", "creating")
        };
        assert!(matches!(
            reserve_new_at(tmp.path(), &candidate, 5, ReserveScope::All),
            Err(ReserveError::OwnedByOther { name }) if name == "tg-a-x1"
        ));
    }

    #[test]
    fn corrupt_and_unreadable_records_count_as_occupied() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("bad.json"), b"{not json").unwrap();
        write_at(dir, &rec("valid", "creating")).unwrap();

        assert!(matches!(
            reserve_at(dir, &rec("blocked", "creating"), 2, ReserveScope::All),
            Err(ReserveError::AtCap {
                occupied: 2,
                cap: 2
            })
        ));
        reserve_at(dir, &rec("allowed", "creating"), 3, ReserveScope::All).unwrap();
        std::fs::create_dir(dir.join("unreadable.json")).unwrap();
        let result = reserve_at(
            dir,
            &rec("blocked-by-unreadable", "creating"),
            4,
            ReserveScope::All,
        );
        assert!(
            matches!(
                &result,
                Err(ReserveError::AtCap {
                    occupied: 4,
                    cap: 4
                })
            ),
            "unexpected reservation result: {result:?}"
        );
    }

    #[test]
    fn provider_scope_counts_own_and_unknown_records_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_at(dir, &rec("hetzner", "creating")).unwrap();
        std::fs::write(dir.join("unknown.json"), b"{not json").unwrap();

        let blocked = reserve_at(
            dir,
            &rec("fly-blocked", "creating"),
            1,
            ReserveScope::Provider("fly"),
        );
        assert!(
            matches!(
                &blocked,
                Err(ReserveError::AtCap {
                    occupied: 1,
                    cap: 1
                })
            ),
            "unexpected reservation result: {blocked:?}"
        );
        assert_eq!(list_at(dir).len(), 1, "failed reservation wrote a record");
        reserve_at(
            dir,
            &rec("fly-allowed", "creating"),
            2,
            ReserveScope::Provider("fly"),
        )
        .unwrap();
        assert_eq!(list_at(dir).len(), 2);

        let only_hetzner = tempfile::tempdir().unwrap();
        write_at(only_hetzner.path(), &rec("hetzner", "creating")).unwrap();
        reserve_at(
            only_hetzner.path(),
            &rec("fly", "creating"),
            1,
            ReserveScope::Provider("fly"),
        )
        .unwrap();
    }

    #[test]
    fn reserve_refuses_symlinked_root_and_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        let root_link = tmp.path().join("root-link");
        std::fs::create_dir(&real).unwrap();
        if let Err(error) = thegn_core::fsperm::create_symlink(&real, &root_link, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create test symlink: {error}");
        }
        assert!(matches!(
            reserve_at(&root_link, &rec("root", "creating"), 1, ReserveScope::All),
            Err(ReserveError::Store(_))
        ));
        assert!(!real.join(RESERVE_LOCK).exists());
        assert!(!real.join("root.json").exists());

        let dir = tmp.path().join("registry");
        std::fs::create_dir(&dir).unwrap();
        let outside = tmp.path().join("outside-lock");
        std::fs::write(&outside, b"leave unchanged").unwrap();
        if let Err(error) =
            thegn_core::fsperm::create_symlink(&outside, &dir.join(RESERVE_LOCK), false)
        {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create test symlink: {error}");
        }
        assert!(matches!(
            reserve_at(&dir, &rec("lock", "creating"), 1, ReserveScope::All),
            Err(ReserveError::Store(_))
        ));
        assert_eq!(std::fs::read(&outside).unwrap(), b"leave unchanged");
        assert!(!dir.join("lock.json").exists());
    }

    #[test]
    fn list_ignores_the_lock_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let record = rec("reserved", "creating");
        reserve_at(dir, &record, 1, ReserveScope::All).unwrap();
        assert_eq!(list_at(dir), vec![record]);
    }

    #[test]
    fn intent_guard_clears_pre_create_failure_and_preserves_ambiguous_intent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let cleanup = rec("cleanup", "creating");
        reserve_at(dir, &cleanup, 1, ReserveScope::All).unwrap();
        drop(IntentGuard::for_record_at(dir, &cleanup));
        assert!(read_at(dir, "cleanup").is_none());

        let preserve = rec("preserve", "creating");
        reserve_at(dir, &preserve, 1, ReserveScope::All).unwrap();
        let mut guard = IntentGuard::for_record_at(dir, &preserve);
        guard.preserve();
        drop(guard);
        assert_eq!(read_at(dir, "preserve").unwrap().state, "creating");
    }

    #[test]
    fn intent_guard_preserves_a_replacement_record() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let original = rec("replaced", "creating");
        let original = VpsRecord {
            intent_id: Some("intent-first".into()),
            ..original
        };
        reserve_at(dir, &original, 1, ReserveScope::All).unwrap();
        let guard = IntentGuard::for_record_at(dir, &original);

        let replacement = VpsRecord {
            intent_id: Some("intent-second".into()),
            ..original.clone()
        };
        reserve_checked_replacement_at(dir, &replacement, 1, ReserveScope::All, |_| Ok(()))
            .unwrap();
        drop(guard);

        assert_eq!(read_at(dir, "replaced"), Some(replacement));
    }

    #[test]
    fn bake_names_are_recognised_exactly() {
        assert!(is_bake_name("tg-bake-00010203fafbfeff"));
        assert!(!is_bake_name("tg-bake-00010203fafbfee"));
        assert!(!is_bake_name("tg-bake-00010203fafbfeff0"));
        assert!(!is_bake_name("tg-bake-00010203FAFBFEFF"));
        assert!(!is_bake_name("tg-bake-0001020304050607.x"));
        assert!(!is_bake_name("tg-auto-cx32-ab"));
        assert!(!is_bake_name(""));
    }

    #[test]
    fn owner_mismatch_refuses_reservation_before_counting() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut existing = rec("tg-a-x1", "ready");
        existing.owner = worktree_owner(b"/worktree/owner-a");
        write_at(dir, &existing).unwrap();
        let candidate = VpsRecord {
            owner: worktree_owner(b"/worktree/owner-b"),
            ..rec("tg-a-x1", "creating")
        };

        assert!(matches!(
            reserve_at(dir, &candidate, 0, ReserveScope::All),
            Err(ReserveError::OwnedByOther { name }) if name == "tg-a-x1"
        ));
        assert_eq!(read_at(dir, "tg-a-x1").unwrap().owner, existing.owner);
    }

    #[test]
    fn legacy_record_is_claimed_on_first_owned_reservation() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_at(dir, &rec("tg-a-x1", "ready")).unwrap();
        let candidate = VpsRecord {
            owner: worktree_owner(b"/worktree/owner-b"),
            ..rec("tg-a-x1", "creating")
        };

        reserve_at(dir, &candidate, 5, ReserveScope::All).unwrap();

        assert_eq!(read_at(dir, "tg-a-x1").unwrap().owner, candidate.owner);
    }

    #[test]
    fn owner_less_rewrite_keeps_the_binding() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut existing = rec("tg-a-x1", "creating");
        existing.owner = worktree_owner(b"/worktree/owner-a");
        write_at(dir, &existing).unwrap();
        write_at(dir, &rec("tg-a-x1", "ready")).unwrap();

        assert_eq!(read_at(dir, "tg-a-x1").unwrap().owner, existing.owner);
    }

    #[test]
    fn ownerless_rewrite_refuses_unreadable_existing_record() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join("tg-a-x1.json");
        let malformed = b"not json";
        std::fs::write(&path, malformed).unwrap();

        assert!(write_at(dir, &rec("tg-a-x1", "ready")).is_err());
        assert_eq!(std::fs::read(path).unwrap(), malformed);
    }

    #[test]
    fn worktree_owner_is_versioned_and_path_exact() {
        let owner = worktree_owner(b"/w/a");
        assert_eq!(owner, worktree_owner(b"/w/a"));
        assert_ne!(owner, worktree_owner(b"/w/a/"));
        assert!(owner.starts_with("wt1-"));
        assert_eq!(owner.len(), 36);
    }

    #[test]
    fn old_json_without_owner_parses() {
        let json = r#"{"name":"tg-a-x1","provider":"hetzner","state":"ready","instance_id":"i-1","ip":"192.0.2.1","created_at":7}"#;
        let record: VpsRecord = serde_json::from_str(json).unwrap();
        assert!(record.owner.is_empty());
        assert!(record.intent_id.is_none());
        let encoded = serde_json::to_value(record).unwrap();
        assert!(encoded.get("owner").is_none());
        assert!(encoded.get("intent_id").is_none());
    }

    #[test]
    fn account_fingerprint_is_deterministic_and_credential_free() {
        let account = account_fingerprint("hetzner", "api.example", "HCLOUD_TOKEN");
        assert_eq!(
            account,
            account_fingerprint("hetzner", "api.example", "HCLOUD_TOKEN")
        );
        assert!(account.starts_with("acct1-"));
        assert_eq!(account.len(), 38);
        assert!(account[6..].bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(!account.contains("HCLOUD_TOKEN"));
        assert_ne!(
            account,
            account_fingerprint("fly", "api.example", "HCLOUD_TOKEN")
        );
        assert_ne!(
            account,
            account_fingerprint("hetzner", "other.example", "HCLOUD_TOKEN")
        );
        assert_ne!(
            account,
            account_fingerprint("hetzner", "api.example", "HCLOUD_TOKEN_WORK")
        );
    }

    #[test]
    fn account_reserve_refuses_a_record_of_another_account() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut first = rec("tg-a-x1", "creating");
        first.account = account_fingerprint("hetzner", "api.example", "TOKEN_A");
        reserve_at(dir, &first, 5, ReserveScope::All).unwrap();

        let mut second = rec("tg-a-x1", "creating");
        second.account = account_fingerprint("hetzner", "api.example", "TOKEN_B");
        assert!(matches!(
            reserve_at(dir, &second, 5, ReserveScope::All),
            Err(ReserveError::OtherAccount { name }) if name == "tg-a-x1"
        ));
        assert_eq!(read_at(dir, "tg-a-x1").unwrap().account, first.account);
    }

    #[test]
    fn account_legacy_json_without_account_still_parses() {
        let json = r#"{"name":"tg-a-x1","provider":"hetzner","state":"ready","instance_id":"i-1","ip":"192.0.2.1","created_at":7}"#;
        let record: VpsRecord = serde_json::from_str(json).unwrap();
        assert!(record.account.is_empty());
        let encoded = serde_json::to_value(rec("tg-a-x1", "ready")).unwrap();
        assert!(encoded.get("account").is_none());
    }

    #[test]
    fn account_empty_rewrite_preserves_existing_stamp() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut stamped = rec("tg-a-x1", "ready");
        stamped.account = account_fingerprint("hetzner", "api.example", "TOKEN_A");
        write_at(dir, &stamped).unwrap();

        let mut rewrite = rec("tg-a-x1", "ready");
        rewrite.ip = "192.0.2.9".into();
        write_at(dir, &rewrite).unwrap();

        assert_eq!(read_at(dir, "tg-a-x1").unwrap().account, stamped.account);
    }

    #[test]
    fn known_hosts_dir_is_created_private_beneath_the_registry_root() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("vps");

        let path = ensure_known_hosts_dir_at(&d).unwrap();

        assert_eq!(path, d.join("known_hosts.d"));
        assert!(path.is_dir());
        for directory in [&d, &path] {
            assert!(
                thegn_core::fsperm::mode_bits(directory)
                    .unwrap()
                    .is_none_or(|mode| mode & 0o777 == 0o700)
            );
        }
    }

    #[test]
    fn known_hosts_dir_refuses_a_symlinked_leaf() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("vps");
        write_at(&d, &rec("a", "ready")).unwrap();
        let victim = tmp.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        std::fs::write(victim.join("keep"), b"unchanged").unwrap();
        let mode_before = thegn_core::fsperm::mode_bits(&victim).unwrap();
        let link = d.join("known_hosts.d");
        if let Err(error) = thegn_core::fsperm::create_symlink(&victim, &link, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create test symlink: {error}");
        }

        assert!(ensure_known_hosts_dir_at(&d).is_err());
        assert_eq!(std::fs::read(victim.join("keep")).unwrap(), b"unchanged");
        assert_eq!(thegn_core::fsperm::mode_bits(&victim).unwrap(), mode_before);
    }

    #[test]
    fn write_tightens_an_existing_registry_root_to_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("vps");
        std::fs::create_dir(&d).unwrap();

        write_at(&d, &rec("a", "ready")).unwrap();

        assert!(
            thegn_core::fsperm::mode_bits(&d)
                .unwrap()
                .is_none_or(|mode| mode & 0o777 == 0o700)
        );
        assert!(
            thegn_core::fsperm::mode_bits(&d.join("a.json"))
                .unwrap()
                .is_none_or(|mode| mode & 0o777 == 0o600)
        );
    }

    #[test]
    fn remove_removes_the_known_hosts_pin_through_the_private_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("vps");
        write_at(&d, &rec("a", "ready")).unwrap();
        let known_hosts = ensure_known_hosts_dir_at(&d).unwrap();
        std::fs::write(known_hosts.join("a"), b"pinned key").unwrap();

        remove_at(&d, "a");

        assert!(!d.join("a.json").exists());
        assert!(!known_hosts.join("a").exists());
    }

    #[test]
    fn remove_known_hosts_pin_removes_only_the_named_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("vps");
        write_at(&d, &rec("a", "ready")).unwrap();
        let known_hosts = ensure_known_hosts_dir_at(&d).unwrap();
        std::fs::write(known_hosts.join("a"), b"key a").unwrap();
        std::fs::write(known_hosts.join("b"), b"key b").unwrap();

        remove_known_hosts_pin_at(&d, "a").unwrap();

        assert!(!known_hosts.join("a").exists());
        assert!(known_hosts.join("b").exists());
        assert!(read_at(&d, "a").is_some());
    }

    #[test]
    fn remove_known_hosts_pin_is_ok_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("vps");
        assert!(remove_known_hosts_pin_at(&d, "a").is_ok());

        write_at(&d, &rec("a", "ready")).unwrap();
        assert!(remove_known_hosts_pin_at(&d, "a").is_ok());

        let known_hosts = ensure_known_hosts_dir_at(&d).unwrap();
        assert!(remove_known_hosts_pin_at(&d, "a").is_ok());
        assert!(remove_known_hosts_pin_at(&d, "../x").is_err());
        assert!(known_hosts.exists());
    }

    #[test]
    fn remove_known_hosts_pin_refuses_a_symlinked_known_hosts_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("registry");
        let victim = tmp.path().join("victim");
        std::fs::create_dir(&d).unwrap();
        std::fs::create_dir(&victim).unwrap();
        std::fs::write(victim.join("a"), b"keep").unwrap();
        if let Err(error) =
            thegn_core::fsperm::create_symlink(&victim, &d.join("known_hosts.d"), true)
        {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create test symlink: {error}");
        }

        assert!(remove_known_hosts_pin_at(&d, "a").is_err());
        assert!(victim.join("a").exists());
    }

    #[test]
    fn reads_and_listing_stay_on_the_held_root_after_a_swap() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("vps");
        write_at(&d, &rec("a", "ready")).unwrap();
        let root = open_root(&d, false).unwrap().unwrap();
        let moved = tmp.path().join("moved");
        std::fs::rename(&d, &moved).unwrap();
        write_at(&d, &rec("b", "ready")).unwrap();

        assert_eq!(read_in(&root, "a"), Some(rec("a", "ready")));
        assert!(read_in(&root, "b").is_none());
        let (records, unreadable) = records_in(&root).unwrap();
        assert_eq!(records, vec![rec("a", "ready")]);
        assert!(unreadable.is_empty());
    }

    #[test]
    fn reserve_lock_is_created_owner_only_beneath_the_registry_root() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("vps");

        reserve_at(&d, &rec("a", "creating"), 1, ReserveScope::All).unwrap();

        assert!(
            thegn_core::fsperm::mode_bits(&d.join(RESERVE_LOCK))
                .unwrap()
                .is_none_or(|mode| mode & 0o777 == 0o600)
        );
    }

    #[test]
    fn occupied_count_skips_the_lock_and_counts_unreadable_records() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("vps");
        write_at(&d, &rec("ready", "ready")).unwrap();
        std::fs::write(d.join("bad.json"), b"not json").unwrap();

        assert!(matches!(
            reserve_at(&d, &rec("new", "creating"), 2, ReserveScope::All),
            Err(ReserveError::AtCap {
                occupied: 2,
                cap: 2
            })
        ));
    }

    #[test]
    fn ordinary_reservation_keeps_same_name_counted_at_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let existing = rec("same", "creating");
        write_at(dir, &existing).unwrap();

        assert!(matches!(
            reserve_at(dir, &existing, 1, ReserveScope::All),
            Err(ReserveError::AtCap {
                occupied: 1,
                cap: 1
            })
        ));
        assert_eq!(read_checked_at(dir, "same").unwrap(), Some(existing));
    }

    #[test]
    fn replacement_scan_excludes_candidate_removed_after_strict_read() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write_at(dir, &rec("a", "creating")).unwrap();
        write_at(dir, &rec("b", "creating")).unwrap();
        assert!(matches!(
            reserve_checked_inner_at(
                dir,
                &rec("a", "creating"),
                1,
                ReserveScope::All,
                |_| Ok(()),
                true,
                || remove_at(dir, "a"),
            ),
            Err(ReserveError::AtCap {
                occupied: 1,
                cap: 1
            })
        ));
    }

    #[test]
    fn account_capacity_ignores_records_of_another_account() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let account_a = account_fingerprint("hetzner", "api.example", "TOKEN_A");
        let account_b = account_fingerprint("hetzner", "api.example", "TOKEN_B");
        let mut first = rec("a-one", "creating");
        first.account = account_a.clone();
        write_at(dir, &first).unwrap();
        let mut second = rec("a-two", "creating");
        second.account = account_a;
        write_at(dir, &second).unwrap();

        let mut candidate = rec("b-one", "creating");
        candidate.account = account_b;
        let result = reserve_at(dir, &candidate, 1, ReserveScope::All);
        assert!(
            matches!(&result, Ok(())),
            "unexpected reservation result: {result:?}"
        );
        assert_eq!(read_at(dir, "b-one"), Some(candidate));
    }

    #[test]
    fn account_capacity_provider_scope_combines_with_account() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let account_a = account_fingerprint("hetzner", "api.example", "TOKEN_A");
        let account_b = account_fingerprint("hetzner", "api.example", "TOKEN_B");
        let mut existing = rec("a-fly", "creating");
        existing.provider = "fly".into();
        existing.account = account_a;
        write_at(dir, &existing).unwrap();

        let mut candidate = rec("b-fly", "creating");
        candidate.provider = "fly".into();
        candidate.account = account_b;
        let result = reserve_at(dir, &candidate, 1, ReserveScope::Provider("fly"));
        assert!(
            matches!(&result, Ok(())),
            "unexpected reservation result: {result:?}"
        );
        assert_eq!(read_at(dir, "b-fly"), Some(candidate));
    }

    #[test]
    fn account_capacity_counts_same_account_and_legacy_records() {
        // positive control
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut stamped = rec("same-account", "creating");
        stamped.account = account_fingerprint("hetzner", "api.example", "TOKEN_A");
        write_at(dir, &stamped).unwrap();
        write_at(dir, &rec("legacy", "creating")).unwrap();

        let mut candidate = rec("blocked", "creating");
        candidate.account = stamped.account;
        let result = reserve_at(dir, &candidate, 2, ReserveScope::All);
        assert!(
            matches!(
                &result,
                Err(ReserveError::AtCap {
                    occupied: 2,
                    cap: 2
                })
            ),
            "unexpected reservation result: {result:?}"
        );
    }

    #[test]
    fn account_capacity_counts_unreadable_records_for_every_account() {
        // positive control
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("bad.json"), b"{not json").unwrap();

        let mut candidate = rec("blocked", "creating");
        candidate.account = account_fingerprint("hetzner", "api.example", "TOKEN_B");
        let result = reserve_at(dir, &candidate, 1, ReserveScope::All);
        assert!(
            matches!(
                &result,
                Err(ReserveError::AtCap {
                    occupied: 1,
                    cap: 1
                })
            ),
            "unexpected reservation result: {result:?}"
        );
    }

    #[test]
    fn account_capacity_unstamped_candidate_counts_every_account() {
        // positive control
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut account_a = rec("account-a", "creating");
        account_a.account = account_fingerprint("hetzner", "api.example", "TOKEN_A");
        write_at(dir, &account_a).unwrap();
        let mut account_b = rec("account-b", "creating");
        account_b.account = account_fingerprint("hetzner", "api.example", "TOKEN_B");
        write_at(dir, &account_b).unwrap();

        let result = reserve_at(dir, &rec("unstamped", "creating"), 2, ReserveScope::All);
        assert!(
            matches!(
                &result,
                Err(ReserveError::AtCap {
                    occupied: 2,
                    cap: 2
                })
            ),
            "unexpected reservation result: {result:?}"
        );
    }

    #[test]
    fn create_lock_opens_in_the_registry_root_and_is_never_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        let _lock = open_lock_at(dir, MACHINE0_CREATE_LOCK).unwrap();
        assert!(dir.join(MACHINE0_CREATE_LOCK).exists());
        assert!(
            thegn_core::fsperm::mode_bits(&dir.join(MACHINE0_CREATE_LOCK))
                .unwrap()
                .is_none_or(|mode| mode & 0o777 == 0o600)
        );

        let record = rec("a", "creating");
        reserve_at(dir, &record, 1, ReserveScope::All).unwrap();
        assert_eq!(list_at(dir), vec![record]);
    }

    #[test]
    fn create_lock_refuses_unknown_names_and_a_symlinked_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("registry");
        std::fs::create_dir(&dir).unwrap();

        assert!(open_lock_at(&dir, "../x.lock").is_err());
        assert!(open_lock_at(&dir, "x.json").is_err());
        assert!(open_lock_at(&dir, ".other.lock").is_err());

        let outside = tmp.path().join("outside-lock");
        std::fs::write(&outside, b"leave unchanged").unwrap();
        if let Err(error) =
            thegn_core::fsperm::create_symlink(&outside, &dir.join(MACHINE0_CREATE_LOCK), false)
        {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create test symlink: {error}");
        }
        assert!(open_lock_at(&dir, MACHINE0_CREATE_LOCK).is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"leave unchanged");
    }

    fn scoped_row(
        provider: &str,
        authority: &str,
        account: &str,
        controller: &str,
        name: &str,
    ) -> ScopedRecord {
        let key = ScopedKey::new(provider, authority, account, controller, name).unwrap();
        let mut record = rec(name, "creating");
        record.provider = provider.to_owned();
        record.account = account.to_owned();
        ScopedRecord::new(key, record).unwrap()
    }

    fn migration_proof(key: ScopedKey, snapshot: VpsRecord) -> LegacyMigrationProof {
        LegacyMigrationProof {
            resource_id: snapshot.instance_id.clone(),
            key,
            snapshot,
        }
    }

    #[test]
    fn scoped_records_separate_provider_authority_account_and_controller() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let rows = [
            scoped_row("hetzner", "https://api.example", "acct-a", "ctl-a", "same"),
            scoped_row("hetzner", "https://api.example", "acct-b", "ctl-a", "same"),
            scoped_row("fly", "https://api.example", "acct-a", "ctl-a", "same"),
            scoped_row(
                "hetzner",
                "https://other.example",
                "acct-a",
                "ctl-a",
                "same",
            ),
            scoped_row("hetzner", "https://api.example", "acct-a", "ctl-b", "same"),
        ];
        for row in &rows {
            reserve_scoped_at(dir, row, 5).unwrap();
            assert_eq!(read_scoped_at(dir, &row.key).unwrap(), Some(row.clone()));
        }
        assert_eq!(
            std::fs::read_dir(dir.join(SCOPED_RECORDS_DIR))
                .unwrap()
                .count(),
            5
        );
    }

    #[test]
    fn address_refresh_requires_the_observed_ready_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut ready = scoped_row("hetzner", "https://api.example", "acct", "ctl", "refresh");
        ready.record.state = "ready".into();
        ready.record.instance_id = "server-1".into();
        ready.record.ip = "192.0.2.1".into();
        reserve_scoped_at(dir, &ready, 1).unwrap();

        let mut refreshed = ready.clone();
        refreshed.record.ip = "192.0.2.2".into();
        assert!(refresh_scoped_address_at(dir, &ready.key, Some(&ready), &refreshed).unwrap());
        let current = read_scoped_at(dir, &ready.key).unwrap().unwrap();
        assert_eq!(current.record.ip, "192.0.2.2");
        assert_eq!(current.record.state, "ready");

        let mut creating = current.clone();
        creating.record.state = "creating".into();
        assert!(compare_update_scoped_at(dir, &ready.key, &current, &creating).unwrap());
        assert!(!refresh_scoped_address_at(dir, &ready.key, Some(&current), &refreshed).unwrap());
        assert_eq!(read_scoped_at(dir, &ready.key).unwrap(), Some(creating));
        assert!(has_scoped_name_at(dir, "refresh").unwrap());
    }

    #[test]
    fn legacy_reaper_quarantine_detects_scoped_only_and_dual_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let scoped = scoped_row("hetzner", "https://api.example", "acct", "ctl", "auto-host");
        reserve_scoped_at(dir, &scoped, 1).unwrap();
        assert!(has_scoped_name_at(dir, "auto-host").unwrap());

        let mut legacy = rec("auto-host", "ready");
        legacy.provider = "hetzner".into();
        legacy.account = "acct".into();
        write_at(dir, &legacy).unwrap();
        assert!(has_scoped_name_at(dir, "auto-host").unwrap());
    }

    #[test]
    fn canonical_authorities_share_capacity_and_credentials_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let first = scoped_row("hetzner", "https://api.example", "acct-a", "ctl-a", "one");
        let second = scoped_row(
            "hetzner",
            "https://API.EXAMPLE:443/",
            "acct-a",
            "ctl-b",
            "two",
        );
        assert_eq!(first.key.authority, second.key.authority);
        reserve_scoped_at(dir, &first, 1).unwrap();
        assert!(matches!(
            reserve_scoped_at(dir, &second, 1),
            Err(ReserveError::AtCap {
                occupied: 1,
                cap: 1
            })
        ));
        assert!(
            ScopedKey::new(
                "hetzner",
                "https://user:secret@api.example",
                "acct-a",
                "ctl-a",
                "three"
            )
            .is_err()
        );
    }

    #[test]
    fn scoped_capacity_counts_sibling_controllers_and_ambiguous_legacy_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let first = scoped_row("hetzner", "https://api.example", "acct-a", "ctl-a", "one");
        let sibling = scoped_row("hetzner", "https://api.example", "acct-a", "ctl-b", "two");
        reserve_scoped_at(dir, &first, 2).unwrap();
        reserve_scoped_at(dir, &sibling, 2).unwrap();
        let third = scoped_row("hetzner", "https://api.example", "acct-a", "ctl-c", "three");
        assert!(matches!(
            reserve_scoped_at(dir, &third, 2),
            Err(ReserveError::AtCap {
                occupied: 2,
                cap: 2
            })
        ));

        let legacy = rec("legacy", "ready");
        write_at(dir, &legacy).unwrap();
        assert!(matches!(
            reserve_scoped_at(dir, &third, 3),
            Err(ReserveError::AtCap {
                occupied: 3,
                cap: 3
            })
        ));
    }

    #[test]
    fn scoped_reservation_only_conflicts_with_potentially_matching_legacy_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut other_provider = rec("new", "ready");
        other_provider.provider = "sprites".to_owned();
        other_provider.account = "acct-a".to_owned();
        write_at(dir, &other_provider).unwrap();
        let reservation = scoped_row("hetzner", "https://api.example", "acct-a", "ctl-a", "new");
        reserve_scoped_at(dir, &reservation, 2).unwrap();

        let other_account_dir = tmp.path().join("other-account-registry");
        let mut other_account = rec("new", "ready");
        other_account.account = "acct-b".to_owned();
        write_at(&other_account_dir, &other_account).unwrap();
        let same_name_other_account =
            scoped_row("hetzner", "https://api.example", "acct-a", "ctl-a", "new");
        reserve_scoped_at(&other_account_dir, &same_name_other_account, 1).unwrap();

        let matching = rec("matching", "ready");
        write_at(dir, &matching).unwrap();
        let blocked = scoped_row(
            "hetzner",
            "https://api.example",
            "acct-a",
            "ctl-a",
            "matching",
        );
        assert!(matches!(
            reserve_scoped_at(dir, &blocked, 4),
            Err(ReserveError::Store(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn scoped_capacity_counts_non_utf8_legacy_json_names() {
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let root = open_root(dir, true).unwrap().unwrap();
        let non_utf8_name = std::ffi::OsStr::from_bytes(b"bad-\xff.json");
        std::fs::write(root.path().join(non_utf8_name), b"not json").unwrap();
        let candidate = scoped_row("hetzner", "https://api.example", "acct-a", "ctl-a", "new");

        assert!(matches!(
            reserve_scoped_at(dir, &candidate, 1),
            Err(ReserveError::AtCap {
                occupied: 1,
                cap: 1
            })
        ));
    }

    #[test]
    fn scoped_compare_update_and_remove_require_exact_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let original = scoped_row("hetzner", "https://api.example", "acct-a", "ctl-a", "same");
        let sibling = scoped_row("hetzner", "https://api.example", "acct-a", "ctl-b", "same");
        reserve_scoped_at(dir, &original, 2).unwrap();
        reserve_scoped_at(dir, &sibling, 2).unwrap();
        let mut changed = original.clone();
        changed.record.state = "ready".to_owned();
        assert!(!compare_update_scoped_at(dir, &original.key, &changed, &changed).unwrap());
        assert!(compare_update_scoped_at(dir, &original.key, &original, &changed).unwrap());
        assert!(!compare_remove_scoped_at(dir, &original.key, &original).unwrap());
        assert!(compare_remove_scoped_at(dir, &original.key, &changed).unwrap());
        assert_eq!(read_scoped_at(dir, &original.key).unwrap(), None);
        assert_eq!(read_scoped_at(dir, &sibling.key).unwrap(), Some(sibling));
    }

    #[test]
    fn scoped_reader_rejects_malformed_and_mismatched_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let row = scoped_row("hetzner", "https://api.example", "acct-a", "ctl-a", "same");
        let root = open_root(dir, true).unwrap().unwrap();
        let scoped = open_scoped_dir(&root, true).unwrap().unwrap();
        let path = scoped_path(&row.key).unwrap();
        scoped.write_owner_only_atomic(&path, b"not json").unwrap();
        assert!(read_scoped_at(dir, &row.key).is_err());
        scoped.remove_file(&path).unwrap();
        let wrong = ScopedRecord {
            key: row.key.clone(),
            record: rec("different", "creating"),
        };
        scoped
            .write_owner_only_atomic(&path, &serde_json::to_vec(&wrong).unwrap())
            .unwrap();
        assert!(read_scoped_at(dir, &row.key).is_err());
        scoped.remove_file(&path).unwrap();
        let malformed_other = scoped_row(
            "hetzner",
            "https://api.example",
            "acct-a",
            "ctl-a",
            "malformed-other",
        );
        scoped
            .write_owner_only_atomic(&scoped_path(&malformed_other.key).unwrap(), b"not json")
            .unwrap();
        assert!(matches!(
            reserve_scoped_at(dir, &row, 1),
            Err(ReserveError::AtCap {
                occupied: 1,
                cap: 1
            })
        ));
    }

    #[test]
    fn scoped_directory_creation_stays_beneath_the_held_root_after_path_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("registry");
        std::fs::create_dir(&dir).unwrap();
        let root = open_root(&dir, false).unwrap().unwrap();
        let moved = tmp.path().join("held-registry");
        std::fs::rename(&dir, &moved).unwrap();
        std::fs::create_dir(&dir).unwrap();

        let scoped = open_scoped_dir(&root, true).unwrap().unwrap();
        let row = scoped_row("hetzner", "https://api.example", "acct-a", "ctl-a", "same");
        write_scoped_in(&scoped, &row).unwrap();
        assert!(moved.join(SCOPED_RECORDS_DIR).is_dir());
        assert!(!dir.join(SCOPED_RECORDS_DIR).exists());
    }

    #[cfg(unix)]
    #[test]
    fn scoped_directory_open_rejects_a_symlinked_child() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("registry");
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(&outside).unwrap();
        if let Err(error) =
            thegn_core::fsperm::create_symlink(&outside, &dir.join(SCOPED_RECORDS_DIR), true)
        {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create scoped-directory symlink fixture: {error}");
        }
        let key =
            ScopedKey::new("hetzner", "https://api.example", "acct-a", "ctl-a", "same").unwrap();
        assert!(read_scoped_at(&dir, &key).is_err());
        assert!(matches!(
            reserve_scoped_at(
                &dir,
                &scoped_row("hetzner", "https://api.example", "acct-a", "ctl-a", "same"),
                1
            ),
            Err(ReserveError::Store(_))
        ));
    }

    #[test]
    fn scoped_migration_rechecks_legacy_snapshot_and_publishes_before_retirement() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut legacy = rec("same", "ready");
        legacy.instance_id = "provider-resource-1".to_owned();
        write_at(dir, &legacy).unwrap();
        assert!(ScopedKey::new("hetzner", "https://api.example", "", "ctl-a", "same").is_err());

        let mut snapshot = legacy.clone();
        snapshot.account = "acct-a".to_owned();
        write_at(dir, &snapshot).unwrap();
        let key =
            ScopedKey::new("hetzner", "https://api.example", "acct-a", "ctl-a", "same").unwrap();
        let proof = migration_proof(key.clone(), snapshot.clone());
        let mut stale_snapshot = snapshot.clone();
        stale_snapshot.state = "creating".to_owned();
        let stale = migration_proof(key.clone(), stale_snapshot);
        assert!(migrate_legacy_scoped_at(dir, &key, &stale).is_err());
        let missing_id = LegacyMigrationProof {
            resource_id: String::new(),
            ..proof.clone()
        };
        assert!(migrate_legacy_scoped_at(dir, &key, &missing_id).is_err());
        let other_controller = ScopedKey::new(
            "hetzner",
            "https://api.example",
            "acct-a",
            "ctl-other",
            "same",
        )
        .unwrap();
        let wrong_controller = migration_proof(other_controller, snapshot.clone());
        assert!(migrate_legacy_scoped_at(dir, &key, &wrong_controller).is_err());
        let other_authority = ScopedKey::new(
            "hetzner",
            "https://other.example",
            "acct-a",
            "ctl-a",
            "same",
        )
        .unwrap();
        let wrong_authority = migration_proof(other_authority, snapshot.clone());
        assert!(migrate_legacy_scoped_at(dir, &key, &wrong_authority).is_err());
        let migrated = migrate_legacy_scoped_at(dir, &key, &proof).unwrap();
        assert_eq!(read_scoped_at(dir, &key).unwrap(), Some(migrated));
        assert!(read_checked_at(dir, "same").unwrap().is_none());
    }

    #[test]
    fn scoped_migration_publish_failure_preserves_legacy_and_retirement_failure_keeps_both() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut snapshot = rec("same", "ready");
        snapshot.account = "acct-a".to_owned();
        snapshot.instance_id = "provider-resource-1".to_owned();
        write_at(dir, &snapshot).unwrap();
        let key =
            ScopedKey::new("hetzner", "https://api.example", "acct-a", "ctl-a", "same").unwrap();
        let proof = migration_proof(key.clone(), snapshot.clone());

        let publish_error = migrate_legacy_scoped_with(
            dir,
            &key,
            &proof,
            |_, _| anyhow::bail!("injected publish failure"),
            |_, _| Ok(()),
            |root, name| {
                root.remove_file(name)
                    .map(|_| ())
                    .context("injected test retirement")
            },
        );
        assert!(publish_error.is_err());
        assert_eq!(
            read_checked_at(dir, "same").unwrap(),
            Some(snapshot.clone())
        );
        assert_eq!(read_scoped_at(dir, &key).unwrap(), None);

        let retirement_error = migrate_legacy_scoped_with(
            dir,
            &key,
            &proof,
            write_scoped_in,
            |root, scoped| {
                root.sync()?;
                scoped.sync()?;
                Ok(())
            },
            |_, _| anyhow::bail!("injected retirement failure"),
        );
        assert!(retirement_error.is_err());
        assert_eq!(read_checked_at(dir, "same").unwrap(), Some(snapshot));
        assert!(read_scoped_at(dir, &key).unwrap().is_some());
    }

    #[test]
    fn scoped_migration_retry_syncs_published_destination_before_retirement() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut snapshot = rec("same", "ready");
        snapshot.account = "acct-a".to_owned();
        snapshot.instance_id = "provider-resource-1".to_owned();
        write_at(dir, &snapshot).unwrap();
        let key =
            ScopedKey::new("hetzner", "https://api.example", "acct-a", "ctl-a", "same").unwrap();
        let proof = migration_proof(key.clone(), snapshot.clone());
        let retire = |root: &thegn_core::fsperm::PrivateDir, name: &str| {
            root.remove_file(name)
                .map(|_| ())
                .map_err(anyhow::Error::from)
        };

        let post_publish_error = migrate_legacy_scoped_with(
            dir,
            &key,
            &proof,
            |directory, row| {
                write_scoped_in(directory, row)?;
                anyhow::bail!("injected post-publish sync failure")
            },
            |_, _| anyhow::bail!("injected directory sync failure"),
            retire,
        );
        assert!(post_publish_error.is_err());
        assert!(read_scoped_at(dir, &key).unwrap().is_some());
        assert_eq!(
            read_checked_at(dir, "same").unwrap(),
            Some(snapshot.clone())
        );

        let retry_sync_error = migrate_legacy_scoped_with(
            dir,
            &key,
            &proof,
            write_scoped_in,
            |_, _| anyhow::bail!("directory sync keeps failing"),
            retire,
        );
        assert!(retry_sync_error.is_err());
        assert_eq!(
            read_checked_at(dir, "same").unwrap(),
            Some(snapshot.clone())
        );
        let third = scoped_row("hetzner", "https://api.example", "acct-a", "ctl-b", "third");
        assert!(matches!(
            reserve_scoped_at(dir, &third, 2),
            Err(ReserveError::AtCap {
                occupied: 2,
                cap: 2
            })
        ));

        let migrated = migrate_legacy_scoped_with(
            dir,
            &key,
            &proof,
            write_scoped_in,
            |root, directory| {
                root.sync()?;
                directory.sync()?;
                Ok(())
            },
            retire,
        )
        .unwrap();
        assert_eq!(read_scoped_at(dir, &key).unwrap(), Some(migrated));
        assert!(read_checked_at(dir, "same").unwrap().is_none());
    }

    #[test]
    fn strict_scoped_read_waits_until_migration_retires_legacy_row() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let mut snapshot = rec("same", "ready");
        snapshot.account = "acct-a".to_owned();
        snapshot.instance_id = "provider-resource-1".to_owned();
        write_at(&dir, &snapshot).unwrap();
        let key =
            ScopedKey::new("hetzner", "https://api.example", "acct-a", "ctl-a", "same").unwrap();
        let proof = migration_proof(key.clone(), snapshot);
        let (published_tx, published_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let migration_dir = dir.clone();
        let migration_key = key.clone();
        let migration = std::thread::spawn(move || {
            migrate_legacy_scoped_with(
                &migration_dir,
                &migration_key,
                &proof,
                |directory, row| {
                    write_scoped_in(directory, row)?;
                    published_tx.send(()).unwrap();
                    resume_rx.recv().unwrap();
                    Ok(())
                },
                |root, directory| {
                    root.sync()?;
                    directory.sync()?;
                    Ok(())
                },
                |root, name| {
                    root.remove_file(name)
                        .map(|_| ())
                        .map_err(anyhow::Error::from)
                },
            )
        });
        published_rx.recv().unwrap();
        let (read_tx, read_rx) = std::sync::mpsc::channel();
        let read_dir = dir.clone();
        let read_key = key.clone();
        let reader = std::thread::spawn(move || {
            read_tx.send(read_scoped_at(&read_dir, &read_key)).unwrap();
        });
        assert!(
            read_rx
                .recv_timeout(std::time::Duration::from_millis(25))
                .is_err()
        );
        resume_tx.send(()).unwrap();
        migration.join().unwrap().unwrap();
        assert!(read_rx.recv().unwrap().unwrap().is_some());
        reader.join().unwrap();
        assert!(read_checked_at(&dir, "same").unwrap().is_none());
    }

    #[test]
    fn scoped_migration_refuses_a_conflicting_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut snapshot = rec("same", "ready");
        snapshot.account = "acct-a".to_owned();
        snapshot.instance_id = "provider-resource-1".to_owned();
        write_at(dir, &snapshot).unwrap();
        let key =
            ScopedKey::new("hetzner", "https://api.example", "acct-a", "ctl-a", "same").unwrap();
        let proof = migration_proof(key.clone(), snapshot.clone());
        let mut conflicting = snapshot.clone();
        conflicting.state = "creating".to_owned();
        let conflict = ScopedRecord::new(key.clone(), conflicting).unwrap();
        let root = open_root(dir, true).unwrap().unwrap();
        let scoped = open_scoped_dir(&root, true).unwrap().unwrap();
        write_scoped_in(&scoped, &conflict).unwrap();

        assert!(migrate_legacy_scoped_at(dir, &key, &proof).is_err());
        assert_eq!(read_checked_at(dir, "same").unwrap(), Some(snapshot));
        assert_eq!(read_scoped_at(dir, &key).unwrap(), Some(conflict));
    }

    #[test]
    fn scoped_intent_guard_rolls_back_only_the_exact_reserved_row() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let intent = scoped_row("hetzner", "https://api.example", "acct-a", "ctl-a", "same");
        reserve_scoped_at(dir, &intent, 1).unwrap();
        let guard = ScopedIntentGuard::for_record_at(dir, &intent);
        let mut replacement = intent.clone();
        replacement.record.state = "ready".to_owned();
        assert!(compare_update_scoped_at(dir, &intent.key, &intent, &replacement).unwrap());

        drop(guard);

        assert_eq!(
            read_scoped_at(dir, &intent.key).unwrap(),
            Some(replacement.clone())
        );
        assert!(compare_remove_scoped_at(dir, &intent.key, &replacement).unwrap());
        reserve_scoped_at(dir, &intent, 1).unwrap();
        drop(ScopedIntentGuard::for_record_at(dir, &intent));
        assert!(read_scoped_at(dir, &intent.key).unwrap().is_none());
    }
}
