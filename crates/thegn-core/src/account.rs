//! Client-side account switching for coding-agent CLIs (roadmap item 656).
//!
//! Codex and Claude Code each locate their *entire* credential home from a
//! single env var — Codex honors `CODEX_HOME` (default `~/.codex`) and Claude
//! Code honors `CLAUDE_CONFIG_DIR` (default `~/.claude`). thegn registers N
//! credential homes per provider and injects the chosen one's env var at
//! agent-launch time, so the user's real `~/.codex` / `~/.claude` is never
//! touched and a switch only affects newly launched agents.
//!
//! Accounts come from two places, merged here:
//!   * config `[[accounts]]` (adopt an existing dir, or a managed dir to log into)
//!   * the DB `accounts` table (created by the in-app "Add account" login flow)
//!
//! The *active* account is resolved by precedence (most specific first):
//! worktree override (`ui_state[account:<p>:wt:<path>]`) → workspace config
//! (`[workspace.<slug>] accounts.<p>`) → workspace pointer
//! (`ui_state[account:<p>:ws:<slug>]`) → global active (`ui_state[account:<p>]`)
//! → none (the CLI falls back to its own default home — backwards compatible).

use crate::config::Config;
use crate::db::Db;
use crate::store::{AccountStore, WorkspaceStore};
use crate::util;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};

const OWNER_MANIFEST: &str = ".thegn-account-owner";
const OWNER_MANIFEST_LIMIT: u64 = 4 * 1024;
// The manifest hex-encodes the exact name. Leave room for its header,
// provider, field names, and newlines so every accepted name can be read back.
const OWNER_NAME_MAX_BYTES: usize = 1_900;
// `fsperm::PrivateDir::write_owner_only_atomic` uses this prefix for its
// same-directory temporary. A freshly claimed home can contain only residue
// from this claim attempt, so it is safe to remove those entries by handle.
const OWNER_MANIFEST_TEMP_PREFIX: &str = ".secret.tmp-";
static ACCOUNT_HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod test_probe {
    use std::cell::Cell;
    use std::sync::Mutex;

    thread_local! {
        static REGISTRY_READS: Cell<usize> = const { Cell::new(0) };
        static LEGACY_OWNER_SCANS: Cell<usize> = const { Cell::new(0) };
        static FULL_REGISTRY_CHECKS: Cell<usize> = const { Cell::new(0) };
    }

    type Hook = Box<dyn FnOnce() + Send>;
    static HOME_LOCK_HOOK: Mutex<Option<(String, String, Hook)>> = Mutex::new(None);
    static MIGRATION_PERSIST_HOOK: Mutex<Option<(String, String, Hook)>> = Mutex::new(None);

    pub(super) fn reset_metrics() {
        REGISTRY_READS.with(|cell| cell.set(0));
        LEGACY_OWNER_SCANS.with(|cell| cell.set(0));
        FULL_REGISTRY_CHECKS.with(|cell| cell.set(0));
    }

    pub(super) fn note_registry_read() {
        REGISTRY_READS.with(|cell| cell.set(cell.get() + 1));
    }

    pub(super) fn registry_reads() -> usize {
        REGISTRY_READS.with(|cell| cell.get())
    }

    pub(super) fn note_legacy_owner_scan() {
        LEGACY_OWNER_SCANS.with(|cell| cell.set(cell.get() + 1));
    }

    pub(super) fn legacy_owner_scans() -> usize {
        LEGACY_OWNER_SCANS.with(|cell| cell.get())
    }

    pub(super) fn note_full_registry_check() {
        FULL_REGISTRY_CHECKS.with(|cell| cell.set(cell.get() + 1));
    }

    pub(super) fn full_registry_checks() -> usize {
        FULL_REGISTRY_CHECKS.with(|cell| cell.get())
    }

    pub(super) fn set_home_lock_hook(
        provider: &str,
        name: &str,
        hook: impl FnOnce() + Send + 'static,
    ) {
        *HOME_LOCK_HOOK
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            Some((provider.to_owned(), name.to_owned(), Box::new(hook)));
    }

    pub(super) fn before_home_lock(provider: &str, name: &str) {
        let hook = {
            let mut slot = HOME_LOCK_HOOK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if slot.as_ref().is_some_and(|(hook_provider, hook_name, _)| {
                hook_provider.as_str() == provider && hook_name.as_str() == name
            }) {
                slot.take().map(|(_, _, hook)| hook)
            } else {
                None
            }
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(super) fn set_migration_persist_hook(
        provider: &str,
        name: &str,
        hook: impl FnOnce() + Send + 'static,
    ) {
        *MIGRATION_PERSIST_HOOK
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            Some((provider.to_owned(), name.to_owned(), Box::new(hook)));
    }

    pub(super) fn before_migration_persist(provider: &str, name: &str) {
        let hook = {
            let mut slot = MIGRATION_PERSIST_HOOK
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if slot.as_ref().is_some_and(|(hook_provider, hook_name, _)| {
                hook_provider.as_str() == provider && hook_name.as_str() == name
            }) {
                slot.take().map(|(_, _, hook)| hook)
            } else {
                None
            }
        };
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// A managed credential home could not be safely established or verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountHomeError {
    /// The exact account name is blank, reserved, contains control characters,
    /// or exceeds the manifest bound.
    InvalidName,
    /// A managed path component or manifest could not be safely opened or written.
    UnsafePath { path: PathBuf, error: String },
    /// The existing manifest belongs to another exact provider/account pair.
    ForeignManifest { provider: String, name: String },
    /// The existing manifest is not a valid versioned owner record.
    MalformedManifest { path: PathBuf },
    /// A managed account row points somewhere other than its canonical home.
    RelocatedManagedHome { stored: PathBuf, expected: PathBuf },
    /// A new managed account's canonical home already exists (it may hold a forgotten account's
    /// login).
    HomeExists { path: PathBuf },
    /// A manifest-less legacy home may belong to another account with the same old slug.
    AmbiguousLegacyHome { path: PathBuf, aliases: Vec<String> },
    /// The requested provider is not account-switchable.
    UnknownProvider { provider: String },
}

impl std::fmt::Display for AccountHomeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidName => {
                write!(
                    f,
                    "coding-agent account name must not be empty or whitespace-only"
                )
            }
            Self::UnsafePath { path, error } => {
                write!(f, "unsafe managed account path {}: {error}", path.display())
            }
            Self::ForeignManifest { provider, name } => {
                write!(
                    f,
                    "managed account home belongs to {provider} account {name:?}"
                )
            }
            Self::MalformedManifest { path } => {
                write!(
                    f,
                    "malformed managed account owner manifest at {}",
                    path.display()
                )
            }
            Self::RelocatedManagedHome { stored, expected } => write!(
                f,
                "managed account home {} is not the expected managed home {}; log in to the account again to recreate it (the old directory is left untouched)",
                stored.display(),
                expected.display()
            ),
            Self::HomeExists { path } => write!(
                f,
                "managed account home {} already exists and may hold another account's login; refusing to reuse it for a new account",
                path.display()
            ),
            Self::AmbiguousLegacyHome { path, aliases } => write!(
                f,
                "managed account home {} has no owner record and may hold the login of {} (older thegn versions used this directory for them too); refusing to claim it: move it aside, then log in again",
                path.display(),
                aliases.join(", ")
            ),
            Self::UnknownProvider { provider } => {
                write!(f, "unknown account provider {provider:?}")
            }
        }
    }
}

impl std::error::Error for AccountHomeError {}

fn owner_manifest(provider_id: &str, name: &str) -> Vec<u8> {
    format!(
        "thegn-account-home v1\nprovider={provider_id}\nname={}\n",
        encode_hex(name.as_bytes())
    )
    .into_bytes()
}

fn validate_account_name(name: &str) -> Result<(), AccountHomeError> {
    if name.trim().is_empty()
        || name.len() > OWNER_NAME_MAX_BYTES
        || name.chars().any(char::is_control)
        || matches!(name, "." | "..")
    {
        Err(AccountHomeError::InvalidName)
    } else {
        Ok(())
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

fn decode_hex(value: &str) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let digit = |byte| match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                _ => None,
            };
            Some(digit(pair[0])? * 16 + digit(pair[1])?)
        })
        .collect()
}

fn parse_owner_manifest(bytes: &[u8]) -> Option<(&str, String)> {
    if !bytes.ends_with(b"\n") {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut lines = text.split_terminator('\n');
    if lines.next()? != "thegn-account-home v1" {
        return None;
    }
    let provider = lines.next()?.strip_prefix("provider=")?;
    let name_hex = lines.next()?.strip_prefix("name=")?;
    if lines.next().is_some() {
        return None;
    }
    let name = String::from_utf8(decode_hex(name_hex)?).ok()?;
    Some((provider, name))
}

/// Establish or verify the private, owner-bound credential home for an account.
/// Legacy managed homes without a manifest are claimed on first use.
pub fn ensure_managed_home(provider_id: &str, name: &str) -> Result<PathBuf, AccountHomeError> {
    let _guard = ACCOUNT_HOME_LOCK
        .lock()
        .map_err(|error| AccountHomeError::UnsafePath {
            path: managed_dir(provider_id, name),
            error: format!("account-home lock poisoned: {error}"),
        })?;
    validate_account_name(name)?;
    ensure_managed_home_claiming(provider_id, name, &[], false)
}

/// Establish the credential home for a NEW managed account. Unlike
/// [`ensure_managed_home`], an existing entry at the canonical path is never
/// adopted: it may hold a removed account's login. Creation is a single
/// exclusive mkdir, so exactly one of any number of concurrent creators of a
/// name succeeds; the rest get [`AccountHomeError::HomeExists`].
pub fn create_managed_home(provider_id: &str, name: &str) -> Result<PathBuf, AccountHomeError> {
    create_managed_home_with_identity(provider_id, name).map(|(path, _)| path)
}

/// Create a managed account home and return the identity of the directory
/// created by this call for registration rollback fencing.
pub fn create_managed_home_with_identity(
    provider_id: &str,
    name: &str,
) -> Result<(PathBuf, same_file::Handle), AccountHomeError> {
    let _guard = ACCOUNT_HOME_LOCK
        .lock()
        .map_err(|error| AccountHomeError::UnsafePath {
            path: managed_dir(provider_id, name),
            error: format!("account-home lock poisoned: {error}"),
        })?;
    validate_account_name(name)?;
    if provider(provider_id).is_none() {
        return Err(AccountHomeError::UnknownProvider {
            provider: provider_id.to_owned(),
        });
    }
    forget_managed_home(provider_id, name);
    let path = managed_dir(provider_id, name);
    let unsafe_path = |path: &Path, error: std::io::Error| AccountHomeError::UnsafePath {
        path: path.to_path_buf(),
        error: error.to_string(),
    };
    let anchor = util::xdg_state_home().join("thegn");
    std::fs::create_dir_all(&anchor).map_err(|error| unsafe_path(&path, error))?;
    let parent = crate::fsperm::ensure_private_dir_beneath(
        &anchor,
        &Path::new("accounts").join(provider_id),
    )
    .map_err(|error| unsafe_path(&path, error))?;
    // The exclusive mkdir is the claim and is anchored to the held parent, so
    // a renamed or replaced provider pathname cannot redirect the claim.
    let component = home_component(name);
    let private = match parent.create_private_child_dir_exclusive(&component) {
        Ok(private) => private,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(AccountHomeError::HomeExists { path });
        }
        // No directory identity was captured, so leave the claimed name
        // untouched rather than risking removal of a replacement.
        Err(error) => return Err(unsafe_path(&path, error)),
    };
    match ensure_managed_home_in_private(&private, provider_id, name, &[]) {
        Ok(path) => match private.identity_handle() {
            Ok(identity) => Ok((path, identity)),
            Err(error) => Err(created_home_error(
                &path,
                &parent,
                &component,
                Some(&private),
                AccountHomeError::UnsafePath {
                    path: path.clone(),
                    error: error.to_string(),
                },
            )),
        },
        Err(error) => Err(created_home_error(
            &path,
            &parent,
            &component,
            Some(&private),
            error,
        )),
    }
}

/// Undo a successful [`create_managed_home`] whose registration then failed.
///
/// The home is removed only while it still holds nothing but this account's
/// owner manifest, so a login that already wrote credentials (or any other
/// user entry) is never deleted. Returns `Ok(true)` when the home was removed
/// and `Ok(false)` when it was absent or left in place.
pub fn discard_created_home(
    provider_id: &str,
    name: &str,
    created_identity: &same_file::Handle,
) -> std::io::Result<bool> {
    let _guard = ACCOUNT_HOME_LOCK
        .lock()
        .map_err(|error| std::io::Error::other(format!("account-home lock poisoned: {error}")))?;
    if validate_account_name(name).is_err() || provider(provider_id).is_none() {
        return Ok(false);
    }
    let anchor = util::xdg_state_home().join("thegn");
    let parent = crate::fsperm::ensure_private_dir_beneath(
        &anchor,
        &Path::new("accounts").join(provider_id),
    )?;
    let component = home_component(name);
    let Some(home) = parent.open_child_nofollow(&component)? else {
        return Ok(false);
    };
    if &home.identity_handle()? != created_identity {
        return Ok(false);
    }
    let entries = home.file_names()?;
    if entries.len() != 1 || entries[0] != OWNER_MANIFEST {
        return Ok(false);
    }
    if home.read_regular(OWNER_MANIFEST, OWNER_MANIFEST_LIMIT)?
        != Some(owner_manifest(provider_id, name))
    {
        return Ok(false);
    }
    forget_managed_home(provider_id, name);
    home.remove_file(OWNER_MANIFEST)?;
    let still_created_home = parent
        .open_child_nofollow(&component)?
        .is_some_and(|current| {
            current
                .identity_handle()
                .is_ok_and(|id| &id == created_identity)
        });
    if !still_created_home {
        restore_owner_manifest(&home, provider_id, name, created_identity)?;
        return Ok(false);
    }
    match parent.remove_empty_child_dir(&component) {
        Ok(true) => Ok(true),
        Ok(false) => {
            restore_owner_manifest(&home, provider_id, name, created_identity)?;
            Ok(false)
        }
        Err(error) => {
            restore_owner_manifest(&home, provider_id, name, created_identity)?;
            Err(error)
        }
    }
}

fn restore_owner_manifest(
    home: &crate::fsperm::PrivateDir,
    provider_id: &str,
    name: &str,
    created_identity: &same_file::Handle,
) -> std::io::Result<()> {
    if &home.identity_handle()? == created_identity
        && !home.entry_exists_nofollow(OWNER_MANIFEST)?
    {
        use std::io::Write as _;
        let mut marker = home.create_owner_only_exclusive(OWNER_MANIFEST)?;
        marker.write_all(&owner_manifest(provider_id, name))?;
        marker.sync_all()?;
    }
    Ok(())
}

fn ensure_managed_home_claiming(
    provider_id: &str,
    name: &str,
    legacy_aliases: &[String],
    discover_legacy_owners: bool,
) -> Result<PathBuf, AccountHomeError> {
    ensure_managed_home_claiming_with_identity(
        provider_id,
        name,
        legacy_aliases,
        discover_legacy_owners,
    )
    .map(|(path, _, _)| path)
}

fn ensure_managed_home_claiming_with_identity(
    provider_id: &str,
    name: &str,
    legacy_aliases: &[String],
    discover_legacy_owners: bool,
) -> Result<(PathBuf, same_file::Handle, EntryStamp), AccountHomeError> {
    if provider(provider_id).is_none() {
        return Err(AccountHomeError::UnknownProvider {
            provider: provider_id.to_owned(),
        });
    }
    let anchor = util::xdg_state_home().join("thegn");
    let anchor_error = |error: std::io::Error| AccountHomeError::UnsafePath {
        path: anchor.clone(),
        error: error.to_string(),
    };
    std::fs::create_dir_all(&anchor).map_err(anchor_error)?;
    if discover_legacy_owners {
        migrate_legacy_home(provider_id, name, legacy_aliases)?;
    }
    let rel = Path::new("accounts")
        .join(provider_id)
        .join(home_component(name));
    let private = crate::fsperm::ensure_private_dir_beneath(&anchor, &rel).map_err(|error| {
        AccountHomeError::UnsafePath {
            path: anchor.join(rel),
            error: error.to_string(),
        }
    })?;
    let (path, manifest_stamp) =
        ensure_managed_home_in_private_with_stamp(&private, provider_id, name, legacy_aliases)?;
    let identity = private
        .identity_handle()
        .map_err(|error| AccountHomeError::UnsafePath {
            path: path.clone(),
            error: error.to_string(),
        })?;
    Ok((path, identity, manifest_stamp))
}

/// Successful managed-home verifications, keyed by state anchor, provider and
/// exact account name. Entries pin the verified home inode and manifest
/// metadata. The map is bounded to avoid retaining stale entries indefinitely.
static MANAGED_HOME_CACHE: std::sync::Mutex<
    std::collections::BTreeMap<(PathBuf, String, String), CachedManagedHome>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

#[cfg(test)]
thread_local! {
    static FULL_MANAGED_HOME_VERIFICATIONS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    #[cfg(unix)]
    #[allow(clippy::type_complexity)]
    static MANAGED_HOME_CACHE_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(bool)>>> =
        const { std::cell::RefCell::new(None) };
}

/// A verified managed home plus the snapshot of every path its verification
/// depended on: the `accounts` and provider directories, the home, its owner
/// manifest and (when the name has a distinct legacy slug) the absent legacy
/// home.
#[derive(Debug)]
struct CachedManagedHome {
    verified: PathBuf,
    home_identity: same_file::Handle,
    manifest: EntryStamp,
}

/// Identity and metadata of one entry, read without following a final symlink.
/// Directories compare by identity, type, mode and owner only (their mtime
/// moves whenever the agent writes credentials); other entries also compare
/// link count, size, mtime and ctime so any rewrite, chmod or relink of the
/// owner manifest invalidates the cached verification.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EntryStamp {
    dev: u64,
    ino: u64,
    mode: u32,
    uid: u32,
    content: Option<(u64, u64, i64, i64, i64, i64)>,
}

#[cfg(unix)]
fn entry_stamp(path: &Path) -> std::io::Result<Option<EntryStamp>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(Some(entry_stamp_from_metadata(
        &meta,
        !meta.file_type().is_dir(),
    )))
}

#[cfg(unix)]
fn entry_stamp_from_metadata(meta: &std::fs::Metadata, include_content: bool) -> EntryStamp {
    use std::os::unix::fs::MetadataExt;
    let content = include_content.then(|| {
        (
            meta.nlink(),
            meta.size(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        )
    });
    EntryStamp {
        dev: meta.dev(),
        ino: meta.ino(),
        mode: meta.mode(),
        uid: meta.uid(),
        content,
    }
}

#[cfg(not(unix))]
fn entry_stamp_from_metadata(_meta: &std::fs::Metadata, _include_content: bool) -> EntryStamp {
    EntryStamp {
        dev: 0,
        ino: 0,
        mode: 0,
        uid: 0,
        content: None,
    }
}

#[cfg(not(unix))]
fn entry_stamp(_path: &Path) -> std::io::Result<Option<EntryStamp>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "managed-home verification is not cached on this platform",
    ))
}

/// The canonical home and legacy slug path, when distinct.
fn managed_home_stamp_paths(anchor: &Path, provider_id: &str, name: &str) -> Vec<PathBuf> {
    let accounts = anchor.join("accounts");
    let provider_dir = accounts.join(provider_id);
    let canonical = home_component(name);
    let home = provider_dir.join(&canonical);
    let mut paths = vec![
        accounts,
        provider_dir.clone(),
        home.clone(),
        home.join(OWNER_MANIFEST),
    ];
    let legacy = util::slugify(name);
    if !legacy.is_empty() && legacy != canonical {
        paths.push(provider_dir.join(legacy));
    }
    paths
}

/// `ensure_managed_home_claiming` with legacy-owner discovery, skipping
/// directory creation and manifest parsing when the held home and manifest
/// still match a successful verification. The boundary is reopened on every
/// hit so anchor access and no-follow traversal remain checked.
/// Callers must hold `ACCOUNT_HOME_LOCK`.
fn verify_managed_home_cached(
    provider_id: &str,
    name: &str,
    legacy_aliases: &[String],
) -> Result<PathBuf, AccountHomeError> {
    let anchor = util::xdg_state_home().join("thegn");
    let key = (anchor.clone(), provider_id.to_owned(), name.to_owned());
    let paths = managed_home_stamp_paths(&anchor, provider_id, name);
    let rel = Path::new("accounts")
        .join(provider_id)
        .join(home_component(name));
    let mut cache = MANAGED_HOME_CACHE.lock().unwrap_or_else(|poisoned| {
        let mut cache = poisoned.into_inner();
        cache.clear();
        cache
    });
    if cfg!(unix)
        && let Some(cached) = cache.get(&key)
    {
        // Reopen the trusted anchor and walk every component with no-follow
        // directory opens. Path metadata alone cannot prove this boundary is
        // currently accessible or still points to the verified home inode.
        if let Ok(current) = crate::fsperm::ensure_private_dir_beneath(&anchor, &rel)
            && current
                .identity_handle()
                .is_ok_and(|id| id == cached.home_identity)
            && current
                .open_regular_nofollow(OWNER_MANIFEST)
                .and_then(|file| file.metadata())
                .is_ok_and(|meta| entry_stamp_from_metadata(&meta, true) == cached.manifest)
            && paths.get(4..).is_none_or(|legacy| {
                legacy
                    .iter()
                    .all(|path| entry_stamp(path).ok() == Some(None))
            })
        {
            return Ok(cached.verified.clone());
        }
        cache.remove(&key);
    }
    #[cfg(test)]
    FULL_MANAGED_HOME_VERIFICATIONS.with(|count| count.set(count.get() + 1));
    #[cfg(test)]
    #[cfg(unix)]
    MANAGED_HOME_CACHE_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(false);
        }
    });
    let (verified, home_identity, manifest) =
        ensure_managed_home_claiming_with_identity(provider_id, name, legacy_aliases, true)?;
    #[cfg(test)]
    #[cfg(unix)]
    MANAGED_HOME_CACHE_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(true);
        }
    });
    // Confirm the canonical boundary still reaches the held directory and the
    // manifest entry still names the file whose metadata was captured.
    let current_matches = cfg!(unix)
        && crate::fsperm::ensure_private_dir_beneath(&anchor, &rel).is_ok_and(|current| {
            current
                .identity_handle()
                .is_ok_and(|id| id == home_identity)
                && current
                    .open_regular_nofollow(OWNER_MANIFEST)
                    .and_then(|file| file.metadata())
                    .is_ok_and(|meta| entry_stamp_from_metadata(&meta, true) == manifest)
        });
    if current_matches
        && paths.get(2) == Some(&verified)
        && paths.get(4..).is_none_or(|legacy| {
            legacy
                .iter()
                .all(|path| entry_stamp(path).ok() == Some(None))
        })
    {
        if cache.len() >= 256 {
            cache.clear();
        }
        cache.insert(
            key,
            CachedManagedHome {
                verified: verified.clone(),
                home_identity,
                manifest,
            },
        );
    }
    Ok(verified)
}

/// Drop any cached verification for this account. Callers must hold
/// `ACCOUNT_HOME_LOCK`.
fn forget_managed_home(provider_id: &str, name: &str) {
    let key = (
        util::xdg_state_home().join("thegn"),
        provider_id.to_owned(),
        name.to_owned(),
    );
    MANAGED_HOME_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&key);
}

/// Move one unambiguous legacy slug directory to its canonical home. The
/// provider directory handle anchors both names so a replaced ancestor cannot
/// redirect the rename. A colliding legacy slug stays in place for explicit
/// ownership resolution.
fn migrate_legacy_home(
    provider_id: &str,
    name: &str,
    legacy_aliases: &[String],
) -> Result<(), AccountHomeError> {
    let legacy_component = util::slugify(name);
    let canonical_component = home_component(name);
    if legacy_component.is_empty() || legacy_component == canonical_component {
        return Ok(());
    }

    let anchor = util::xdg_state_home().join("thegn");
    let provider_rel = Path::new("accounts").join(provider_id);
    let provider_dir =
        crate::fsperm::ensure_private_dir_beneath(&anchor, &provider_rel).map_err(|error| {
            AccountHomeError::UnsafePath {
                path: anchor.join(&provider_rel),
                error: error.to_string(),
            }
        })?;
    let legacy = match provider_dir
        .open_child_nofollow(&legacy_component)
        .map_err(|error| AccountHomeError::UnsafePath {
            path: provider_dir.path().join(&legacy_component),
            error: error.to_string(),
        })? {
        Some(legacy) => legacy,
        None => {
            let destination = provider_dir
                .open_child_nofollow(&canonical_component)
                .map_err(|error| AccountHomeError::UnsafePath {
                    path: provider_dir.path().join(&canonical_component),
                    error: error.to_string(),
                })?;
            if provider_dir
                .entry_exists_nofollow(&legacy_component)
                .map_err(|error| AccountHomeError::UnsafePath {
                    path: provider_dir.path().join(&legacy_component),
                    error: error.to_string(),
                })?
            {
                return Err(AccountHomeError::UnsafePath {
                    path: provider_dir.path().join(&legacy_component),
                    error: "legacy entry is a symlink or is not a directory".into(),
                });
            }
            if let Some(destination) = destination {
                verify_existing_owner(&destination, provider_id, name)?;
            }
            return Ok(());
        }
    };
    let legacy_path = legacy.path().to_path_buf();
    if !legacy_aliases.is_empty() {
        return Err(AccountHomeError::AmbiguousLegacyHome {
            path: legacy_path,
            aliases: legacy_aliases.to_vec(),
        });
    }
    legacy
        .restrict_to_owner()
        .map_err(|error| AccountHomeError::UnsafePath {
            path: legacy_path.clone(),
            error: error.to_string(),
        })?;
    if provider_dir
        .entry_exists_nofollow(&canonical_component)
        .map_err(|error| AccountHomeError::UnsafePath {
            path: provider_dir.path().join(&canonical_component),
            error: error.to_string(),
        })?
    {
        return Err(AccountHomeError::HomeExists {
            path: provider_dir.path().join(canonical_component),
        });
    }
    if !provider_dir
        .child_is_same_directory(&legacy_component, &legacy)
        .map_err(|error| AccountHomeError::UnsafePath {
            path: legacy_path.clone(),
            error: error.to_string(),
        })?
    {
        return Err(AccountHomeError::UnsafePath {
            path: legacy_path,
            error: "legacy directory changed during migration".into(),
        });
    }
    // Write the owner-only witness through the verified directory handle
    // before moving. The handle pins the source inode while the provider
    // handle pins the rename.
    ensure_managed_home_in_private(&legacy, provider_id, name, &[])?;
    if !provider_dir
        .child_is_same_directory(&legacy_component, &legacy)
        .map_err(|error| AccountHomeError::UnsafePath {
            path: legacy.path().to_path_buf(),
            error: error.to_string(),
        })?
    {
        return Err(AccountHomeError::UnsafePath {
            path: legacy.path().to_path_buf(),
            error: "legacy directory changed before publication".into(),
        });
    }
    provider_dir
        .rename_child_noreplace(&legacy_component, &canonical_component)
        .map_err(|error| AccountHomeError::UnsafePath {
            path: legacy.path().to_path_buf(),
            error: error.to_string(),
        })?;
    if !provider_dir
        .child_is_same_directory(&canonical_component, &legacy)
        .map_err(|error| AccountHomeError::UnsafePath {
            path: provider_dir.path().join(&canonical_component),
            error: error.to_string(),
        })?
    {
        if let Err(rollback_error) =
            provider_dir.rename_child_noreplace(&canonical_component, &legacy_component)
        {
            return Err(AccountHomeError::UnsafePath {
                path: provider_dir.path().join(canonical_component),
                error: format!("source changed and migration rollback failed: {rollback_error}"),
            });
        }
        return Err(AccountHomeError::UnsafePath {
            path: provider_dir.path().join(legacy_component),
            error: "legacy directory changed during publication".into(),
        });
    }
    Ok(())
}

fn verify_existing_owner(
    private: &crate::fsperm::PrivateDir,
    provider_id: &str,
    name: &str,
) -> Result<(), AccountHomeError> {
    let path = private.path().join(OWNER_MANIFEST);
    let file = private
        .open_regular_nofollow(OWNER_MANIFEST)
        .map_err(|error| AccountHomeError::UnsafePath {
            path: path.clone(),
            error: error.to_string(),
        })?;
    verify_owner_manifest_file(&file).map_err(|error| AccountHomeError::UnsafePath {
        path: path.clone(),
        error: error.to_string(),
    })?;
    let bytes = private
        .read_regular(OWNER_MANIFEST, OWNER_MANIFEST_LIMIT)
        .map_err(|error| AccountHomeError::UnsafePath {
            path: path.clone(),
            error: error.to_string(),
        })?
        .ok_or_else(|| AccountHomeError::MalformedManifest { path: path.clone() })?;
    match parse_owner_manifest(&bytes) {
        Some((provider, actual_name)) if provider == provider_id && actual_name == name => Ok(()),
        Some((provider, actual_name)) => Err(AccountHomeError::ForeignManifest {
            provider: provider.to_owned(),
            name: actual_name,
        }),
        None => Err(AccountHomeError::MalformedManifest { path }),
    }
}

fn ensure_managed_home_in_private(
    private: &crate::fsperm::PrivateDir,
    provider_id: &str,
    name: &str,
    legacy_aliases: &[String],
) -> Result<PathBuf, AccountHomeError> {
    ensure_managed_home_in_private_with_stamp(private, provider_id, name, legacy_aliases)
        .map(|(path, _)| path)
}

fn ensure_managed_home_in_private_with_stamp(
    private: &crate::fsperm::PrivateDir,
    provider_id: &str,
    name: &str,
    legacy_aliases: &[String],
) -> Result<(PathBuf, EntryStamp), AccountHomeError> {
    let path = private.path().to_path_buf();
    let mut verified_stamp = None;
    let manifest = match private.open_regular_nofollow(OWNER_MANIFEST) {
        Ok(file) => {
            verify_owner_manifest_file(&file).map_err(|error| AccountHomeError::UnsafePath {
                path: path.join(OWNER_MANIFEST),
                error: error.to_string(),
            })?;
            verified_stamp = Some(entry_stamp_from_metadata(
                &file
                    .metadata()
                    .map_err(|error| AccountHomeError::UnsafePath {
                        path: path.join(OWNER_MANIFEST),
                        error: error.to_string(),
                    })?,
                true,
            ));
            let mut bytes = Vec::new();
            file.take(OWNER_MANIFEST_LIMIT + 1)
                .read_to_end(&mut bytes)
                .map_err(|error| AccountHomeError::UnsafePath {
                    path: path.join(OWNER_MANIFEST),
                    error: error.to_string(),
                })?;
            if bytes.len() > OWNER_MANIFEST_LIMIT as usize {
                return Err(AccountHomeError::MalformedManifest {
                    path: path.join(OWNER_MANIFEST),
                });
            }
            Some(bytes)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            if private
                .entry_exists_nofollow(OWNER_MANIFEST)
                .map_err(|exists_error| AccountHomeError::UnsafePath {
                    path: path.join(OWNER_MANIFEST),
                    error: exists_error.to_string(),
                })?
            {
                return Err(AccountHomeError::UnsafePath {
                    path: path.join(OWNER_MANIFEST),
                    error: error.to_string(),
                });
            }
            None
        }
    };
    match manifest {
        Some(bytes) => {
            let Some((manifest_provider, manifest_name)) = parse_owner_manifest(&bytes) else {
                return Err(AccountHomeError::MalformedManifest {
                    path: path.join(OWNER_MANIFEST),
                });
            };
            if manifest_provider != provider_id || manifest_name != name {
                return Err(AccountHomeError::ForeignManifest {
                    provider: manifest_provider.to_owned(),
                    name: manifest_name,
                });
            }
        }
        None => {
            if !legacy_aliases.is_empty() {
                let entries =
                    private
                        .file_names()
                        .map_err(|error| AccountHomeError::UnsafePath {
                            path: path.clone(),
                            error: error.to_string(),
                        })?;
                if !entries.is_empty() {
                    return Err(AccountHomeError::AmbiguousLegacyHome {
                        path,
                        aliases: legacy_aliases.to_vec(),
                    });
                }
            }
            private
                .write_owner_only_atomic(OWNER_MANIFEST, &owner_manifest(provider_id, name))
                .map_err(|error| AccountHomeError::UnsafePath {
                    path: path.join(OWNER_MANIFEST),
                    error: error.to_string(),
                })?;
            let file = private
                .open_regular_nofollow(OWNER_MANIFEST)
                .map_err(|error| AccountHomeError::UnsafePath {
                    path: path.join(OWNER_MANIFEST),
                    error: error.to_string(),
                })?;
            verify_owner_manifest_file(&file).map_err(|error| AccountHomeError::UnsafePath {
                path: path.join(OWNER_MANIFEST),
                error: error.to_string(),
            })?;
            verified_stamp = Some(entry_stamp_from_metadata(
                &file
                    .metadata()
                    .map_err(|error| AccountHomeError::UnsafePath {
                        path: path.join(OWNER_MANIFEST),
                        error: error.to_string(),
                    })?,
                true,
            ));
        }
    }
    let verified_stamp = verified_stamp.ok_or_else(|| AccountHomeError::UnsafePath {
        path: path.join(OWNER_MANIFEST),
        error: "owner manifest was not opened for verification".into(),
    })?;
    Ok((path, verified_stamp))
}

fn verify_owner_manifest_file(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(unix)]
    let metadata = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.uid() != nix::unistd::geteuid().as_raw() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "owner manifest belongs to another user",
            ));
        }
        if metadata.permissions().mode() & 0o777 != 0o600 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "owner manifest is not owner-only",
            ));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "cannot establish owner-only manifest boundary on this platform",
        ));
    }
    #[cfg(unix)]
    Ok(())
}

/// Roll back only the directory claimed by `create_managed_home` when the
/// owner manifest could not be established. User-created entries are never
/// removed, and no recursive deletion is permitted here.
fn created_home_error(
    path: &Path,
    parent: &crate::fsperm::PrivateDir,
    component: &str,
    private: Option<&crate::fsperm::PrivateDir>,
    original: AccountHomeError,
) -> AccountHomeError {
    let rollback = match private {
        Some(private) => rollback_created_home(parent, component, private),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "created home identity is unavailable; refusing rollback",
        )),
    };
    let error = match rollback {
        Ok(()) => format!("{original}; managed account home rolled back"),
        Err(rollback_error) => {
            format!("{original}; home rollback failed: {rollback_error}")
        }
    };
    AccountHomeError::UnsafePath {
        path: path.to_path_buf(),
        error,
    }
}

fn rollback_created_home(
    parent: &crate::fsperm::PrivateDir,
    component: &str,
    private: &crate::fsperm::PrivateDir,
) -> std::io::Result<()> {
    for entry in private.file_names()? {
        let name = entry.to_str().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "created home contains a non-UTF-8 entry",
            )
        })?;
        if name.starts_with(OWNER_MANIFEST_TEMP_PREFIX) {
            private.remove_file(name)?;
        }
    }
    if !private.file_names()?.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::DirectoryNotEmpty,
            "created home contains entries; refusing rollback",
        ));
    }
    if !parent.child_is_same_directory(component, private)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "created home identity changed before rollback",
        ));
    }
    match parent.remove_empty_child_dir(component)? {
        true => Ok(()),
        false => Err(std::io::Error::new(
            std::io::ErrorKind::DirectoryNotEmpty,
            "created home changed before rollback",
        )),
    }
}

/// A `[[accounts]]` entry — one credential home for a coding-agent provider
/// (`codex`/`claude`), used by client-side account switching. thegn points
/// the agent's credential-home env var (`CODEX_HOME` / `CLAUDE_CONFIG_DIR`) at
/// the chosen account on launch, so the user's real `~/.codex` / `~/.claude` is
/// never modified. `dir` omitted ⇒ thegn manages the dir under the state dir
/// (use "Add account" to log in); `dir` set ⇒ adopt an existing login dir.
/// (A config type; it lives here with its domain logic and is re-exported by
/// `config` so `config::Account` paths keep working.)
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Account {
    pub name: String,
    pub provider: String,
    /// Credential home directory (`~` expanded). When absent, thegn manages a
    /// dir at `$XDG_STATE_HOME/thegn/accounts/<provider>/<identity>/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
}

/// A coding-agent CLI whose credentials live in a relocatable home directory.
///
/// This is a **projection** of the [`crate::harness`] seam: the per-vendor facts
/// (`home_env`, `default_dir`, `auth_marker`, `login_argv`) live in one place —
/// the harness impl — and this account-switching layer reads them from there.
/// The struct is kept so the many account/bundle/sandbox callers are unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Provider {
    /// Stable id used in config + DB (`"codex"`, `"claude"`).
    pub id: &'static str,
    /// Env var that relocates the credential home.
    pub home_env: &'static str,
    /// The CLI's default home dir basename under `$HOME` (display / detection).
    pub default_dir: &'static str,
    /// argv that performs an interactive login into the home dir.
    pub login_argv: &'static [&'static str],
    /// File whose presence under the home dir proves a successful login.
    pub auth_marker: &'static str,
}

impl Provider {
    /// Project a relocatable-home harness into a `Provider`. `None` for a
    /// harness with no relocatable credential home (`aider`, `antigravity`) —
    /// those are not account-switchable and never appeared in this table.
    fn from_harness(h: &'static dyn crate::harness::Harness) -> Option<Provider> {
        let home = h.home().filter(crate::harness::HomeSpec::is_relocatable)?;
        Some(Provider {
            id: h.id(),
            home_env: home.home_env,
            default_dir: home.default_dir,
            login_argv: h.login_argv(),
            auth_marker: home.auth_marker,
        })
    }
}

/// The account-switchable providers, projected from the closed harness registry
/// (`[codex, claude]` — the order the pickers and usage grouping rely on).
/// Extend by adding a harness impl in [`crate::harness`], not this list.
pub fn providers() -> &'static [Provider] {
    static PROVIDERS: std::sync::LazyLock<Vec<Provider>> = std::sync::LazyLock::new(|| {
        crate::harness::HARNESSES
            .iter()
            .copied()
            .filter_map(Provider::from_harness)
            .collect()
    });
    &PROVIDERS
}

/// Look up a provider by id.
pub fn provider(id: &str) -> Option<&'static Provider> {
    providers().iter().find(|p| p.id == id)
}

/// Infer the provider from a command line's program basename
/// (`/usr/bin/codex --foo` → codex). The command is shell-word split, so a
/// quoted or escaped path with spaces is one word. Leading `NAME=value`
/// assignments and `env` wrappers with only `NAME=value` arguments are
/// supported; option-bearing `env` wrappers are left uninferred because they
/// can change which executable runs or discard the selected credential home.
pub fn infer_provider(command: &str) -> Option<&'static Provider> {
    let words = shell_words(command)?;
    let (program_index, prog) = program_word(&words)?;
    // Both separators + `.exe` so `C:\…\codex.exe` infers like `/usr/bin/codex`.
    let base = crate::util::basename(prog);
    let stem = match base.len().checked_sub(4) {
        Some(at) if base.is_char_boundary(at) && base[at..].eq_ignore_ascii_case(".exe") => {
            // A Windows executable name is case-insensitive.
            base[..at].to_ascii_lowercase()
        }
        _ => base.to_string(),
    };
    let provider = provider(&stem)?;
    if words[..program_index].iter().any(|word| {
        word.split_once('=')
            .is_some_and(|(name, _)| name == provider.home_env)
    }) {
        return None;
    }
    Some(provider)
}

/// POSIX-ish word split: whitespace separates words, `'..'` is literal,
/// `".."` groups (with `\` escaping `"`, `\`, `$` and `` ` `` inside it), and
/// a bare `\` escapes the next character. No expansion. `None` when a quote is
/// unterminated.
fn shell_words(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        q => cur.push(q),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            e @ ('"' | '\\' | '$' | '`') => cur.push(e),
                            e => {
                                cur.push('\\');
                                cur.push(e);
                            }
                        },
                        q => cur.push(q),
                    }
                }
            }
            '\\' => {
                in_word = true;
                let drive_path = cur.len() >= 2
                    && cur.as_bytes()[0].is_ascii_alphabetic()
                    && cur.as_bytes()[1] == b':';
                if drive_path {
                    cur.push('\\');
                } else {
                    // A trailing lone `\` is kept literally (a Windows path's last char).
                    cur.push(chars.next().unwrap_or('\\'));
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    Some(out)
}

/// `NAME=value` where `NAME` is a shell identifier.
fn is_env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The word that names the program, past leading assignments and safe `env`
/// assignments. Options are refused because they may alter execution or clear
/// the credential-home variable injected by thegn.
fn program_word(words: &[String]) -> Option<(usize, &str)> {
    let mut in_env = false;
    for (index, w) in words.iter().map(String::as_str).enumerate() {
        if !in_env && crate::util::basename(w) == "env" {
            in_env = true;
            continue;
        }
        if is_env_assignment(w) {
            continue;
        }
        if in_env && w.starts_with('-') {
            return None;
        }
        return Some((index, w));
    }
    None
}

/// The provider for an agent `choice`: an explicit `provider` field on the
/// matching `[[agents]]`/`[[tools]]` entry wins, else inferred from its command.
pub fn provider_for(cfg: &Config, choice: &str) -> Option<&'static Provider> {
    let nc = cfg
        .agents
        .iter()
        .chain(cfg.tools.iter())
        .find(|a| a.name == choice)?;
    if let Some(id) = nc.provider.as_deref() {
        return provider(id);
    }
    infer_provider(&nc.command)
}

/// Longest file name (in bytes) common filesystems accept (`NAME_MAX`).
const MAX_HOME_COMPONENT: usize = 255;

/// Root of every thegn-managed account dir (`$XDG_STATE_HOME/thegn/accounts`).
pub fn managed_root() -> PathBuf {
    util::xdg_state_home().join("thegn").join("accounts")
}

/// Canonical, lossless component used for every managed account-home path.
/// Existing canonical slugs keep their paths; other names carry a digest of
/// the exact configured name so slug aliases cannot share credential bytes.
/// A canonical slug longer than a filesystem path component allows (255
/// bytes) is hashed too; no existing home can have such a component, since
/// creating it always failed. The two forms cannot collide: a slug never
/// contains `_`, and every digest form contains exactly one.
pub fn home_component(name: &str) -> String {
    let slug = util::slugify(name);
    if !slug.is_empty() && slug == name && slug.len() <= MAX_HOME_COMPONENT {
        return slug;
    }
    use sha2::{Digest, Sha256};
    let prefix = if slug.is_empty() { "acct" } else { &slug };
    let prefix = &prefix[..prefix.len().min(40)];
    let digest = Sha256::digest(name.as_bytes());
    let hex = crate::util::hex_lower(digest);
    format!("{prefix}_{}", &hex[..16])
}

/// The managed credential-home dir for an account thegn owns
/// (`$XDG_STATE_HOME/thegn/accounts/<provider>/<identity>/`).
pub fn managed_dir(provider_id: &str, name: &str) -> PathBuf {
    managed_root().join(provider_id).join(home_component(name))
}

/// One resolved account: where its creds live and whether it is logged in.
#[derive(Debug, Clone)]
pub struct AccountInfo {
    pub name: String,
    pub provider: String,
    pub dir: PathBuf,
    /// `true` when thegn manages the dir (vs an adopted/config dir).
    pub managed: bool,
    /// `true` when the provider's auth marker exists under `dir`.
    pub authed: bool,
}

fn marked_authed(provider_id: &str, dir: &std::path::Path) -> bool {
    match provider(provider_id) {
        Some(p) => dir.join(p.auth_marker).exists(),
        None => false,
    }
}

fn list_accounts_snapshot(
    db: &Db,
    provider_id: &str,
) -> anyhow::Result<Vec<(String, String, bool)>> {
    #[cfg(test)]
    test_probe::note_registry_read();
    db.list_accounts(provider_id)
}

/// The credential-home dir for a named account: config entries first
/// (adopted `dir`, or its managed dir), then the DB-managed table.
pub fn account_dir(cfg: &Config, db: &Db, provider_id: &str, name: &str) -> Option<PathBuf> {
    if validate_account_name(name).is_err() {
        return None;
    }
    #[cfg(test)]
    test_probe::before_home_lock(provider_id, name);
    let _guard = match ACCOUNT_HOME_LOCK.lock() {
        Ok(guard) => guard,
        Err(error) => {
            crate::msg::warn(&format!("account-home lock unavailable: {error}"));
            return None;
        }
    };
    let accounts = match list_accounts_snapshot(db, provider_id) {
        Ok(accounts) => accounts,
        Err(error) => {
            crate::msg::warn(&format!(
                "could not discover coding-agent account owners for {provider_id}: {error}"
            ));
            return None;
        }
    };
    let entries = resolved_entries_from_accounts(cfg, provider_id, &accounts);
    account_dir_from_entries(cfg, db, provider_id, name, &accounts, entries)
}

/// Resolve one account from a registry snapshot. The caller holds
/// `ACCOUNT_HOME_LOCK` across any managed-home claim or migration.
fn account_dir_from_entries(
    cfg: &Config,
    db: &Db,
    provider_id: &str,
    name: &str,
    accounts: &[(String, String, bool)],
    entries: Vec<(String, PathBuf, bool)>,
) -> Option<PathBuf> {
    if has_conflicting_name(&entries, name) {
        crate::msg::warn(&format!(
            "account '{name}' has conflicting configured or stored credential homes; refusing to use it"
        ));
        return None;
    }
    if shares_dir_with_other(&entries, name) {
        crate::msg::warn(&format!(
            "account '{name}' shares a credential directory with another account; refusing to use it"
        ));
        return None;
    }
    if normalization_conflicts(&entries, name) {
        crate::msg::warn(&format!(
            "account '{name}' is indistinguishable after Unicode normalization from another account; refusing to use it"
        ));
        return None;
    }
    let (_, dir, managed) = entries.into_iter().find(|(n, _, _)| n == name)?;
    if managed && let Err(error) = managed_home_check(provider_id, name, &dir) {
        crate::msg::warn(&format!(
            "account '{name}' has a relocated managed credential home; refusing to use it: {error}"
        ));
        return None;
    }
    if managed {
        let owners = raw_owner_entries(cfg, provider_id, accounts);
        let aliases = legacy_aliases(&owners, provider_id, name);
        match verify_managed_home_cached(provider_id, name, &aliases) {
            Ok(verified) => {
                if dir != verified {
                    #[cfg(test)]
                    test_probe::before_migration_persist(provider_id, name);
                    if let Err(error) = db.put_account(
                        provider_id,
                        name,
                        &verified.to_string_lossy(),
                        true,
                        util::now(),
                    ) {
                        crate::msg::warn(&format!(
                            "could not persist migrated coding-agent account home for {provider_id}:{name}: {error}"
                        ));
                        return None;
                    }
                }
                Some(verified)
            }
            Err(error) => {
                crate::msg::warn(&format!(
                    "account '{name}' has an unsafe credential home; refusing to use it: {error}"
                ));
                None
            }
        }
    } else if cfg.accounts.iter().any(|account| {
        account.provider == provider_id
            && account.name == name
            && account
                .dir
                .as_deref()
                .is_some_and(|value| value.trim().is_empty())
    }) || dir.as_os_str().is_empty()
    {
        crate::msg::warn(&format!(
            "account '{name}' has an empty credential directory; refusing to use it"
        ));
        None
    } else {
        Some(dir)
    }
}

/// Resolve a named account while preserving refusal and registry-read errors.
/// `Ok(None)` means the name is not registered; an error means a registered
/// account was refused or the registry could not be read safely.
pub fn account_dir_checked(
    cfg: &Config,
    db: &Db,
    provider_id: &str,
    name: &str,
) -> anyhow::Result<Option<PathBuf>> {
    if validate_account_name(name).is_err() {
        return Ok(None);
    }
    #[cfg(test)]
    test_probe::before_home_lock(provider_id, name);
    let _guard = ACCOUNT_HOME_LOCK
        .lock()
        .map_err(|error| anyhow::anyhow!("account-home lock unavailable: {error}"))?;
    let accounts = list_accounts_snapshot(db, provider_id)?;
    let entries = resolved_entries_from_accounts(cfg, provider_id, &accounts);
    if !entries.iter().any(|(entry_name, _, _)| entry_name == name) {
        // A configured mapping with a refused adopted dir is still registered
        // (and shadows any DB row): report the refusal, not an absent name.
        if cfg
            .accounts
            .iter()
            .any(|account| account.provider == provider_id && account.name == name)
        {
            anyhow::bail!("account '{name}' has no safe, uniquely owned credential home");
        }
        return Ok(None);
    }
    account_dir_from_entries(cfg, db, provider_id, name, &accounts, entries)
        .map(Some)
        .ok_or_else(|| {
            anyhow::anyhow!("account '{name}' has no safe, uniquely owned credential home")
        })
}

/// Remove a provider login marker from the exact, safely resolved account
/// home. The open directory handle pins the verified home across unlink.
pub fn remove_login_checked(
    cfg: &Config,
    db: &Db,
    provider_id: &str,
    name: &str,
) -> anyhow::Result<bool> {
    let provider =
        provider(provider_id).ok_or_else(|| anyhow::anyhow!("unknown coding-agent provider"))?;
    let dir = account_dir_checked(cfg, db, provider_id, name)?
        .ok_or_else(|| anyhow::anyhow!("coding-agent account is not registered"))?;
    let accounts = list_checked(cfg, db, provider_id)?;
    let account = accounts
        .iter()
        .find(|account| account.name == name)
        .ok_or_else(|| anyhow::anyhow!("coding-agent account is not safely listed"))?;
    if !account.managed {
        anyhow::bail!("coding-agent account home is not managed");
    }
    let home = crate::fsperm::open_private_dir(&dir)?;
    home.remove_file(provider.auth_marker).map_err(Into::into)
}

fn legacy_aliases(
    entries: &[(String, PathBuf, bool)],
    provider_id: &str,
    name: &str,
) -> Vec<String> {
    let component = util::slugify(name);
    let legacy = managed_root().join(provider_id).join(&component);
    let legacy_key = dir_key(&legacy);
    let mut aliases: Vec<_> = entries
        .iter()
        .filter(|(other, dir, managed)| {
            other != name
                && ((!component.is_empty() && *managed && util::slugify(other) == component)
                    || dir_key(dir) == legacy_key)
        })
        .map(|(other, _, _)| other.clone())
        .collect();
    aliases.sort();
    aliases.dedup();
    aliases
}

fn raw_owner_entries(
    cfg: &Config,
    provider_id: &str,
    accounts: &[(String, String, bool)],
) -> Vec<(String, PathBuf, bool)> {
    #[cfg(test)]
    test_probe::note_legacy_owner_scan();
    let mut entries = Vec::new();
    for account in cfg
        .accounts
        .iter()
        .filter(|account| account.provider == provider_id)
    {
        let dir = match &account.dir {
            Some(dir) => PathBuf::from(util::expand_tilde(dir)),
            None => managed_dir(provider_id, &account.name),
        };
        entries.push((account.name.clone(), dir, account.dir.is_none()));
    }
    entries.extend(
        accounts
            .iter()
            .map(|(name, dir, managed)| (name.clone(), PathBuf::from(dir.as_str()), *managed)),
    );
    entries
}

fn managed_home_check(
    provider_id: &str,
    name: &str,
    stored: &Path,
) -> Result<(), AccountHomeError> {
    let expected = managed_dir(provider_id, name);
    let legacy = managed_root().join(provider_id).join(util::slugify(name));
    if stored == expected || (!util::slugify(name).is_empty() && stored == legacy) {
        Ok(())
    } else {
        Err(AccountHomeError::RelocatedManagedHome {
            stored: stored.to_path_buf(),
            expected,
        })
    }
}

/// Resolve an adopted account `dir` to an absolute path. A relative path uses
/// thegn's config dir as its base; refuse empty paths and results whose base is
/// still relative so neither can depend on the launched agent's working dir.
fn adopted_dir(raw: &str, home: &Path, config_dir: &Path) -> Option<PathBuf> {
    if raw.trim().is_empty() {
        return None;
    }
    let dir = PathBuf::from(util::expand_tilde_in(raw, home));
    let resolved = if dir.is_absolute() {
        dir
    } else {
        config_dir.join(dir)
    };
    resolved.is_absolute().then_some(resolved)
}

fn resolved_entries(
    cfg: &Config,
    db: &Db,
    provider_id: &str,
) -> anyhow::Result<Vec<(String, PathBuf, bool)>> {
    let accounts = list_accounts_snapshot(db, provider_id)?;
    Ok(resolved_entries_from_accounts(cfg, provider_id, &accounts))
}

fn resolved_entries_from_accounts(
    cfg: &Config,
    provider_id: &str,
    accounts: &[(String, String, bool)],
) -> Vec<(String, PathBuf, bool)> {
    let mut entries = Vec::new();
    // Every configured name, including one whose adopted home is refused.
    let mut configured = HashSet::new();
    let home = util::home();
    let config_dir = util::thegn_config_dir();
    for account in cfg.accounts.iter().filter(|a| a.provider == provider_id) {
        configured.insert(account.name.clone());
        let dir = match &account.dir {
            Some(d) => match adopted_dir(d, &home, &config_dir) {
                Some(dir) => dir,
                None => {
                    crate::msg::warn(&format!(
                        "account '{}' has an empty or non-absolute adopted credential home; refusing to use it",
                        account.name
                    ));
                    continue;
                }
            },
            None => managed_dir(provider_id, &account.name),
        };
        let managed = account.dir.is_none();
        if !entries.iter().any(|(name, existing, existing_managed)| {
            name == &account.name && existing == &dir && *existing_managed == managed
        }) {
            entries.push((account.name.clone(), dir, managed));
        }
    }
    for (name, dir, managed) in accounts {
        // Configuration is the authority for its names: a stored row with a
        // configured name is shadowed, even when the configured home was
        // refused. Conflicting declarations inside the configuration are
        // what `conflicting_names` refuses (THE-509).
        if configured.contains(name) {
            continue;
        }
        entries.push((name.clone(), PathBuf::from(dir.as_str()), *managed));
    }
    entries
}

/// True when `name` declares more than one home or ownership mode.
fn has_conflicting_name(entries: &[(String, PathBuf, bool)], name: &str) -> bool {
    let mut seen: Option<(&Path, bool)> = None;
    for (entry_name, dir, managed) in entries {
        if entry_name.as_str() != name {
            continue;
        }
        let mapping = (dir.as_path(), *managed);
        match seen {
            Some(previous) if previous != mapping => return true,
            Some(_) => {}
            None => seen = Some(mapping),
        }
    }
    false
}

/// Exact names with more than one declared home or ownership mode.
fn conflicting_names(entries: &[(String, PathBuf, bool)]) -> HashSet<String> {
    #[cfg(test)]
    test_probe::note_full_registry_check();
    let mut mappings: std::collections::HashMap<&str, HashSet<(&Path, bool)>> =
        std::collections::HashMap::new();
    for (name, dir, managed) in entries {
        mappings
            .entry(name)
            .or_default()
            .insert((dir.as_path(), *managed));
    }
    mappings
        .into_iter()
        .filter(|(_, homes)| homes.len() > 1)
        .map(|(name, _)| name.to_owned())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum DirKey {
    /// Same filesystem object (follows symlinks; catches bind mounts).
    Fs(String),
    /// The directory does not exist yet: compare lexically.
    Lexical(PathBuf),
}

fn dir_key(dir: &Path) -> DirKey {
    match util::file_identity(dir) {
        Some(id) => DirKey::Fs(id),
        None => DirKey::Lexical(dir.components().collect()),
    }
}

/// Names participating in a shared physical directory. Existing directories
/// are compared by filesystem identity (including symlinks, `..` spellings,
/// and bind mounts); missing directories are compared by path components
/// (`.` and trailing slashes are normalized; `..` and symlinks are not).
/// Repeated records for the same exact logical name do not constitute a
/// collision.
fn shared_dirs(entries: &[(String, PathBuf, bool)]) -> HashSet<String> {
    #[cfg(test)]
    test_probe::note_full_registry_check();
    let mut owners: std::collections::HashMap<DirKey, HashSet<&str>> =
        std::collections::HashMap::new();
    for (name, dir, _) in entries {
        owners
            .entry(dir_key(dir))
            .or_default()
            .insert(name.as_str());
    }
    owners
        .into_values()
        .filter(|names| names.len() > 1)
        .flat_map(|names| names.into_iter().map(str::to_owned))
        .collect()
}

/// True when `name` shares a physical directory with a differently named
/// entry. Computes the target's key once instead of grouping every entry.
fn shares_dir_with_other(entries: &[(String, PathBuf, bool)], name: &str) -> bool {
    let mut target_keys = Vec::new();
    for (entry_name, dir, _) in entries {
        if entry_name.as_str() == name {
            target_keys.push(dir_key(dir));
        }
    }
    if target_keys.is_empty() {
        return false;
    }
    entries.iter().any(|(entry_name, dir, _)| {
        entry_name.as_str() != name && target_keys.contains(&dir_key(dir))
    })
}

/// Exact names that differ in bytes but are canonically equivalent (NFC) to
/// another configured or stored name. They render identically in every
/// picker and config file, so neither alias may select credentials: thegn
/// refuses both rather than guess which one the user meant.
fn normalization_ambiguous(entries: &[(String, PathBuf, bool)]) -> HashSet<String> {
    #[cfg(test)]
    test_probe::note_full_registry_check();
    let mut forms: std::collections::HashMap<std::borrow::Cow<'_, str>, HashSet<&str>> =
        std::collections::HashMap::new();
    for (name, _, _) in entries {
        forms.entry(nfc_form(name)).or_default().insert(name);
    }
    forms
        .into_values()
        .filter(|names| names.len() > 1)
        .flat_map(|names| names.into_iter().map(str::to_owned))
        .collect()
}

fn nfc_form(name: &str) -> std::borrow::Cow<'_, str> {
    if name.is_ascii() {
        std::borrow::Cow::Borrowed(name)
    } else {
        use unicode_normalization::UnicodeNormalization;
        std::borrow::Cow::Owned(name.nfc().collect::<String>())
    }
}

/// True when a differently named entry normalizes to the same NFC form.
fn normalization_conflicts(entries: &[(String, PathBuf, bool)], name: &str) -> bool {
    let target = nfc_form(name);
    let target: &str = &target;
    entries
        .iter()
        .any(|(other, _, _)| other.as_str() != name && &*nfc_form(other.as_str()) == target)
}

/// The agent's effective on-host config dir when thegn does **not** manage
/// an account for it: the inherited `home_env` env var (tilde-expanded) if set,
/// else `~/<default_dir>`. Returns `Some` only when the dir already exists — we
/// carve an existing dir writable in the sandbox, we don't fabricate one from a
/// stray env var. Used to overmount the agent's config dir read-write under a
/// read-only `$HOME` so it can write its runtime state (`session-env`, `todos`,
/// shell snapshots) — parity with the managed-account path.
pub fn effective_config_dir(p: &Provider) -> Option<String> {
    let env_val = std::env::var(p.home_env).ok(); // best-effort: optional input: the variable may legitimately be unset
    let home = std::env::var("HOME").ok(); // best-effort: optional input: the variable may legitimately be unset
    resolve_config_dir(env_val.as_deref(), home.as_deref(), p.default_dir)
}

/// Pure core of [`effective_config_dir`]: pick the config dir from the resolved
/// env var (tilde-expanded) or `<home>/<default_dir>`, returning it only when it
/// exists on disk. Split out so the env reads stay at the edge and the choice is
/// unit-testable without mutating process-global env.
fn resolve_config_dir(
    env_val: Option<&str>,
    home: Option<&str>,
    default_dir: &str,
) -> Option<String> {
    let dir = match env_val {
        Some(v) if !v.is_empty() => util::expand_tilde(v),
        _ => format!("{}/{default_dir}", home.filter(|h| !h.is_empty())?),
    };
    std::path::Path::new(&dir).is_dir().then_some(dir)
}

/// The full merged account list for a provider (config + DB-managed), for the
/// picker. Config entries take precedence on name collisions.
pub fn list(cfg: &Config, db: &Db, provider_id: &str) -> Vec<AccountInfo> {
    match list_checked(cfg, db, provider_id) {
        Ok(accounts) => accounts,
        Err(error) => {
            crate::msg::warn(&format!(
                "could not discover coding-agent account owners for {provider_id}: {error}"
            ));
            Vec::new()
        }
    }
}

/// Checked picker listing. A failed account registry read is surfaced so the
/// picker cannot present a partial list as complete.
pub fn list_checked(cfg: &Config, db: &Db, provider_id: &str) -> anyhow::Result<Vec<AccountInfo>> {
    let entries = resolved_entries(cfg, db, provider_id)?;
    let conflicting = conflicting_names(&entries);
    let shared = shared_dirs(&entries);
    if !shared.is_empty() {
        let mut names: Vec<_> = shared.iter().cloned().collect();
        names.sort();
        crate::msg::warn(&format!(
            "refusing coding-agent accounts with shared credential directories: {}",
            names.join(", ")
        ));
    }
    let ambiguous = normalization_ambiguous(&entries);
    if !ambiguous.is_empty() {
        let mut names: Vec<_> = ambiguous.iter().map(|n| format!("{n:?}")).collect();
        names.sort();
        crate::msg::warn(&format!(
            "refusing coding-agent accounts whose names are identical after Unicode normalization: {}",
            names.join(", ")
        ));
    }
    Ok(entries
        .into_iter()
        .filter(|(name, _, _)| {
            !shared.contains(name)
                && !conflicting.contains(name)
                && !ambiguous.contains(name)
                && validate_account_name(name).is_ok()
        })
        .map(|(name, dir, managed)| AccountInfo {
            authed: marked_authed(provider_id, &dir),
            managed,
            name,
            provider: provider_id.to_string(),
            dir,
        })
        .collect())
}

// --- active-account pointers (over the ui_state KV store) -------------------

fn scope_global(p: &str) -> String {
    format!("account:{p}")
}
fn scope_ws(p: &str, slug: &str) -> String {
    format!("account:{p}:ws:{slug}")
}
fn scope_wt(p: &str, worktree: &str) -> String {
    format!("account:{p}:wt:{worktree}")
}

/// Which pointer selected the active account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveSource {
    /// A pin on this worktree alone.
    Worktree,
    /// The trusted `[workspace]` config overlay.
    Overlay,
    /// The workspace pointer the pickers write.
    Workspace,
    /// The pointer shared by every workspace.
    Global,
}

/// The active account name for `provider`, by precedence, with every pointer
/// read checked: a failed read is an error, never a fall-through to a broader
/// scope (that would select another account's credentials).
///
/// Resolving several providers for one launch? Use [`ActiveAccountScope`] so
/// the workspace overlay (a repository-registry read) is resolved once.
pub fn active_name_checked(
    cfg: &Config,
    db: &Db,
    worktree: &str,
    slug: Option<&str>,
    provider_id: &str,
) -> anyhow::Result<Option<String>> {
    Ok(ActiveAccountScope::new(cfg, db, worktree, slug)
        .active_source_checked(provider_id)?
        .map(|(name, _)| name))
}

/// [`active_name_checked`], with the pointer that supplied the name.
pub fn active_source_checked(
    cfg: &Config,
    db: &Db,
    worktree: &str,
    slug: Option<&str>,
    provider_id: &str,
) -> anyhow::Result<Option<(String, ActiveSource)>> {
    ActiveAccountScope::new(cfg, db, worktree, slug).active_source_checked(provider_id)
}

/// One launch's account-selection scope (worktree + tab slug), resolving
/// [`active_name_checked`] for any number of providers while reading the
/// workspace overlay — and with it the repository-slug registry — at most
/// once, and only when some provider has no worktree pin (THE-3804).
pub struct ActiveAccountScope<'a> {
    cfg: &'a Config,
    db: &'a Db,
    worktree: &'a str,
    slug: Option<&'a str>,
    overlay: std::cell::OnceCell<crate::workspace_overlay::WorkspaceOverlay<'a>>,
}

impl<'a> ActiveAccountScope<'a> {
    /// A scope for `worktree` in the tab namespace `slug`.
    pub fn new(cfg: &'a Config, db: &'a Db, worktree: &'a str, slug: Option<&'a str>) -> Self {
        Self {
            cfg,
            db,
            worktree,
            slug,
            overlay: std::cell::OnceCell::new(),
        }
    }

    /// [`active_name_checked`] for `provider_id` in this scope.
    pub fn active_name_checked(&self, provider_id: &str) -> anyhow::Result<Option<String>> {
        Ok(self
            .active_source_checked(provider_id)?
            .map(|(name, _)| name))
    }

    /// [`active_name_checked`], with the pointer that supplied the name.
    pub fn active_source_checked(
        &self,
        provider_id: &str,
    ) -> anyhow::Result<Option<(String, ActiveSource)>> {
        use anyhow::Context as _;

        let (db, worktree) = (self.db, self.worktree);
        if let Some(n) = db
            .get_ui_state(&scope_wt(provider_id, worktree), "active")
            .with_context(|| {
                format!("read the {provider_id} account pinned to worktree {worktree}")
            })?
        {
            return Ok(Some((n, ActiveSource::Worktree)));
        }
        if let Some(slug) = self.slug {
            // THE-515: the trusted overlay is selected by the one refusing
            // resolver. `slug` is still the tab namespace until RepositoryId
            // binding lands. A refused overlay REFUSES: no workspace pointer and
            // no global account stand in for the block the user pinned.
            let overlay = self
                .overlay
                .get_or_init(|| self.cfg.workspace_overlay_for_tab_slug(db, slug));
            if overlay.is_refused() {
                return Ok(None);
            }
            if let Some(n) = overlay.overlay().and_then(|w| w.accounts.get(provider_id)) {
                return Ok(Some((n.clone(), ActiveSource::Overlay)));
            }
            if let Some(n) = db
                .get_ui_state(&scope_ws(provider_id, slug), "active")
                .with_context(|| {
                    format!("read the {provider_id} account pinned to workspace {slug}")
                })?
            {
                return Ok(Some((n, ActiveSource::Workspace)));
            }
        }
        Ok(db
            .get_ui_state(&scope_global(provider_id), "active")
            .with_context(|| format!("read the global {provider_id} account"))?
            .map(|n| (n, ActiveSource::Global)))
    }
}

/// The active account *name* for `provider`, by precedence. `None` ⇒ no
/// selection (the CLI uses its own default home). Lenient: a failed read is
/// `None` (no selection), never a broader scope's account; launch decisions
/// that must not guess use [`active_name_checked`].
pub fn active_name(
    cfg: &Config,
    db: &Db,
    worktree: &str,
    slug: Option<&str>,
    provider_id: &str,
) -> Option<String> {
    // best-effort: display-only lenient read; launch decisions use active_name_checked
    active_name_checked(cfg, db, worktree, slug, provider_id)
        .ok()
        .flatten()
}

/// Where an active selection can be pinned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bind {
    Global,
    Workspace,
    Worktree,
}

/// Set the active account for `provider` at the given binding scope.
pub fn set_active(
    db: &Db,
    bind: Bind,
    worktree: &str,
    slug: Option<&str>,
    provider_id: &str,
    name: &str,
) -> anyhow::Result<()> {
    validate_account_name(name)?;
    let scope = match bind {
        Bind::Global => scope_global(provider_id),
        Bind::Workspace => scope_ws(provider_id, slug.unwrap_or_default()),
        Bind::Worktree => scope_wt(provider_id, worktree),
    };
    db.set_ui_state(&scope, "active", name)?;
    Ok(())
}

/// Remove the active-account pointer at `bind`, but only while it still names
/// `name`. `false` when the pointer named another account or was absent, so a
/// stale request never clears someone else's selection.
pub fn clear_active(
    db: &Db,
    bind: Bind,
    worktree: &str,
    slug: Option<&str>,
    provider_id: &str,
    name: &str,
) -> anyhow::Result<bool> {
    let scope = match bind {
        Bind::Global => scope_global(provider_id),
        Bind::Workspace => scope_ws(provider_id, slug.unwrap_or_default()),
        Bind::Worktree => scope_wt(provider_id, worktree),
    };
    db.del_ui_state_if(&scope, "active", name)
}

/// Resolve the credential-home dir to inject for the active account, if any.
pub fn resolve_dir(
    cfg: &Config,
    db: &Db,
    worktree: &str,
    slug: Option<&str>,
    provider_id: &str,
) -> Option<PathBuf> {
    let name = active_name(cfg, db, worktree, slug, provider_id)?;
    account_dir(cfg, db, provider_id, &name)
}

/// The `(env_var, dir)` to inject when launching `choice` in `worktree`, or
/// `None` when the agent has no provider or no active account. Records
/// `last_used` on the resolved account.
pub fn launch_env(
    cfg: &Config,
    db: &Db,
    worktree: &str,
    slug: Option<&str>,
    choice: &str,
) -> Option<(String, PathBuf)> {
    // best-effort: legacy display callers retain the lenient behavior; launches use launch_env_checked.
    launch_env_checked(cfg, db, worktree, slug, choice)
        .ok()
        .flatten()
}

/// Resolve the active account home for a launch, preserving failures while
/// reading the scoped account pointer so a caller cannot fall through to a
/// different account's credentials.
pub fn launch_env_checked(
    cfg: &Config,
    db: &Db,
    worktree: &str,
    slug: Option<&str>,
    choice: &str,
) -> anyhow::Result<Option<(String, PathBuf)>> {
    let Some(p) = provider_for(cfg, choice) else {
        return Ok(None);
    };
    let Some(name) = active_name_checked(cfg, db, worktree, slug, p.id)? else {
        return Ok(None);
    };
    // A refused or unreadable registry keeps the launch refusal's message on
    // top and the underlying cause in the error chain.
    let checked = anyhow::Context::with_context(account_dir_checked(cfg, db, p.id, &name), || {
        format!(
            "selected {} account {name:?} has no safe, uniquely owned credential home",
            p.id
        )
    })?;
    let Some(dir) = checked else {
        anyhow::bail!(
            "selected {} account {name:?} has no safe, uniquely owned credential home",
            p.id
        );
    };
    let _ = db.touch_account(p.id, &name, util::now()); // best-effort: cache write: last-used touch; git/forge stays the source of truth
    Ok(Some((p.home_env.to_string(), dir)))
}

/// A short chip label for the resolved account (`"codex:work"`), or `None`.
pub fn chip_label(
    cfg: &Config,
    db: &Db,
    worktree: &str,
    slug: Option<&str>,
    choice: &str,
) -> Option<String> {
    let p = provider_for(cfg, choice)?;
    let name = active_name(cfg, db, worktree, slug, p.id)?;
    Some(format!("{}:{}", p.id, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Account, NamedCommand};

    fn agent(name: &str, command: &str, provider: Option<&str>) -> NamedCommand {
        NamedCommand {
            backends: Vec::new(),
            failover: Default::default(),
            params: Default::default(),
            name: name.into(),
            command: command.into(),
            hints: vec![],
            provider: provider.map(|s| s.into()),
            harness: None,
            resume: false,
            route_via_proxy: false,
            model: None,
            env: Default::default(),
            permissions: Vec::new(),
            drawer_scope: None,
            drawer_cwd: None,
        }
    }

    #[test]
    fn infer_provider_from_command_basename() {
        assert_eq!(infer_provider("codex --foo").map(|p| p.id), Some("codex"));
        assert_eq!(
            infer_provider("/usr/bin/claude").map(|p| p.id),
            Some("claude")
        );
        assert_eq!(infer_provider("vim ."), None);
        assert_eq!(infer_provider(""), None);
    }

    #[test]
    fn infer_provider_shell_splits_quoted_paths_and_skips_env_assignments() {
        let id = |c: &str| infer_provider(c).map(|p| p.id);
        assert_eq!(id("\"/opt/My Tools/codex\" --foo"), Some("codex"));
        assert_eq!(id("'/opt/My Tools/claude'"), Some("claude"));
        assert_eq!(id(r"/opt/My\ Tools/codex"), Some("codex"));
        assert_eq!(id("X=1 codex"), Some("codex"));
        assert_eq!(id("env X=1 codex resume"), Some("codex"));
        assert_eq!(id("env FOO='a b' claude"), Some("claude"));
        assert_eq!(id("CODEX_HOME=/tmp/other codex"), None);
        assert_eq!(id("env CLAUDE_CONFIG_DIR=/tmp/other claude"), None);
        assert_eq!(id("/usr/bin/env -i FOO='a b' claude"), None);
        assert_eq!(id("env -u HOME codex"), None);
        assert_eq!(id("env -S 'claude' codex"), None);
        assert_eq!(id("env"), None);
        assert_eq!(id("X=1"), None);
        assert_eq!(id("\"unterminated codex"), None);
        // `--name=value` is a flag of the program, not an env assignment.
        assert_eq!(id("vim --cmd=codex"), None);
    }

    #[test]
    fn infer_provider_preserves_native_windows_path_separators() {
        assert_eq!(
            infer_provider(r"C:\Tools\codex.exe --foo").map(|p| p.id),
            Some("codex")
        );
    }

    #[test]
    fn relative_adopted_dir_resolves_against_the_config_dir() {
        let _state = crate::testenv::IsolatedState::new();
        let config_dir = util::thegn_config_dir();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        let absolute = _state.root().join("absolute-creds");
        cfg.accounts.extend([
            Account {
                name: "rel".into(),
                provider: "codex".into(),
                dir: Some("creds".into()),
            },
            Account {
                name: "abs".into(),
                provider: "codex".into(),
                dir: Some(absolute.to_string_lossy().into_owned()),
            },
        ]);
        let entries = resolved_entries(&cfg, &db, "codex").unwrap();
        let dir_of = |n: &str| entries.iter().find(|(e, _, _)| e == n).unwrap().1.clone();
        let rel = dir_of("rel");
        assert!(
            rel.is_absolute(),
            "relative dir injected unresolved: {rel:?}"
        );
        assert_eq!(rel, config_dir.join("creds"));
        assert_eq!(dir_of("abs"), absolute);
        assert_eq!(
            adopted_dir("~/creds", _state.root(), &config_dir),
            Some(_state.root().join("creds"))
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn relative_config_base_refuses_adopted_relative_dir_at_launch() {
        let _state = crate::testenv::IsolatedState::with_env(&[("XDG_CONFIG_HOME", "relative")]);
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.agents.push(agent("codex", "codex", None));
        cfg.accounts.push(Account {
            name: "relative".into(),
            provider: "codex".into(),
            dir: Some("creds".into()),
        });
        set_active(&db, Bind::Global, "/wt", None, "codex", "relative").unwrap();
        // A relative XDG_CONFIG_HOME is ignored, so the base stays absolute;
        // a relative base would still be refused by `adopted_dir`.
        assert!(util::thegn_config_dir().is_absolute());
        assert_eq!(
            adopted_dir("creds", _state.root(), Path::new("relative")),
            None
        );
        let launched = launch_env_checked(&cfg, &db, "/wt", None, "codex").unwrap();
        assert!(
            launched.as_ref().is_none_or(|(_, dir)| dir.is_absolute()),
            "{launched:?}"
        );
    }

    #[test]
    fn overlong_alphanumeric_names_get_a_bounded_hashed_component() {
        let long = "a".repeat(300);
        let component = home_component(&long);
        assert!(
            component.len() <= MAX_HOME_COMPONENT,
            "component is {} bytes",
            component.len()
        );
        assert_ne!(component, home_component(&"a".repeat(301)));
        // Names that already fit keep their existing path.
        let fits = "b".repeat(MAX_HOME_COMPONENT);
        assert_eq!(home_component(&fits), fits);
    }

    #[test]
    fn overlong_alphanumeric_name_creates_a_managed_home() {
        let _state = crate::testenv::IsolatedState::new();
        let long = "a".repeat(300);
        let home = ensure_managed_home("codex", &long).unwrap();
        assert!(home.is_dir());
    }

    #[test]
    fn provider_for_prefers_explicit_then_infers() {
        let mut cfg = Config::default();
        // Explicit provider field overrides the command basename.
        cfg.agents.push(agent("cc", "my-wrapper", Some("claude")));
        // No explicit field → infer from the command.
        cfg.agents.push(agent("codex", "codex resume", None));
        cfg.agents.push(agent("plain", "bash", None));
        assert_eq!(provider_for(&cfg, "cc").map(|p| p.id), Some("claude"));
        assert_eq!(provider_for(&cfg, "codex").map(|p| p.id), Some("codex"));
        assert_eq!(provider_for(&cfg, "plain"), None);
        assert_eq!(provider_for(&cfg, "missing"), None);
    }

    #[test]
    fn option_bearing_env_wrapper_does_not_select_an_account_at_launch() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.agents
            .push(agent("wrapped", "env -S 'claude' codex", None));
        cfg.accounts.push(Account {
            name: "work".into(),
            provider: "codex".into(),
            dir: Some("/creds/codex-work".into()),
        });
        set_active(&db, Bind::Global, "/wt", None, "codex", "work").unwrap();
        assert_eq!(provider_for(&cfg, "wrapped"), None);
        assert_eq!(
            launch_env_checked(&cfg, &db, "/wt", None, "wrapped").unwrap(),
            None
        );

        cfg.agents[0].command = "env -i CODEX_HOME=/injected codex".into();
        assert_eq!(provider_for(&cfg, "wrapped"), None);
        assert_eq!(
            launch_env_checked(&cfg, &db, "/wt", None, "wrapped").unwrap(),
            None
        );
    }

    #[test]
    fn account_dir_prefers_config_then_db() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "adopted".into(),
            provider: "codex".into(),
            dir: Some("~/x/.codex-work".into()),
        });
        cfg.accounts.push(Account {
            name: "managed-cfg".into(),
            provider: "codex".into(),
            dir: None,
        });
        // Config: explicit dir is tilde-expanded.
        assert_eq!(
            account_dir(&cfg, &db, "codex", "adopted"),
            Some(PathBuf::from(util::expand_tilde("~/x/.codex-work")))
        );
        // Config without dir → the managed path.
        assert_eq!(
            account_dir(&cfg, &db, "codex", "managed-cfg"),
            Some(managed_dir("codex", "managed-cfg"))
        );
        // Unknown → None, until registered in the DB.
        assert_eq!(account_dir(&cfg, &db, "codex", "db-only"), None);
        db.put_account("codex", "db-only", "/var/creds", true, 1)
            .unwrap();
        assert_eq!(account_dir(&cfg, &db, "codex", "db-only"), None);
    }

    #[test]
    fn legacy_home_with_a_slug_alias_is_not_claimed() {
        let state = crate::testenv::IsolatedState::new();
        let anchor = state.state_home().join("thegn");
        std::fs::create_dir_all(&anchor).unwrap();
        let private =
            crate::fsperm::ensure_private_dir_beneath(&anchor, Path::new("accounts/codex/work"))
                .unwrap();
        let home = private.path().to_path_buf();
        std::fs::write(home.join("auth.json"), b"credential bytes").unwrap();

        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.extend([
            Account {
                name: "work".into(),
                provider: "codex".into(),
                dir: None,
            },
            Account {
                name: "Work".into(),
                provider: "codex".into(),
                dir: None,
            },
        ]);

        assert_eq!(account_dir(&cfg, &db, "codex", "work"), None);
        assert!(!home.join(OWNER_MANIFEST).exists());
        assert!(matches!(
            ensure_managed_home_claiming("codex", "work", &["Work".to_string()], false),
            Err(AccountHomeError::AmbiguousLegacyHome { aliases, .. })
                if aliases == vec!["Work".to_string()]
        ));
    }

    #[test]
    fn legacy_home_alias_list_is_exact() {
        let entries = [
            ("work".to_string(), PathBuf::new(), true),
            ("Work".to_string(), PathBuf::new(), true),
            ("WORK".to_string(), PathBuf::new(), false),
            ("work/x".to_string(), PathBuf::new(), true),
        ];

        assert_eq!(
            legacy_aliases(&entries, "codex", "work"),
            vec!["Work".to_string()]
        );
    }

    #[test]
    fn legacy_home_without_aliases_is_still_claimed() {
        let state = crate::testenv::IsolatedState::new();
        let anchor = state.state_home().join("thegn");
        std::fs::create_dir_all(&anchor).unwrap();
        let private =
            crate::fsperm::ensure_private_dir_beneath(&anchor, Path::new("accounts/codex/work"))
                .unwrap();
        let home = private.path().to_path_buf();

        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "work".into(),
            provider: "codex".into(),
            dir: None,
        });

        assert_eq!(account_dir(&cfg, &db, "codex", "work"), Some(home.clone()));
        assert_eq!(
            std::fs::read(home.join(OWNER_MANIFEST)).unwrap(),
            owner_manifest("codex", "work")
        );
    }

    #[test]
    fn unambiguous_legacy_slug_home_moves_to_the_canonical_home() {
        let _state = crate::testenv::IsolatedState::new();
        let legacy = managed_root().join("codex/work");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("auth.json"), b"legacy credential").unwrap();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "Work".into(),
            provider: "codex".into(),
            dir: None,
        });

        let resolved = account_dir(&cfg, &db, "codex", "Work").unwrap();

        assert_eq!(resolved, managed_dir("codex", "Work"));
        assert!(!legacy.exists());
        assert_eq!(
            std::fs::read(resolved.join("auth.json")).unwrap(),
            b"legacy credential"
        );
        assert_eq!(
            std::fs::read(resolved.join(OWNER_MANIFEST)).unwrap(),
            owner_manifest("codex", "Work")
        );
    }

    #[test]
    fn colliding_legacy_slug_home_stays_quarantined() {
        let _state = crate::testenv::IsolatedState::new();
        let legacy = managed_root().join("codex/work");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("auth.json"), b"legacy credential").unwrap();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.extend([
            Account {
                name: "Work".into(),
                provider: "codex".into(),
                dir: None,
            },
            Account {
                name: "work".into(),
                provider: "codex".into(),
                dir: None,
            },
        ]);

        assert_eq!(account_dir(&cfg, &db, "codex", "Work"), None);
        assert_eq!(account_dir(&cfg, &db, "codex", "work"), None);
        assert!(legacy.join("auth.json").exists());
        assert!(!managed_dir("codex", "Work").exists());
        assert!(!legacy.join(OWNER_MANIFEST).exists());
    }

    #[test]
    fn legacy_owner_scan_includes_db_rows_hidden_by_config_precedence() {
        let _state = crate::testenv::IsolatedState::new();
        let legacy = managed_root().join("codex/work");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("auth.json"), b"legacy credential").unwrap();
        let db = Db::open_memory().unwrap();
        db.put_account("codex", "work", &legacy.to_string_lossy(), true, 1)
            .unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "Work".into(),
            provider: "codex".into(),
            dir: None,
        });

        assert_eq!(account_dir(&cfg, &db, "codex", "Work"), None);
        assert!(legacy.join("auth.json").exists());
        assert!(!managed_dir("codex", "Work").exists());
    }

    #[test]
    fn legacy_move_retries_after_database_persistence_failure() {
        let _state = crate::testenv::IsolatedState::new();
        let legacy = managed_root().join("codex/work");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("auth.json"), b"legacy credential").unwrap();
        let db = Db::open_memory().unwrap();
        db.put_account("codex", "Work", &legacy.to_string_lossy(), true, 1)
            .unwrap();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER fail_account_move BEFORE UPDATE ON accounts
                 BEGIN SELECT RAISE(FAIL, 'simulated persistence failure'); END;",
            )
            .unwrap();

        assert_eq!(account_dir(&Config::default(), &db, "codex", "Work"), None);
        let canonical = managed_dir("codex", "Work");
        assert!(!legacy.exists());
        assert_eq!(
            std::fs::read(canonical.join("auth.json")).unwrap(),
            b"legacy credential"
        );
        db.conn()
            .execute_batch("DROP TRIGGER fail_account_move;")
            .unwrap();

        assert_eq!(
            account_dir(&Config::default(), &db, "codex", "Work"),
            Some(canonical.clone())
        );
        assert_eq!(
            db.account_dir("codex", "Work").unwrap().as_deref(),
            Some(canonical.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn legacy_owner_scan_fails_closed_on_an_unreadable_db_row() {
        let _state = crate::testenv::IsolatedState::new();
        let legacy = managed_root().join("codex/work");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("auth.json"), b"legacy credential").unwrap();
        let db = Db::open_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO accounts(provider, name, dir, managed, created_at)
                 VALUES ('codex', 'other', ?1, 'not-an-integer', 1)",
                [&legacy.to_string_lossy()],
            )
            .unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "Work".into(),
            provider: "codex".into(),
            dir: None,
        });

        assert_eq!(account_dir(&cfg, &db, "codex", "Work"), None);
        assert!(legacy.join("auth.json").exists());
        assert!(!managed_dir("codex", "Work").exists());
    }

    #[test]
    fn legacy_home_alias_with_an_empty_new_home_is_claimed() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.extend([
            Account {
                name: "work".into(),
                provider: "codex".into(),
                dir: None,
            },
            Account {
                name: "Work".into(),
                provider: "codex".into(),
                dir: None,
            },
        ]);

        assert_eq!(
            account_dir(&cfg, &db, "codex", "work"),
            Some(managed_dir("codex", "work"))
        );
        assert_eq!(
            std::fs::read(managed_dir("codex", "work").join(OWNER_MANIFEST)).unwrap(),
            owner_manifest("codex", "work")
        );
    }

    #[test]
    fn legacy_home_with_a_manifest_and_an_alias_verifies() {
        let _state = crate::testenv::IsolatedState::new();
        let home = ensure_managed_home("codex", "work").unwrap();
        std::fs::write(home.join("auth.json"), b"credential bytes").unwrap();

        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.extend([
            Account {
                name: "work".into(),
                provider: "codex".into(),
                dir: None,
            },
            Account {
                name: "Work".into(),
                provider: "codex".into(),
                dir: None,
            },
        ]);

        assert_eq!(account_dir(&cfg, &db, "codex", "work"), Some(home));
    }

    #[test]
    fn home_components_are_distinct_for_separator_and_case_aliases() {
        let components: HashSet<_> = ["work/a", "work-a", "work_a", "Work-A"]
            .into_iter()
            .map(home_component)
            .collect();
        assert_eq!(components.len(), 4);
        let punctuation = home_component("!!!");
        let empty = home_component("");
        assert!(!punctuation.is_empty());
        assert!(!empty.is_empty());
        assert_ne!(punctuation, empty);
        assert_eq!(home_component("acct1"), "acct1");
    }

    #[test]
    fn digest_components_cannot_be_spelled_as_a_verbatim_name() {
        // A name chosen to equal another name's digest component is itself
        // non-canonical because slugify normalizes `_`, so it gets its own digest.
        let target = home_component("Work");
        assert!(target.contains('_'));
        assert_ne!(home_component(&target), target);
        assert!(!home_component("work").contains('_'));
    }

    #[test]
    fn overlong_account_names_get_bounded_distinct_components() {
        let long_a = "a".repeat(300);
        let long_b = format!("{}b", "a".repeat(299));
        let a = home_component(&long_a);
        let b = home_component(&long_b);
        assert_ne!(a, b);
        assert!(a.len() <= 64, "{a}");
        assert!(b.len() <= 64, "{b}");
        // The boundary name is still verbatim; one byte more is digested.
        let edge = "a".repeat(MAX_HOME_COMPONENT);
        assert_eq!(home_component(&edge), edge);
        assert_ne!(home_component(&format!("{edge}a")), format!("{edge}a"));

        let _state = crate::testenv::IsolatedState::new();
        let home = create_managed_home("codex", &long_a).unwrap();
        assert_eq!(home, managed_dir("codex", &long_a));
        assert!(matches!(
            create_managed_home("codex", &long_b),
            Ok(other) if other != home
        ));
    }

    #[test]
    fn unicode_normalization_aliases_are_refused() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        // "café" precomposed (NFC) in config and decomposed (NFD) in the DB.
        let nfc = "caf\u{e9}";
        let nfd = "cafe\u{301}";
        cfg.accounts.push(Account {
            name: nfc.into(),
            provider: "codex".into(),
            dir: None,
        });
        db.put_account(
            "codex",
            nfd,
            &managed_dir("codex", nfd).to_string_lossy(),
            true,
            1,
        )
        .unwrap();
        cfg.accounts.push(Account {
            name: "plain".into(),
            provider: "codex".into(),
            dir: None,
        });

        // Distinct physical components, but neither alias may be selected.
        assert_ne!(managed_dir("codex", nfc), managed_dir("codex", nfd));
        assert_eq!(account_dir(&cfg, &db, "codex", nfc), None);
        assert_eq!(account_dir(&cfg, &db, "codex", nfd), None);
        assert!(!managed_dir("codex", nfc).exists());
        assert!(!managed_dir("codex", nfd).exists());
        let names: Vec<_> = list(&cfg, &db, "codex")
            .into_iter()
            .map(|a| a.name)
            .collect();
        assert_eq!(names, vec!["plain".to_string()]);
        // A single non-ASCII name with no alias is still usable.
        assert!(normalization_ambiguous(&[(nfc.into(), PathBuf::new(), true)]).is_empty());
    }

    #[test]
    fn same_name_under_two_providers_has_separate_owned_homes() {
        let _state = crate::testenv::IsolatedState::new();
        let codex = ensure_managed_home("codex", "work").unwrap();
        let claude = ensure_managed_home("claude", "work").unwrap();
        assert_ne!(codex, claude);
        assert_eq!(
            std::fs::read(codex.join(OWNER_MANIFEST)).unwrap(),
            owner_manifest("codex", "work")
        );
        assert_eq!(
            std::fs::read(claude.join(OWNER_MANIFEST)).unwrap(),
            owner_manifest("claude", "work")
        );
        // Swapping one provider's home into the other's slot is refused.
        std::fs::remove_dir_all(&claude).unwrap();
        std::fs::rename(&codex, &claude).unwrap();
        assert!(matches!(
            ensure_managed_home("claude", "work"),
            Err(AccountHomeError::ForeignManifest { provider, name })
                if provider == "codex" && name == "work"
        ));
    }

    #[test]
    fn renamed_or_removed_account_never_reopens_the_old_home() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let cfg = Config::default();
        let old = create_managed_home("claude", "Work").unwrap();
        std::fs::write(old.join(".credentials.json"), b"old-secret").unwrap();
        db.put_account("claude", "Work", &old.to_string_lossy(), true, 1)
            .unwrap();
        assert_eq!(account_dir(&cfg, &db, "claude", "Work"), Some(old.clone()));

        // Rename: the new exact name gets a fresh, separately owned home.
        db.del_account("claude", "Work").unwrap();
        let renamed = create_managed_home("claude", "work").unwrap();
        assert_ne!(renamed, old);
        assert!(!renamed.join(".credentials.json").exists());
        db.put_account("claude", "work", &renamed.to_string_lossy(), true, 2)
            .unwrap();
        assert_eq!(account_dir(&cfg, &db, "claude", "Work"), None);
        assert_eq!(
            account_dir(&cfg, &db, "claude", "work"),
            Some(renamed.clone())
        );

        // Removal then re-add under the old name refuses the leftover bytes.
        assert!(matches!(
            create_managed_home("claude", "Work"),
            Err(AccountHomeError::HomeExists { path }) if path == old
        ));
        assert_eq!(
            std::fs::read(old.join(".credentials.json")).unwrap(),
            b"old-secret"
        );
    }

    #[test]
    fn pre_change_canonical_homes_survive_the_component_bound_change() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        let config_name = "c".repeat(65);
        let db_name = "d".repeat(65);
        let config_home = managed_dir("codex", &config_name);
        let db_home = managed_dir("codex", &db_name);
        std::fs::create_dir_all(&config_home).unwrap();
        std::fs::create_dir_all(&db_home).unwrap();
        std::fs::write(config_home.join("credentials.json"), b"config-secret").unwrap();
        std::fs::write(db_home.join("credentials.json"), b"db-secret").unwrap();
        cfg.accounts.push(Account {
            name: config_name.clone(),
            provider: "codex".into(),
            dir: None,
        });
        db.put_account("codex", &db_name, &db_home.to_string_lossy(), true, 1)
            .unwrap();

        assert_eq!(home_component(&config_name), config_name);
        assert_eq!(
            account_dir(&cfg, &db, "codex", &config_name),
            Some(config_home.clone())
        );
        assert_eq!(
            account_dir(&cfg, &db, "codex", &db_name),
            Some(db_home.clone())
        );
        assert_eq!(
            std::fs::read(config_home.join("credentials.json")).unwrap(),
            b"config-secret"
        );
        assert_eq!(
            std::fs::read(db_home.join("credentials.json")).unwrap(),
            b"db-secret"
        );
    }

    #[test]
    fn account_name_bound_covers_manifest_encoding_and_multibyte_names() {
        let _state = crate::testenv::IsolatedState::new();
        let accepted = "é".repeat(OWNER_NAME_MAX_BYTES / 2);
        let rejected = format!("{accepted}é");
        assert_eq!(accepted.len(), OWNER_NAME_MAX_BYTES);
        assert!(ensure_managed_home("codex", &accepted).is_ok());
        assert!(matches!(
            create_managed_home("codex", &rejected),
            Err(AccountHomeError::InvalidName)
        ));
        assert!(!managed_dir("codex", &rejected).exists());
        assert!(matches!(
            create_managed_home("codex", "."),
            Err(AccountHomeError::InvalidName)
        ));
        assert!(matches!(
            create_managed_home("codex", "bad\nname"),
            Err(AccountHomeError::InvalidName)
        ));
    }

    #[test]
    fn duplicate_exact_names_with_conflicting_homes_are_not_resolved() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "shared-name".into(),
            provider: "codex".into(),
            dir: Some("/first/home".into()),
        });
        cfg.accounts.push(Account {
            name: "shared-name".into(),
            provider: "codex".into(),
            dir: Some("/second/home".into()),
        });
        db.put_account("codex", "shared-name", "/third/home", true, 1)
            .unwrap();
        assert_eq!(account_dir(&cfg, &db, "codex", "shared-name"), None);
        assert!(
            !list(&cfg, &db, "codex")
                .iter()
                .any(|account| account.name == "shared-name")
        );
    }

    #[test]
    fn identical_config_and_db_mappings_collapse_to_one_authority() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "same".into(),
            provider: "codex".into(),
            dir: None,
        });
        let home = managed_dir("codex", "same");
        db.put_account("codex", "same", &home.to_string_lossy(), true, 1)
            .unwrap();
        assert_eq!(account_dir(&cfg, &db, "codex", "same"), Some(home));
        assert_eq!(list(&cfg, &db, "codex").len(), 1);
    }

    #[test]
    fn empty_account_names_are_rejected_before_managed_home_creation() {
        let _state = crate::testenv::IsolatedState::new();

        for name in ["", " \t\n"] {
            assert!(matches!(
                ensure_managed_home("codex", name),
                Err(AccountHomeError::InvalidName)
            ));
            assert!(matches!(
                create_managed_home("codex", name),
                Err(AccountHomeError::InvalidName)
            ));
            assert!(!managed_dir("codex", name).exists());
        }
    }

    #[test]
    fn empty_configured_account_names_cannot_be_selected_or_listed() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "".into(),
            provider: "codex".into(),
            dir: Some("/shared/creds".into()),
        });

        assert_eq!(account_dir(&cfg, &db, "codex", ""), None);
        assert!(list(&cfg, &db, "codex").is_empty());
    }

    #[test]
    fn empty_adopted_dir_is_refused_not_injected_as_empty_home() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        for (name, dir) in [("blank", ""), ("spaces", "  ")] {
            let mut cfg = Config::default();
            cfg.agents.push(agent("codex", "codex", None));
            cfg.accounts.push(Account {
                name: name.into(),
                provider: "codex".into(),
                dir: Some(dir.into()),
            });
            set_active(&db, Bind::Worktree, "/wt", None, "codex", name).unwrap();
            assert_eq!(account_dir(&cfg, &db, "codex", name), None);
            assert!(list(&cfg, &db, "codex").is_empty());
            assert!(launch_env_checked(&cfg, &db, "/wt", None, "codex").is_err());
        }
    }

    #[test]
    fn account_dir_checked_refuses_registered_account_with_refused_adopted_dir() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "blank".into(),
            provider: "codex".into(),
            dir: Some(String::new()),
        });

        assert!(account_dir_checked(&cfg, &db, "codex", "blank").is_err());
        assert_eq!(
            account_dir_checked(&cfg, &db, "codex", "absent").unwrap(),
            None
        );
    }

    #[test]
    fn targeted_account_refusal_checks_match_full_registry_checks() {
        let entries = vec![
            ("work".to_string(), PathBuf::from("/thegn-check/p1"), true),
            ("work".to_string(), PathBuf::from("/thegn-check/p5"), true),
            ("Work".to_string(), PathBuf::from("/thegn-check/p2"), false),
            ("other".to_string(), PathBuf::from("/thegn-check/p1"), false),
            ("other".to_string(), PathBuf::from("/thegn-check/p1"), false),
            (
                "caf\u{e9}".to_string(),
                PathBuf::from("/thegn-check/p3"),
                true,
            ),
            (
                "cafe\u{301}".to_string(),
                PathBuf::from("/thegn-check/p4"),
                true,
            ),
        ];
        let conflicting = conflicting_names(&entries);
        let shared = shared_dirs(&entries);
        let ambiguous = normalization_ambiguous(&entries);
        for (name, _, _) in &entries {
            assert_eq!(
                has_conflicting_name(&entries, name),
                conflicting.contains(name)
            );
            assert_eq!(shares_dir_with_other(&entries, name), shared.contains(name));
            assert_eq!(
                normalization_conflicts(&entries, name),
                ambiguous.contains(name)
            );
        }
    }

    fn run_concurrent_migration_race(checked: bool, suffix: &str) {
        use std::sync::{Arc, Barrier};

        let db = Db::open_memory().unwrap();
        let managed_name = format!("WorkRace{suffix}");
        let adopted_name = format!("AdoptedRace{suffix}");
        let legacy = managed_root()
            .join("codex")
            .join(util::slugify(&managed_name));
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("auth.json"), b"legacy credential").unwrap();
        db.put_account("codex", &managed_name, &legacy.to_string_lossy(), true, 1)
            .unwrap();
        let canonical = managed_dir("codex", &managed_name);
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: adopted_name.clone(),
            provider: "codex".into(),
            dir: Some(canonical.to_string_lossy().into_owned()),
        });

        let migration_entered = Arc::new(Barrier::new(2));
        let migration_release = Arc::new(Barrier::new(2));
        {
            let entered = migration_entered.clone();
            let release = migration_release.clone();
            test_probe::set_migration_persist_hook("codex", &managed_name, move || {
                entered.wait();
                release.wait();
            });
        }
        let competitor_entered = Arc::new(Barrier::new(2));
        let competitor_release = Arc::new(Barrier::new(2));
        {
            let entered = competitor_entered.clone();
            let release = competitor_release.clone();
            test_probe::set_home_lock_hook("codex", &adopted_name, move || {
                entered.wait();
                release.wait();
            });
        }

        let migration_db = db.open_peer().unwrap();
        let migration_cfg = cfg.clone();
        let migration_name = managed_name.clone();
        let migration = std::thread::spawn(move || -> Result<bool, String> {
            if checked {
                account_dir_checked(&migration_cfg, &migration_db, "codex", &migration_name)
                    .map(|dir| dir.is_some())
                    .map_err(|error| error.to_string())
            } else {
                Ok(account_dir(&migration_cfg, &migration_db, "codex", &migration_name).is_some())
            }
        });
        migration_entered.wait();

        let competitor_db = db.open_peer().unwrap();
        let competitor_cfg = cfg.clone();
        let competitor_name = adopted_name.clone();
        let competitor = std::thread::spawn(move || -> Result<Option<PathBuf>, String> {
            if checked {
                account_dir_checked(&competitor_cfg, &competitor_db, "codex", &competitor_name)
                    .map_err(|error| error.to_string())
            } else {
                Ok(account_dir(
                    &competitor_cfg,
                    &competitor_db,
                    "codex",
                    &competitor_name,
                ))
            }
        });
        competitor_entered.wait();

        migration_release.wait();
        assert!(migration.join().unwrap().unwrap());
        assert!(!legacy.exists());
        assert!(canonical.exists());
        competitor_release.wait();
        let outcome = competitor.join().unwrap();
        if checked {
            assert!(
                outcome.is_err(),
                "checked lookup used a pre-migration snapshot: {outcome:?}"
            );
        } else {
            assert_eq!(
                outcome,
                Ok(None),
                "lookup accepted a home shared with the migrated account"
            );
        }
    }

    #[test]
    fn concurrent_migration_makes_competing_lookup_refuse_the_shared_home() {
        let _state = crate::testenv::IsolatedState::new();
        run_concurrent_migration_race(false, "A");
        run_concurrent_migration_race(true, "B");
    }

    #[test]
    fn named_lookups_read_registry_once_and_skip_full_registry_checks() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        for index in 0..8 {
            db.put_account(
                "codex",
                &format!("db{index}"),
                &format!("/creds/db{index}"),
                true,
                index,
            )
            .unwrap();
        }
        cfg.accounts.push(Account {
            name: "adopted".into(),
            provider: "codex".into(),
            dir: Some("/creds/adopted".into()),
        });
        let adopted = PathBuf::from("/creds/adopted");

        test_probe::reset_metrics();
        assert_eq!(
            account_dir(&cfg, &db, "codex", "adopted"),
            Some(adopted.clone())
        );
        assert_eq!(test_probe::registry_reads(), 1);
        assert_eq!(test_probe::full_registry_checks(), 0);
        assert_eq!(test_probe::legacy_owner_scans(), 0);

        test_probe::reset_metrics();
        assert_eq!(
            account_dir_checked(&cfg, &db, "codex", "adopted").unwrap(),
            Some(adopted.clone())
        );
        assert_eq!(test_probe::registry_reads(), 1);
        assert_eq!(test_probe::full_registry_checks(), 0);
        assert_eq!(test_probe::legacy_owner_scans(), 0);

        test_probe::reset_metrics();
        assert_eq!(list_checked(&cfg, &db, "codex").unwrap().len(), 9);
        assert_eq!(test_probe::registry_reads(), 1);
        assert_eq!(test_probe::full_registry_checks(), 3);
    }

    #[test]
    fn managed_lookup_runs_legacy_owner_scan() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "Managed".into(),
            provider: "codex".into(),
            dir: None,
        });

        test_probe::reset_metrics();
        assert_eq!(
            account_dir(&cfg, &db, "codex", "Managed"),
            Some(managed_dir("codex", "Managed"))
        );
        assert_eq!(test_probe::legacy_owner_scans(), 1);
    }

    #[test]
    fn nfc_form_borrows_ascii_names() {
        let ascii = "account_name_1";
        match nfc_form(ascii) {
            std::borrow::Cow::Borrowed(form) => {
                assert_eq!(form.as_ptr(), ascii.as_ptr());
            }
            std::borrow::Cow::Owned(_) => panic!("ASCII name allocated an NFC-normalized copy"),
        }
        let decomposed = "cafe\u{301}";
        match nfc_form(decomposed) {
            std::borrow::Cow::Owned(form) => assert_eq!(form, "caf\u{e9}"),
            std::borrow::Cow::Borrowed(_) => panic!("non-ASCII name was not NFC-normalized"),
        }
    }

    #[test]
    fn adopted_dir_spelling_is_preserved_in_resolver_and_picker() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "work".into(),
            provider: "codex".into(),
            dir: Some("/creds/work ".into()),
        });

        let expected = PathBuf::from("/creds/work ");
        assert_eq!(
            account_dir(&cfg, &db, "codex", "work"),
            Some(expected.clone())
        );
        assert_eq!(list_checked(&cfg, &db, "codex").unwrap()[0].dir, expected);
    }

    #[test]
    fn checked_account_resolution_propagates_registry_read_failure() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.agents.push(agent("codex", "codex", None));
        cfg.accounts.push(Account {
            name: "work".into(),
            provider: "codex".into(),
            dir: Some("/creds/work".into()),
        });
        set_active(&db, Bind::Global, "/wt", None, "codex", "work").unwrap();
        db.conn().execute_batch("DROP TABLE accounts;").unwrap();

        assert!(launch_env_checked(&cfg, &db, "/wt", None, "codex").is_err());
        assert!(list_checked(&cfg, &db, "codex").is_err());
    }

    #[test]
    fn infer_provider_accepts_any_case_exe_suffix() {
        assert_eq!(
            infer_provider("C:\\Tools\\CODEX.EXE --x").map(|p| p.id),
            Some("codex")
        );
        assert_eq!(infer_provider("claude.Exe").map(|p| p.id), Some("claude"));
    }

    #[test]
    fn colliding_db_rows_are_refused() {
        let db = Db::open_memory().unwrap();
        let cfg = Config::default();
        db.put_account("codex", "first", "/shared/creds", true, 1)
            .unwrap();
        db.put_account("codex", "second", "/shared/creds", true, 2)
            .unwrap();

        assert_eq!(account_dir(&cfg, &db, "codex", "first"), None);
        assert_eq!(account_dir(&cfg, &db, "codex", "second"), None);
        let listed = list(&cfg, &db, "codex");
        assert!(
            !listed
                .iter()
                .any(|account| { account.name == "first" || account.name == "second" })
        );
    }

    #[test]
    fn colliding_config_and_db_accounts_are_refused() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.agents.push(agent("codex", "codex", None));
        cfg.accounts.push(Account {
            name: "cfg".into(),
            provider: "codex".into(),
            dir: Some("/shared/creds".into()),
        });
        db.put_account("codex", "dbrow", "/shared/creds", true, 1)
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO accounts (provider, name, dir, managed, created_at) \
                 VALUES ('codex', 'broken', X'FF', 1, 2)",
                [],
            )
            .unwrap();

        assert_eq!(account_dir(&cfg, &db, "codex", "cfg"), None);
        assert_eq!(account_dir(&cfg, &db, "codex", "dbrow"), None);
        let listed = list(&cfg, &db, "codex");
        assert!(
            !listed
                .iter()
                .any(|account| account.name == "cfg" || account.name == "dbrow")
        );
        set_active(&db, Bind::Global, "/wt", None, "codex", "cfg").unwrap();
        assert!(
            launch_env_checked(&cfg, &db, "/wt", None, "codex")
                .unwrap_err()
                .to_string()
                .contains("no safe, uniquely owned credential home")
        );
    }

    #[test]
    fn same_name_config_and_db_records_are_not_a_collision() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "same".into(),
            provider: "codex".into(),
            dir: Some("/shared/creds".into()),
        });
        db.put_account("codex", "same", "/shared/creds", true, 1)
            .unwrap();

        assert_eq!(
            account_dir(&cfg, &db, "codex", "same"),
            Some(PathBuf::from("/shared/creds"))
        );
        let listed = list(&cfg, &db, "codex");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "same");
    }

    #[test]
    fn symlinked_spelling_of_one_dir_is_refused() {
        let fixture = crate::testenv::symlinked_tempdir();
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "cfg".into(),
            provider: "codex".into(),
            dir: Some(fixture.real_path().to_string_lossy().into_owned()),
        });
        let link_dir = fixture.path().to_string_lossy().into_owned();
        db.put_account("codex", "dbrow", &link_dir, false, 1)
            .unwrap();

        assert_eq!(account_dir(&cfg, &db, "codex", "cfg"), None);
        assert_eq!(account_dir(&cfg, &db, "codex", "dbrow"), None);
        let listed = list(&cfg, &db, "codex");
        assert!(
            !listed
                .iter()
                .any(|account| account.name == "cfg" || account.name == "dbrow")
        );
    }

    #[test]
    fn dot_dot_spelling_of_one_dir_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let creds = temp.path().join("creds");
        std::fs::create_dir_all(creds.join("sub")).unwrap();
        let dot_dot = creds.join("sub").join("..");
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "cfg".into(),
            provider: "codex".into(),
            dir: Some(creds.to_string_lossy().into_owned()),
        });
        let dot_dot_dir = dot_dot.to_string_lossy().into_owned();
        db.put_account("codex", "dbrow", &dot_dot_dir, false, 1)
            .unwrap();

        assert_eq!(account_dir(&cfg, &db, "codex", "cfg"), None);
        assert_eq!(account_dir(&cfg, &db, "codex", "dbrow"), None);
        let listed = list(&cfg, &db, "codex");
        assert!(
            !listed
                .iter()
                .any(|account| account.name == "cfg" || account.name == "dbrow")
        );
    }

    #[test]
    fn different_existing_account_dirs_are_not_refused() {
        let temp = tempfile::tempdir().unwrap();
        let first_dir = temp.path().join("first");
        let second_dir = temp.path().join("second");
        std::fs::create_dir(&first_dir).unwrap();
        std::fs::create_dir(&second_dir).unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "first".into(),
            provider: "codex".into(),
            dir: Some(first_dir.to_string_lossy().into_owned()),
        });
        cfg.accounts.push(Account {
            name: "second".into(),
            provider: "codex".into(),
            dir: Some(second_dir.to_string_lossy().into_owned()),
        });
        let db = Db::open_memory().unwrap();

        assert_eq!(account_dir(&cfg, &db, "codex", "first"), Some(first_dir));
        assert_eq!(account_dir(&cfg, &db, "codex", "second"), Some(second_dir));
    }

    /// A live main checkout (`.git` directory) at `dir/<name>`.
    fn checkout(dir: &std::path::Path, name: &str) -> String {
        let path = dir.join(name);
        std::fs::create_dir_all(path.join(".git")).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn foo_config() -> Config {
        let mut cfg = Config::default();
        cfg.workspace
            .entry("foo".into())
            .or_default()
            .accounts
            .insert("codex".into(), "work".into());
        cfg
    }

    #[test]
    fn two_live_same_named_checkouts_refuse_the_account_instead_of_falling_back() {
        // THE-515: neither registration wins `[project.foo]`, and the global /
        // pointer accounts must not stand in for the refused block.
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_memory().unwrap();
        let a = checkout(dir.path(), "a/foo");
        let b = checkout(dir.path(), "b/foo");
        assert_eq!(db.slug_for_repo(&a, "foo").unwrap(), "foo");
        assert_eq!(db.slug_for_repo(&b, "foo").unwrap(), "foo-2");
        let cfg = foo_config();
        set_active(&db, Bind::Global, "/wt", Some("foo"), "codex", "g").unwrap();
        set_active(&db, Bind::Workspace, "/wt", Some("foo"), "codex", "wsp").unwrap();
        assert_eq!(active_name(&cfg, &db, "/wt", Some("foo"), "codex"), None);
        assert_eq!(active_name(&cfg, &db, "/wt2", Some("foo-2"), "codex"), None);
        let refusal = cfg.workspace_overlay_for_tab_slug(&db, "foo-2");
        let text = refusal.refusal().expect("refused").to_string();
        assert!(text.contains("repo_path"), "{text}");
        // An explicit per-worktree pin is the user's own choice and stays.
        set_active(&db, Bind::Worktree, "/wt", Some("foo"), "codex", "pinned").unwrap();
        assert_eq!(
            active_name(&cfg, &db, "/wt", Some("foo"), "codex").as_deref(),
            Some("pinned")
        );
    }

    #[test]
    fn stale_registry_row_does_not_lock_out_a_single_repo() {
        // A scratch clone registered first and since deleted holds `foo`; the
        // real repo got `foo-2`. It must still get its own block.
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_memory().unwrap();
        let gone = dir
            .path()
            .join("scratch/foo")
            .to_string_lossy()
            .into_owned();
        db.slug_for_repo(&gone, "foo").unwrap();
        let real = checkout(dir.path(), "code/foo");
        assert_eq!(db.slug_for_repo(&real, "foo").unwrap(), "foo-2");
        // A plain dir workspace and a linked worktree named `foo` don't count.
        let plain = dir.path().join("plain/foo");
        std::fs::create_dir_all(&plain).unwrap();
        db.slug_for_repo(&plain.to_string_lossy(), "foo").unwrap();
        let linked = dir.path().join("wt/foo");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(linked.join(".git"), "gitdir: /x\n").unwrap();
        db.slug_for_repo(&linked.to_string_lossy(), "foo").unwrap();
        let mut cfg = foo_config();
        cfg.workspace.get_mut("foo").unwrap().repo_path = Some(real);
        assert_eq!(
            active_name(&cfg, &db, "/wt", Some("foo-2"), "codex").as_deref(),
            Some("work")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_second_spelling_is_the_same_repo() {
        let dir = crate::testenv::symlinked_tempdir();
        let db = Db::open_memory().unwrap();
        let real = checkout(dir.real_path(), "foo");
        let alias = dir.path().join("foo");
        db.slug_for_repo(&alias.to_string_lossy(), "foo").unwrap();
        assert_eq!(db.slug_for_repo(&real, "foo").unwrap(), "foo-2");
        let mut cfg = foo_config();
        cfg.workspace.get_mut("foo").unwrap().repo_path = Some(real);
        // THE-3504: a symlinked spelling matches only through the identity
        // captured at config admission, so capture it as admission would.
        crate::workspace_overlay::normalize_repo_paths(
            &mut cfg.workspace,
            &crate::config::PathExpansionContext::from_home(dir.real_path().to_path_buf()),
        );
        crate::workspace_overlay::capture_repo_identities(&mut cfg.workspace);
        for slug in ["foo", "foo-2"] {
            assert_eq!(
                active_name(&cfg, &db, "/wt", Some(slug), "codex").as_deref(),
                Some("work"),
                "{slug}"
            );
        }
    }

    #[test]
    fn nameless_repository_does_not_get_the_repo_block_via_its_tab_slug() {
        let db = Db::open_memory().unwrap();
        assert_eq!(db.slug_for_repo("/src/日本語", "repo").unwrap(), "repo");
        let mut cfg = Config::default();
        cfg.workspace
            .entry("repo".into())
            .or_default()
            .accounts
            .insert("codex".into(), "work".into());
        assert_eq!(active_name(&cfg, &db, "/wt", Some("repo"), "codex"), None);
    }

    /// THE-3804: one launch scope resolves the workspace overlay (a registry
    /// read) once and reuses it for every provider, matching the per-call
    /// resolver's answers.
    #[test]
    fn active_account_scope_reads_the_overlay_once_across_providers() {
        let dir = tempfile::tempdir().unwrap();
        let repo = checkout(dir.path(), "repo");
        let db = Db::open_memory().unwrap();
        db.slug_for_repo(&repo, "repo").unwrap();
        let mut cfg = Config::default();
        let block = cfg.workspace.entry("repo".into()).or_default();
        block.repo_path = Some(repo.clone());
        block.accounts.insert("codex".into(), "work".into());
        block.accounts.insert("claude".into(), "personal".into());

        let scope = ActiveAccountScope::new(&cfg, &db, "/wt", Some("repo"));
        for (id, want) in [("codex", "work"), ("claude", "personal")] {
            assert_eq!(
                active_name_checked(&cfg, &db, "/wt", Some("repo"), id)
                    .unwrap()
                    .as_deref(),
                Some(want),
                "{id}"
            );
        }
        assert_eq!(
            scope.active_name_checked("codex").unwrap().as_deref(),
            Some("work")
        );
        // Drop the registry row: a fresh resolver no longer finds the block,
        // but the scope reuses the overlay it already resolved.
        db.del_repo_slug(&repo).unwrap();
        assert_eq!(
            active_name_checked(&cfg, &db, "/wt", Some("repo"), "claude").unwrap(),
            None
        );
        assert_eq!(
            scope.active_name_checked("claude").unwrap().as_deref(),
            Some("personal")
        );
    }

    #[test]
    fn active_name_precedence() {
        let db = Db::open_memory().unwrap();
        // The tab slug is resolved through the registry, so the scope has to
        // be a registered repository (THE-515) — its directory name is the key.
        db.slug_for_repo("/src/repo", "repo").unwrap();
        let mut cfg = Config::default();
        cfg.workspace.entry("repo".into()).or_default().repo_path = Some("/src/repo".into());
        // Nothing set anywhere.
        assert_eq!(active_name(&cfg, &db, "/wt", Some("repo"), "codex"), None);

        // Global is the weakest.
        set_active(&db, Bind::Global, "/wt", Some("repo"), "codex", "g").unwrap();
        assert_eq!(
            active_name(&cfg, &db, "/wt", Some("repo"), "codex").as_deref(),
            Some("g")
        );

        // Workspace pointer beats global.
        set_active(&db, Bind::Workspace, "/wt", Some("repo"), "codex", "wsp").unwrap();
        assert_eq!(
            active_name(&cfg, &db, "/wt", Some("repo"), "codex").as_deref(),
            Some("wsp")
        );

        // Workspace *config* beats the workspace pointer.
        cfg.workspace
            .get_mut("repo")
            .unwrap()
            .accounts
            .insert("codex".into(), "wscfg".into());
        assert_eq!(
            active_name(&cfg, &db, "/wt", Some("repo"), "codex").as_deref(),
            Some("wscfg")
        );

        // Worktree override is the strongest.
        set_active(&db, Bind::Worktree, "/wt", Some("repo"), "codex", "wt").unwrap();
        assert_eq!(
            active_name(&cfg, &db, "/wt", Some("repo"), "codex").as_deref(),
            Some("wt")
        );
        // A different worktree is unaffected by the override.
        assert_eq!(
            active_name(&cfg, &db, "/other", Some("repo"), "codex").as_deref(),
            Some("wscfg")
        );
    }

    #[test]
    fn launch_env_resolves_provider_and_var() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.agents.push(agent("claude", "claude", None));
        cfg.accounts.push(Account {
            name: "work".into(),
            provider: "claude".into(),
            dir: Some("/creds/claude-work".into()),
        });
        // No active account yet → nothing injected.
        assert!(launch_env(&cfg, &db, "/wt", None, "claude").is_none());

        set_active(&db, Bind::Global, "/wt", None, "claude", "work").unwrap();
        let (var, dir) = launch_env(&cfg, &db, "/wt", None, "claude").unwrap();
        assert_eq!(var, "CLAUDE_CONFIG_DIR");
        assert_eq!(dir, PathBuf::from("/creds/claude-work"));

        // A non-provider agent never injects.
        cfg.agents.push(agent("sh", "bash", None));
        assert!(launch_env(&cfg, &db, "/wt", None, "sh").is_none());
    }

    #[test]
    fn launch_env_checked_propagates_an_unreadable_pointer() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.agents.push(agent("claude", "claude", None));
        cfg.accounts.push(Account {
            name: "work".into(),
            provider: "claude".into(),
            dir: Some("/creds/claude-work".into()),
        });
        db.conn().execute_batch("DROP TABLE ui_state;").unwrap();
        assert!(launch_env_checked(&cfg, &db, "/wt", None, "claude").is_err());

        let db = Db::open_memory().unwrap();
        set_active(&db, Bind::Global, "/wt", None, "claude", "work").unwrap();
        let resolved = launch_env_checked(&cfg, &db, "/wt", None, "claude").unwrap();
        assert_eq!(
            resolved,
            Some((
                "CLAUDE_CONFIG_DIR".into(),
                PathBuf::from("/creds/claude-work")
            ))
        );
    }

    #[test]
    fn launch_env_checked_refuses_a_selected_shared_credential_home() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.agents.push(agent("claude", "claude", None));
        cfg.accounts.extend([
            Account {
                name: "first".into(),
                provider: "claude".into(),
                dir: Some("/creds/shared".into()),
            },
            Account {
                name: "second".into(),
                provider: "claude".into(),
                dir: Some("/creds/shared".into()),
            },
        ]);
        set_active(&db, Bind::Global, "/wt", None, "claude", "first").unwrap();

        let error = launch_env_checked(&cfg, &db, "/wt", None, "claude").unwrap_err();

        assert!(error.to_string().contains("uniquely owned credential home"));
    }

    #[test]
    fn marked_authed_checks_marker_and_unknown_provider() {
        let tmp = std::env::temp_dir().join(format!("tg-acct-mark-{}", util::now()));
        std::fs::create_dir_all(&tmp).unwrap();
        // No marker yet → not authed.
        assert!(!marked_authed("claude", &tmp));
        // Drop the provider's marker → authed.
        std::fs::write(tmp.join(".credentials.json"), b"{}").unwrap();
        assert!(marked_authed("claude", &tmp));
        // Unknown provider has no marker concept → never authed.
        assert!(!marked_authed("nope", &tmp));
        std::fs::remove_dir_all(&tmp).ok(); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn resolve_config_dir_prefers_env_then_default_and_needs_existence() {
        let base = std::env::temp_dir().join(format!("tg-acct-cfg-{}", util::now()));
        let env_dir = base.join("explicit");
        let home = base.join("home");
        std::fs::create_dir_all(&env_dir).unwrap();
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let (env_s, home_s) = (
            env_dir.to_string_lossy().into_owned(),
            home.to_string_lossy().into_owned(),
        );

        // Explicit env var (existing dir) wins over the default.
        assert_eq!(
            resolve_config_dir(Some(&env_s), Some(&home_s), ".claude"),
            Some(env_s.clone())
        );
        // No env var → falls back to <home>/<default_dir> when it exists.
        assert_eq!(
            resolve_config_dir(None, Some(&home_s), ".claude"),
            Some(format!("{home_s}/.claude"))
        );
        // Empty env var is treated as unset → default fallback.
        assert_eq!(
            resolve_config_dir(Some(""), Some(&home_s), ".claude"),
            Some(format!("{home_s}/.claude"))
        );
        // Non-existent dir → None (we carve existing dirs, never fabricate).
        assert_eq!(resolve_config_dir(None, Some(&home_s), ".codex"), None);
        assert_eq!(
            resolve_config_dir(
                Some(&base.join("missing").to_string_lossy()),
                None,
                ".claude"
            ),
            None
        );
        // No env var and no HOME → None.
        assert_eq!(resolve_config_dir(None, None, ".claude"), None);
        std::fs::remove_dir_all(&base).ok(); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn list_merges_config_and_db_with_dedup_and_auth() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();

        // A config-adopted account whose dir contains the auth marker.
        let authed_dir = std::env::temp_dir().join(format!("tg-acct-list-{}", util::now()));
        std::fs::create_dir_all(&authed_dir).unwrap();
        std::fs::write(authed_dir.join("auth.json"), b"{}").unwrap();
        cfg.accounts.push(Account {
            name: "adopted".into(),
            provider: "codex".into(),
            dir: Some(authed_dir.to_string_lossy().into_owned()),
        });
        // A config account with no dir → managed, not authed.
        cfg.accounts.push(Account {
            name: "managed".into(),
            provider: "codex".into(),
            dir: None,
        });
        // An account of a different provider must be filtered out.
        cfg.accounts.push(Account {
            name: "other".into(),
            provider: "claude".into(),
            dir: None,
        });

        // DB rows: one new, one that collides with a config name (skipped).
        db.put_account("codex", "db-only", "/var/db-creds", true, 1)
            .unwrap();
        db.put_account("codex", "adopted", "/should/be/ignored", false, 2)
            .unwrap();

        let out = list(&cfg, &db, "codex");
        let names: Vec<&str> = out.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["adopted", "managed", "db-only"]);

        let adopted = &out[0];
        assert!(!adopted.managed); // has an explicit dir
        assert!(adopted.authed); // marker present
        assert_eq!(adopted.dir, authed_dir);

        let managed = &out[1];
        assert!(managed.managed); // config dir is None
        assert!(!managed.authed);
        assert_eq!(managed.dir, managed_dir("codex", "managed"));

        let db_only = &out[2];
        assert!(db_only.managed); // DB row marked managed=true
        assert!(!db_only.authed);
        assert_eq!(db_only.dir, PathBuf::from("/var/db-creds"));
        assert_eq!(db_only.provider, "codex");

        std::fs::remove_dir_all(&authed_dir).ok(); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn resolve_dir_follows_active_selection() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.accounts.push(Account {
            name: "work".into(),
            provider: "codex".into(),
            dir: Some("/creds/codex-work".into()),
        });
        // No active selection → nothing to resolve.
        assert_eq!(resolve_dir(&cfg, &db, "/wt", None, "codex"), None);

        set_active(&db, Bind::Global, "/wt", None, "codex", "work").unwrap();
        assert_eq!(
            resolve_dir(&cfg, &db, "/wt", None, "codex"),
            Some(PathBuf::from("/creds/codex-work"))
        );
    }

    #[test]
    fn set_active_workspace_and_worktree_scopes() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.workspace.entry("repo".into()).or_default();

        // Workspace pointer with a missing slug falls back to the empty scope.
        set_active(&db, Bind::Workspace, "/wt", None, "codex", "ws-default").unwrap();
        // Worktree binding is keyed on the worktree path.
        set_active(&db, Bind::Worktree, "/wt", Some("repo"), "codex", "wt-pin").unwrap();
        assert_eq!(
            active_name(&cfg, &db, "/wt", Some("repo"), "codex").as_deref(),
            Some("wt-pin")
        );
        // The empty-slug workspace pointer is visible for that empty slug.
        assert_eq!(
            active_name(&cfg, &db, "/elsewhere", Some(""), "codex").as_deref(),
            Some("ws-default")
        );
    }

    #[test]
    fn clear_active_removes_only_the_named_pointer_and_reports_its_source() {
        let db = Db::open_memory().unwrap();
        db.slug_for_repo("/src/repo", "repo").unwrap();
        let mut cfg = Config::default();
        cfg.workspace.entry("repo".into()).or_default().repo_path = Some("/src/repo".into());
        let source =
            |db: &Db| active_source_checked(&cfg, db, "/wt", Some("repo"), "codex").unwrap();

        set_active(&db, Bind::Global, "/wt", Some("repo"), "codex", "g").unwrap();
        set_active(&db, Bind::Workspace, "/wt", Some("repo"), "codex", "work").unwrap();
        assert_eq!(source(&db), Some(("work".into(), ActiveSource::Workspace)));

        // A request naming another account clears nothing.
        assert!(!clear_active(&db, Bind::Workspace, "/wt", Some("repo"), "codex", "home").unwrap());
        assert_eq!(source(&db), Some(("work".into(), ActiveSource::Workspace)));

        // The exact account is cleared, and the broader pointer shows through.
        assert!(clear_active(&db, Bind::Workspace, "/wt", Some("repo"), "codex", "work").unwrap());
        assert_eq!(source(&db), Some(("g".into(), ActiveSource::Global)));
        // A repeat finds nothing left to clear.
        assert!(!clear_active(&db, Bind::Workspace, "/wt", Some("repo"), "codex", "work").unwrap());

        set_active(&db, Bind::Worktree, "/wt", Some("repo"), "codex", "pin").unwrap();
        assert_eq!(source(&db), Some(("pin".into(), ActiveSource::Worktree)));
    }

    #[test]
    fn active_name_checked_propagates_an_unreadable_pointer() {
        let db = Db::open_memory().unwrap();
        let cfg = Config::default();
        set_active(&db, Bind::Global, "/wt", None, "codex", "g").unwrap();
        db.conn().execute_batch("DROP TABLE ui_state").unwrap();

        assert!(active_name_checked(&cfg, &db, "/wt", None, "codex").is_err());
    }

    #[test]
    fn active_name_checked_names_workspace_and_global_read_failures() {
        let cfg = Config::default();
        let workspace_db = Db::open_memory().unwrap();
        workspace_db
            .conn()
            .execute(
                "INSERT INTO ui_state(scope, key, value) VALUES (?1, 'active', X'FF')",
                [&scope_ws("codex", "repo")],
            )
            .unwrap();
        let workspace_error =
            active_name_checked(&cfg, &workspace_db, "/wt", Some("repo"), "codex").unwrap_err();
        assert!(
            format!("{workspace_error:#}")
                .contains("read the codex account pinned to workspace repo")
        );

        let global_db = Db::open_memory().unwrap();
        global_db
            .conn()
            .execute(
                "INSERT INTO ui_state(scope, key, value) VALUES (?1, 'active', X'FF')",
                [&scope_global("codex")],
            )
            .unwrap();
        let global_error = active_name_checked(&cfg, &global_db, "/wt", None, "codex").unwrap_err();
        assert!(format!("{global_error:#}").contains("read the global codex account"));
    }

    #[test]
    fn active_name_checked_matches_active_name_on_a_readable_db() {
        let db = Db::open_memory().unwrap();
        let cfg = Config::default();
        set_active(&db, Bind::Global, "/wt", None, "codex", "g").unwrap();
        set_active(&db, Bind::Worktree, "/wt", None, "codex", "p").unwrap();

        for (worktree, expected) in [
            ("/wt", Some("p")),
            ("/other", Some("g")),
            ("/empty", Some("g")),
        ] {
            let checked = active_name_checked(&cfg, &db, worktree, None, "codex").unwrap();
            assert_eq!(checked.as_deref(), expected);
            assert_eq!(checked, active_name(&cfg, &db, worktree, None, "codex"));
        }
        let empty_db = Db::open_memory().unwrap();
        let checked = active_name_checked(&cfg, &empty_db, "/wt", None, "codex").unwrap();
        assert_eq!(checked, None);
        assert_eq!(checked, active_name(&cfg, &empty_db, "/wt", None, "codex"));
    }

    #[test]
    fn active_name_is_none_when_the_pointer_store_is_unreadable() {
        let db = Db::open_memory().unwrap();
        let cfg = Config::default();
        set_active(&db, Bind::Global, "/wt", None, "codex", "g").unwrap();
        db.conn().execute_batch("DROP TABLE ui_state").unwrap();

        assert_eq!(active_name(&cfg, &db, "/wt", None, "codex"), None);
    }

    #[test]
    fn chip_label_formats_provider_and_name() {
        let db = Db::open_memory().unwrap();
        let mut cfg = Config::default();
        cfg.agents.push(agent("codex", "codex", None));
        // No active account → no chip.
        assert_eq!(chip_label(&cfg, &db, "/wt", None, "codex"), None);

        set_active(&db, Bind::Global, "/wt", None, "codex", "work").unwrap();
        assert_eq!(
            chip_label(&cfg, &db, "/wt", None, "codex").as_deref(),
            Some("codex:work")
        );

        // A non-provider agent yields no chip.
        cfg.agents.push(agent("sh", "bash", None));
        assert_eq!(chip_label(&cfg, &db, "/wt", None, "sh"), None);
    }

    #[test]
    fn providers_projection_matches_the_pre_seam_table() {
        // Behaviour-identity: the `PROVIDERS` const this replaced held exactly
        // these two rows, in this order. The facts now come from the harness
        // seam; this pins that the projection did not change them.
        let got: Vec<(&str, &str, &str, &str, &[&str])> = providers()
            .iter()
            .map(|p| (p.id, p.home_env, p.default_dir, p.auth_marker, p.login_argv))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    "codex",
                    "CODEX_HOME",
                    ".codex",
                    "auth.json",
                    &["codex", "login"][..]
                ),
                (
                    "claude",
                    "CLAUDE_CONFIG_DIR",
                    ".claude",
                    ".credentials.json",
                    &["claude"][..]
                ),
            ]
        );
        // Non-relocatable harnesses (aider/antigravity) are not account
        // providers — the projection filtered them, as the old table did.
        assert!(provider("aider").is_none());
        assert!(provider("antigravity").is_none());
    }

    #[test]
    fn managed_dir_is_under_state_home() {
        let d = managed_dir("codex", "My Work!");
        assert!(
            d.starts_with(
                util::xdg_state_home()
                    .join("thegn")
                    .join("accounts")
                    .join("codex")
            )
        );
        // Non-canonical names keep a readable slug prefix and exact-name hash.
        assert!(
            d.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("my-work_")
        );
    }

    #[test]
    fn managed_home_claims_then_verifies() {
        let _state = crate::testenv::IsolatedState::new();
        let home = ensure_managed_home("claude", "primary").unwrap();
        let manifest = std::fs::read(home.join(OWNER_MANIFEST)).unwrap();
        assert_eq!(manifest, owner_manifest("claude", "primary"));
        assert_eq!(ensure_managed_home("claude", "primary").unwrap(), home);
        assert_ne!(
            managed_dir("claude", "primary"),
            managed_dir("claude", "different")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&home).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(home.join(OWNER_MANIFEST))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn managed_home_refuses_a_foreign_manifest() {
        let state = crate::testenv::IsolatedState::new();
        let anchor = state.state_home().join("thegn");
        std::fs::create_dir_all(&anchor).unwrap();
        let private = crate::fsperm::ensure_private_dir_beneath(
            &anchor,
            Path::new("accounts/claude/primary"),
        )
        .unwrap();
        let home = private.path().to_path_buf();
        std::fs::write(home.join(OWNER_MANIFEST), owner_manifest("claude", "other")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                home.join(OWNER_MANIFEST),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        assert!(matches!(
            ensure_managed_home("claude", "primary"),
            Err(AccountHomeError::ForeignManifest { provider, name })
                if provider == "claude" && name == "other"
        ));
    }

    #[test]
    fn managed_home_refuses_a_malformed_manifest() {
        let state = crate::testenv::IsolatedState::new();
        let anchor = state.state_home().join("thegn");
        std::fs::create_dir_all(&anchor).unwrap();
        let private =
            crate::fsperm::ensure_private_dir_beneath(&anchor, Path::new("accounts/codex/primary"))
                .unwrap();
        let home = private.path();
        std::fs::write(home.join(OWNER_MANIFEST), b"not an owner record\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                home.join(OWNER_MANIFEST),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        assert!(matches!(
            ensure_managed_home("codex", "primary"),
            Err(AccountHomeError::MalformedManifest { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn managed_home_refuses_a_permissive_owner_manifest() {
        use std::os::unix::fs::PermissionsExt;

        let _state = crate::testenv::IsolatedState::new();
        let home = ensure_managed_home("codex", "permissive-manifest").unwrap();
        std::fs::set_permissions(
            home.join(OWNER_MANIFEST),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        assert!(matches!(
            ensure_managed_home("codex", "permissive-manifest"),
            Err(AccountHomeError::UnsafePath { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn managed_home_refuses_a_symlinked_manifest() {
        use std::os::unix::fs::symlink;

        let state = crate::testenv::IsolatedState::new();
        let anchor = state.state_home().join("thegn");
        std::fs::create_dir_all(&anchor).unwrap();
        let private =
            crate::fsperm::ensure_private_dir_beneath(&anchor, Path::new("accounts/codex/primary"))
                .unwrap();
        let home = private.path();
        let outside = state.root().join("outside-manifest");
        std::fs::write(&outside, owner_manifest("codex", "primary")).unwrap();
        symlink(&outside, home.join(OWNER_MANIFEST)).unwrap();
        assert!(matches!(
            ensure_managed_home("codex", "primary"),
            Err(AccountHomeError::UnsafePath { .. })
        ));
        assert_eq!(
            std::fs::read(outside).unwrap(),
            owner_manifest("codex", "primary")
        );
    }

    #[cfg(unix)]
    #[test]
    fn managed_home_refuses_a_symlinked_provider_dir() {
        use std::os::unix::fs::symlink;

        let state = crate::testenv::IsolatedState::new();
        let account_root = state.state_home().join("thegn/accounts");
        std::fs::create_dir_all(state.state_home().join("thegn")).unwrap();
        crate::fsperm::ensure_private_dir_beneath(
            &state.state_home().join("thegn"),
            Path::new("accounts"),
        )
        .unwrap();
        let outside = state.root().join("outside-provider");
        std::fs::create_dir(&outside).unwrap();
        symlink(&outside, account_root.join("claude")).unwrap();
        assert!(matches!(
            ensure_managed_home("claude", "primary"),
            Err(AccountHomeError::UnsafePath { .. })
        ));
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn managed_home_refuses_creation_failure() {
        let state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(state.state_home().join("thegn")).unwrap();
        std::fs::write(state.state_home().join("thegn/accounts"), b"blocker").unwrap();
        assert!(matches!(
            ensure_managed_home("codex", "primary"),
            Err(AccountHomeError::UnsafePath { .. })
        ));
    }

    #[test]
    fn account_dir_refuses_a_managed_home_that_fails_verification() {
        let state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let anchor = state.state_home().join("thegn");
        std::fs::create_dir_all(&anchor).unwrap();
        let private =
            crate::fsperm::ensure_private_dir_beneath(&anchor, Path::new("accounts/codex/primary"))
                .unwrap();
        let home = private.path().to_path_buf();
        std::fs::write(
            home.join(OWNER_MANIFEST),
            owner_manifest("codex", "someone-else"),
        )
        .unwrap();
        db.put_account("codex", "primary", &home.to_string_lossy(), true, 1)
            .unwrap();
        assert_eq!(
            account_dir(&Config::default(), &db, "codex", "primary"),
            None
        );
    }

    #[cfg(unix)]
    fn full_verifications() -> usize {
        FULL_MANAGED_HOME_VERIFICATIONS.with(std::cell::Cell::get)
    }

    /// A managed `codex` account registered at its canonical home, which is
    /// already claimed so the first resolution can be cached.
    #[cfg(unix)]
    fn registered_managed_account(name: &str) -> (Db, PathBuf) {
        let db = Db::open_memory().unwrap();
        let home = ensure_managed_home("codex", name).unwrap();
        db.put_account("codex", name, &home.to_string_lossy(), true, 1)
            .unwrap();
        (db, home)
    }

    #[cfg(unix)]
    #[test]
    fn account_dir_reuses_an_unchanged_managed_home_verification() {
        let _state = crate::testenv::IsolatedState::new();
        let (db, home) = registered_managed_account("cached");
        let cfg = Config::default();

        let start = full_verifications();
        assert_eq!(
            account_dir(&cfg, &db, "codex", "cached"),
            Some(home.clone())
        );
        assert_eq!(full_verifications(), start + 1);
        // Credential writes inside the home must not invalidate the cache.
        std::fs::write(home.join("auth.json"), b"{}").unwrap();
        for _ in 0..3 {
            assert_eq!(
                account_dir(&cfg, &db, "codex", "cached"),
                Some(home.clone())
            );
        }
        assert_eq!(full_verifications(), start + 1);
    }

    #[cfg(unix)]
    #[test]
    fn cache_population_does_not_bind_a_replaced_foreign_home() {
        let state = crate::testenv::IsolatedState::new();
        let (db, home) = registered_managed_account("swap-race");
        let cfg = Config::default();
        let good = state.root().join("verified-home");
        let foreign = state.root().join("foreign-home");
        std::fs::rename(&home, &good).unwrap();
        std::fs::create_dir(&foreign).unwrap();
        crate::fsperm::restrict_dir_to_owner(&foreign).unwrap();
        std::fs::write(
            foreign.join(OWNER_MANIFEST),
            owner_manifest("codex", "someone-else"),
        )
        .unwrap();
        crate::fsperm::restrict_to_owner(&foreign.join(OWNER_MANIFEST)).unwrap();
        std::fs::rename(&foreign, &home).unwrap();

        let hook_home = home.clone();
        let hook_good = good.clone();
        let hook_foreign = foreign.clone();
        let mut swapped = false;
        MANAGED_HOME_CACHE_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |after_verification| {
                if !after_verification && !swapped {
                    std::fs::rename(&hook_home, &hook_foreign).unwrap();
                    std::fs::rename(&hook_good, &hook_home).unwrap();
                    swapped = true;
                } else if after_verification && swapped {
                    std::fs::rename(&hook_home, &hook_good).unwrap();
                    std::fs::rename(&hook_foreign, &hook_home).unwrap();
                    swapped = false;
                }
            }));
        });

        // The verifier sees the claimed home, while the canonical path is
        // restored to the foreign home before cache publication.
        assert_eq!(
            account_dir(&cfg, &db, "codex", "swap-race"),
            Some(home.clone())
        );
        MANAGED_HOME_CACHE_HOOK.with(|hook| drop(hook.borrow_mut().take()));
        assert_eq!(account_dir(&cfg, &db, "codex", "swap-race"), None);
    }

    #[cfg(unix)]
    #[test]
    fn cached_home_rechecks_read_access_to_the_state_anchor() {
        use std::os::unix::fs::PermissionsExt;

        let state = crate::testenv::IsolatedState::new();
        let (db, home) = registered_managed_account("anchor-access");
        let cfg = Config::default();
        assert_eq!(account_dir(&cfg, &db, "codex", "anchor-access"), Some(home));
        if nix::unistd::geteuid().as_raw() == 0 {
            return;
        }

        let anchor = state.state_home().join("thegn");
        std::fs::set_permissions(&anchor, std::fs::Permissions::from_mode(0o100)).unwrap();
        let refused = account_dir(&cfg, &db, "codex", "anchor-access");
        std::fs::set_permissions(&anchor, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(refused, None);
    }

    #[cfg(unix)]
    #[test]
    fn cached_managed_home_is_reverified_after_a_manifest_rewrite_or_chmod() {
        use std::os::unix::fs::PermissionsExt;

        let _state = crate::testenv::IsolatedState::new();
        let (db, home) = registered_managed_account("rewritten");
        let cfg = Config::default();
        let manifest = home.join(OWNER_MANIFEST);
        assert_eq!(
            account_dir(&cfg, &db, "codex", "rewritten"),
            Some(home.clone())
        );

        let start = full_verifications();
        std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(account_dir(&cfg, &db, "codex", "rewritten"), None);
        assert_eq!(full_verifications(), start + 1);

        std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            account_dir(&cfg, &db, "codex", "rewritten"),
            Some(home.clone())
        );
        std::fs::write(&manifest, owner_manifest("codex", "someone-else")).unwrap();
        assert_eq!(account_dir(&cfg, &db, "codex", "rewritten"), None);
        assert_eq!(full_verifications(), start + 3);
    }

    #[cfg(unix)]
    #[test]
    fn cached_managed_home_is_reverified_after_the_home_is_replaced() {
        let state = crate::testenv::IsolatedState::new();
        let (db, home) = registered_managed_account("replaced");
        let cfg = Config::default();
        assert_eq!(
            account_dir(&cfg, &db, "codex", "replaced"),
            Some(home.clone())
        );

        let start = full_verifications();
        std::fs::rename(&home, state.root().join("moved-aside")).unwrap();
        std::fs::create_dir(&home).unwrap();
        crate::fsperm::restrict_dir_to_owner(&home).unwrap();
        std::fs::write(home.join(OWNER_MANIFEST), owner_manifest("codex", "other")).unwrap();
        crate::fsperm::restrict_to_owner(&home.join(OWNER_MANIFEST)).unwrap();
        assert_eq!(account_dir(&cfg, &db, "codex", "replaced"), None);
        assert_eq!(full_verifications(), start + 1);
    }

    #[cfg(unix)]
    #[test]
    fn cached_managed_home_is_reverified_after_the_provider_dir_becomes_a_symlink() {
        let state = crate::testenv::IsolatedState::new();
        let (db, home) = registered_managed_account("swapped");
        let cfg = Config::default();
        assert_eq!(
            account_dir(&cfg, &db, "codex", "swapped"),
            Some(home.clone())
        );

        // The same home stays reachable by path, but only through a symlink
        // that the full component walk refuses.
        let provider_dir = managed_root().join("codex");
        let outside = state.root().join("outside-provider");
        std::fs::rename(&provider_dir, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &provider_dir).unwrap();
        let start = full_verifications();
        assert_eq!(account_dir(&cfg, &db, "codex", "swapped"), None);
        assert_eq!(full_verifications(), start + 1);
    }

    #[cfg(unix)]
    #[test]
    fn cached_managed_home_still_refuses_a_legacy_slug_home_that_appears() {
        let _state = crate::testenv::IsolatedState::new();
        let (db, home) = registered_managed_account("Work");
        let cfg = Config::default();
        assert_eq!(account_dir(&cfg, &db, "codex", "Work"), Some(home.clone()));
        assert_eq!(account_dir(&cfg, &db, "codex", "Work"), Some(home.clone()));

        let legacy = managed_root().join("codex").join("work");
        std::fs::create_dir(&legacy).unwrap();
        crate::fsperm::restrict_dir_to_owner(&legacy).unwrap();
        let start = full_verifications();
        assert_eq!(account_dir(&cfg, &db, "codex", "Work"), None);
        assert_eq!(full_verifications(), start + 1);
        assert!(legacy.is_dir());
    }

    #[test]
    fn unknown_provider_is_refused_before_any_effect() {
        let state = crate::testenv::IsolatedState::new();
        assert!(matches!(
            ensure_managed_home("../../outside", "primary"),
            Err(AccountHomeError::UnknownProvider { provider }) if provider == "../../outside"
        ));
        assert!(!state.state_home().join("thegn").exists());
    }

    #[test]
    fn managed_row_pointing_elsewhere_is_refused() {
        let state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let stored = state.root().join("edited-managed-home");
        std::fs::create_dir(&stored).unwrap();
        crate::fsperm::restrict_dir_to_owner(&stored).unwrap();
        db.put_account("codex", "primary", &stored.to_string_lossy(), true, 1)
            .unwrap();

        assert_eq!(
            account_dir(&Config::default(), &db, "codex", "primary"),
            None
        );
        assert!(stored.is_dir());
        assert!(!managed_dir("codex", "primary").exists());
    }

    #[test]
    fn managed_row_with_a_legacy_slug_path_is_migrated_and_persisted() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let stored = managed_root().join("codex").join("work");
        std::fs::create_dir_all(&stored).unwrap();
        crate::fsperm::restrict_dir_to_owner(&stored).unwrap();
        db.put_account("codex", "Work", &stored.to_string_lossy(), true, 1)
            .unwrap();

        let canonical = managed_dir("codex", "Work");
        assert_eq!(
            account_dir(&Config::default(), &db, "codex", "Work"),
            Some(canonical.clone())
        );
        assert!(!stored.exists());
        assert_eq!(
            db.account_dir("codex", "Work").unwrap().as_deref(),
            Some(canonical.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn managed_row_check_reports_both_paths() {
        let _state = crate::testenv::IsolatedState::new();
        let stored = Path::new("/elsewhere");

        assert!(matches!(
            managed_home_check("codex", "primary", stored),
            Err(AccountHomeError::RelocatedManagedHome { stored: actual, expected })
                if actual == stored && expected == managed_dir("codex", "primary")
        ));
    }

    #[test]
    fn managed_row_adopted_dir_still_resolves() {
        let state = crate::testenv::IsolatedState::new();
        let db = Db::open_memory().unwrap();
        let adopted = state.root().join("adopted-home");
        std::fs::create_dir(&adopted).unwrap();
        db.put_account("codex", "primary", &adopted.to_string_lossy(), false, 1)
            .unwrap();

        assert_eq!(
            account_dir(&Config::default(), &db, "codex", "primary"),
            Some(adopted)
        );
    }

    #[test]
    fn discard_created_home_removes_only_a_manifest_only_home() {
        let _state = crate::testenv::IsolatedState::new();
        let (home, identity) = create_managed_home_with_identity("codex", "discard").unwrap();
        assert!(discard_created_home("codex", "discard", &identity).unwrap());
        assert!(!home.exists());
        assert!(!discard_created_home("codex", "discard", &identity).unwrap());

        let (used, used_identity) =
            create_managed_home_with_identity("codex", "logged-in").unwrap();
        std::fs::write(used.join("auth.json"), b"credentials").unwrap();
        assert!(!discard_created_home("codex", "logged-in", &used_identity).unwrap());
        assert_eq!(
            std::fs::read(used.join("auth.json")).unwrap(),
            b"credentials"
        );
        assert!(used.join(OWNER_MANIFEST).is_file());

        let (foreign, foreign_identity) =
            create_managed_home_with_identity("codex", "foreign").unwrap();
        std::fs::write(
            foreign.join(OWNER_MANIFEST),
            owner_manifest("codex", "other"),
        )
        .unwrap();
        assert!(!discard_created_home("codex", "foreign", &foreign_identity).unwrap());
        assert!(foreign.is_dir());
    }

    #[test]
    fn discard_created_home_preserves_same_name_replacement() {
        let state = crate::testenv::IsolatedState::new();
        let (original, identity) = create_managed_home_with_identity("codex", "swap").unwrap();
        let aside = state.root().join("original-home-aside");
        std::fs::rename(&original, &aside).unwrap();
        let (replacement, replacement_identity) =
            create_managed_home_with_identity("codex", "swap").unwrap();

        assert_ne!(identity, replacement_identity);
        assert!(!discard_created_home("codex", "swap", &identity).unwrap());
        assert!(replacement.is_dir());
        assert_eq!(
            std::fs::read(replacement.join(OWNER_MANIFEST)).unwrap(),
            owner_manifest("codex", "swap")
        );
        assert!(aside.is_dir());
    }

    #[test]
    fn failed_home_removal_restores_its_owner_marker() {
        let state = crate::testenv::IsolatedState::new();
        let (home_path, identity) =
            create_managed_home_with_identity("codex", "restore-marker").unwrap();
        let anchor = state.state_home().join("thegn");
        let parent =
            crate::fsperm::ensure_private_dir_beneath(&anchor, Path::new("accounts/codex"))
                .unwrap();
        let home = parent
            .open_child_nofollow(&home_component("restore-marker"))
            .unwrap()
            .unwrap();
        assert_eq!(home.identity_handle().unwrap(), identity);

        home.remove_file(OWNER_MANIFEST).unwrap();
        std::fs::write(home_path.join("new-entry"), b"kept").unwrap();
        restore_owner_manifest(&home, "codex", "restore-marker", &identity).unwrap();

        assert!(home.entry_exists_nofollow(OWNER_MANIFEST).unwrap());
        assert_eq!(std::fs::read(home_path.join("new-entry")).unwrap(), b"kept");
    }

    #[test]
    fn create_managed_home_refuses_an_existing_home() {
        let _state = crate::testenv::IsolatedState::new();
        let existing = ensure_managed_home("claude", "acct1").unwrap();

        assert!(matches!(
            create_managed_home("claude", "acct1"),
            Err(AccountHomeError::HomeExists { path }) if path == managed_dir("claude", "acct1")
        ));
        assert_eq!(existing, managed_dir("claude", "acct1"));
    }

    #[test]
    fn create_managed_home_refuses_a_leftover_manifestless_dir() {
        let state = crate::testenv::IsolatedState::new();
        let home = managed_dir("codex", "acct3");
        std::fs::create_dir_all(&home).unwrap();
        let auth = home.join("auth.json");
        std::fs::write(&auth, b"forgotten login").unwrap();

        assert!(matches!(
            create_managed_home("codex", "acct3"),
            Err(AccountHomeError::HomeExists { path }) if path == home
        ));
        assert_eq!(std::fs::read(auth).unwrap(), b"forgotten login");

        let accounts = state.state_home().join("thegn/accounts");
        std::fs::create_dir_all(&accounts).unwrap();
        let blocked_provider = accounts.join("claude");
        std::fs::write(&blocked_provider, b"not a directory").unwrap();
        assert!(matches!(
            create_managed_home("claude", "acct1"),
            Err(AccountHomeError::UnsafePath { path, .. }) if path == managed_dir("claude", "acct1")
        ));
    }

    #[test]
    fn create_managed_home_creates_a_fresh_owned_home() {
        let _state = crate::testenv::IsolatedState::new();

        let home = create_managed_home("codex", "acct2").unwrap();

        assert_eq!(home, managed_dir("codex", "acct2"));
        assert_eq!(
            std::fs::read(home.join(OWNER_MANIFEST)).unwrap(),
            owner_manifest("codex", "acct2")
        );
        assert!(matches!(
            create_managed_home("unknown", "acct1"),
            Err(AccountHomeError::UnknownProvider { provider }) if provider == "unknown"
        ));
    }

    #[test]
    fn create_managed_home_exactly_one_concurrent_creator_wins() {
        use std::sync::{Arc, Barrier};

        let _state = crate::testenv::IsolatedState::new();
        for round in 0..20 {
            let name = format!("race{round}");
            let barrier = Arc::new(Barrier::new(8));
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let barrier = Arc::clone(&barrier);
                    let name = name.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        create_managed_home("codex", &name)
                    })
                })
                .collect();
            let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let wins: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
            assert_eq!(wins.len(), 1, "round {round}: {results:?}");
            for result in &results {
                assert!(
                    matches!(result, Ok(_) | Err(AccountHomeError::HomeExists { .. })),
                    "round {round}: {result:?}"
                );
            }
            assert_eq!(
                std::fs::read(wins[0].join(OWNER_MANIFEST)).unwrap(),
                owner_manifest("codex", &name)
            );
        }
    }

    #[test]
    fn create_managed_home_refuses_a_dangling_symlink_leaf() {
        let _state = crate::testenv::IsolatedState::new();
        std::fs::create_dir_all(managed_root().join("codex")).unwrap();
        let target = Path::new("/nonexistent-thegn-target");
        if crate::fsperm::create_symlink(target, &managed_dir("codex", "acct8"), false).is_err() {
            return;
        }

        assert!(matches!(
            create_managed_home("codex", "acct8"),
            Err(AccountHomeError::HomeExists { .. })
        ));
        assert!(!target.exists());
    }

    #[test]
    fn create_managed_home_refuses_a_symlinked_parent_component() {
        let state = crate::testenv::IsolatedState::new();
        let anchor = state.state_home().join("thegn");
        std::fs::create_dir_all(&anchor).unwrap();
        let outside = state.root().join("outside-accounts");
        std::fs::create_dir(&outside).unwrap();
        let accounts = anchor.join("accounts");
        if crate::fsperm::create_symlink(&outside, &accounts, true).is_err() {
            return;
        }

        assert!(matches!(
            create_managed_home("codex", "symlink-parent"),
            Err(AccountHomeError::UnsafePath { .. })
        ));
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        assert!(!managed_dir("codex", "symlink-parent").exists());
    }

    #[test]
    fn create_managed_home_tolerates_a_permissive_parent_mode() {
        let state = crate::testenv::IsolatedState::new();
        let anchor = state.state_home().join("thegn");
        std::fs::create_dir_all(&anchor).unwrap();
        if crate::fsperm::set_mode_for_test(&anchor, 0o777).is_err() {
            return;
        }

        let home = create_managed_home("codex", "permissive-parent").unwrap();

        assert_eq!(
            std::fs::read(home.join(OWNER_MANIFEST)).unwrap(),
            owner_manifest("codex", "permissive-parent")
        );
    }

    #[test]
    fn create_managed_home_manifest_failure_rolls_back_and_can_retry() {
        let _state = crate::testenv::IsolatedState::new();
        let home = managed_dir("codex", "manifest-failure");
        let result = crate::fsperm::with_private_write_fault(
            crate::fsperm::PrivateWriteFault::Write,
            || create_managed_home("codex", "manifest-failure"),
        );

        match result {
            Err(AccountHomeError::UnsafePath { error, .. }) => {
                assert!(
                    error.contains("managed account home rolled back"),
                    "{error}"
                );
                assert!(error.contains("injected fault"), "{error}");
            }
            other => panic!("manifest write should fail: {other:?}"),
        }
        assert!(!home.exists());
        assert!(create_managed_home("codex", "manifest-failure").is_ok());
    }

    #[test]
    fn created_home_error_preserves_original_and_rollback_errors() {
        let state = crate::testenv::IsolatedState::new();
        let anchor = state.state_home().join("thegn");
        std::fs::create_dir_all(&anchor).unwrap();
        let parent =
            crate::fsperm::ensure_private_dir_beneath(&anchor, Path::new("accounts/codex"))
                .unwrap();
        let private =
            crate::fsperm::ensure_private_dir_beneath(parent.path(), Path::new("rollback-failure"))
                .unwrap();
        std::fs::write(private.path().join("user-entry"), b"keep").unwrap();

        let AccountHomeError::UnsafePath { error, .. } = created_home_error(
            private.path(),
            &parent,
            "rollback-failure",
            Some(&private),
            AccountHomeError::UnsafePath {
                path: private.path().to_path_buf(),
                error: "original manifest error".into(),
            },
        ) else {
            panic!("created_home_error should return UnsafePath");
        };
        assert!(error.contains("original manifest error"), "{error}");
        assert!(error.contains("home rollback failed"), "{error}");
    }

    #[test]
    fn created_home_error_without_a_private_handle_preserves_unverified_child() {
        let state = crate::testenv::IsolatedState::new();
        let anchor = state.state_home().join("thegn");
        std::fs::create_dir_all(&anchor).unwrap();
        let parent =
            crate::fsperm::ensure_private_dir_beneath(&anchor, Path::new("accounts/codex"))
                .unwrap();
        let home = parent.path().join("no-private-handle");
        std::fs::create_dir_all(&home).unwrap();
        let unrelated = parent.path().join("unrelated-entry");
        std::fs::write(&unrelated, b"keep this content").unwrap();

        let result = created_home_error(
            &home,
            &parent,
            "no-private-handle",
            None,
            AccountHomeError::UnsafePath {
                path: home.clone(),
                error: "could not verify home".into(),
            },
        );

        let AccountHomeError::UnsafePath { error, .. } = result else {
            panic!("created_home_error should return UnsafePath");
        };
        assert!(error.contains("could not verify home"), "{error}");
        assert!(error.contains("home rollback failed"), "{error}");
        assert!(home.is_dir());
        assert_eq!(std::fs::read(unrelated).unwrap(), b"keep this content");
    }

    #[test]
    fn created_home_rollback_uses_held_parent_after_path_replacement() {
        let state = crate::testenv::IsolatedState::new();
        let anchor = state.state_home().join("thegn");
        std::fs::create_dir_all(&anchor).unwrap();
        let parent =
            crate::fsperm::ensure_private_dir_beneath(&anchor, Path::new("accounts/codex"))
                .unwrap();
        let parent_path = parent.path().to_path_buf();
        let moved_parent = anchor.join("accounts/codex-held");
        std::fs::rename(&parent_path, &moved_parent).unwrap();
        let replacement_parent =
            crate::fsperm::ensure_private_dir_beneath(&anchor, Path::new("accounts/codex"))
                .unwrap();
        let component = "renamed-parent-home";
        let replacement = replacement_parent
            .create_private_child_dir_exclusive(component)
            .unwrap();
        std::fs::write(replacement.path().join("keep"), b"replacement content").unwrap();
        let private = parent
            .create_private_child_dir_exclusive(component)
            .unwrap();
        let neighbor = moved_parent.join("neighbor");
        std::fs::write(&neighbor, b"neighbor content").unwrap();

        let result = created_home_error(
            private.path(),
            &parent,
            component,
            Some(&private),
            AccountHomeError::UnsafePath {
                path: private.path().to_path_buf(),
                error: "original manifest error".into(),
            },
        );

        let AccountHomeError::UnsafePath { error, .. } = result else {
            panic!("created_home_error should return UnsafePath");
        };
        assert!(error.contains("original manifest error"), "{error}");
        assert!(
            error.contains("managed account home rolled back"),
            "{error}"
        );
        assert!(!moved_parent.join(component).exists());
        assert_eq!(std::fs::read(neighbor).unwrap(), b"neighbor content");
        assert_eq!(
            std::fs::read(replacement.path().join("keep")).unwrap(),
            b"replacement content"
        );
    }

    #[test]
    fn created_home_rollback_refuses_replacement_child_identity() {
        let state = crate::testenv::IsolatedState::new();
        let anchor = state.state_home().join("thegn");
        std::fs::create_dir_all(&anchor).unwrap();
        let parent =
            crate::fsperm::ensure_private_dir_beneath(&anchor, Path::new("accounts/codex"))
                .unwrap();
        let component = "replacement-home";
        let private = parent
            .create_private_child_dir_exclusive(component)
            .unwrap();
        let moved_home = parent.path().join("claimed-home");
        std::fs::rename(private.path(), &moved_home).unwrap();
        let replacement = parent
            .create_private_child_dir_exclusive(component)
            .unwrap();
        std::fs::write(replacement.path().join("keep"), b"replacement content").unwrap();

        let result = created_home_error(
            private.path(),
            &parent,
            component,
            Some(&private),
            AccountHomeError::UnsafePath {
                path: private.path().to_path_buf(),
                error: "original manifest error".into(),
            },
        );

        let AccountHomeError::UnsafePath { error, .. } = result else {
            panic!("created_home_error should return UnsafePath");
        };
        assert!(error.contains("original manifest error"), "{error}");
        assert!(error.contains("home rollback failed"), "{error}");
        assert!(moved_home.is_dir());
        assert_eq!(
            std::fs::read(replacement.path().join("keep")).unwrap(),
            b"replacement content"
        );
    }

    #[test]
    fn create_managed_home_concurrent_creator_with_failure_leaves_a_recoverable_name() {
        use std::sync::{Arc, Barrier};

        let _state = crate::testenv::IsolatedState::new();
        let barrier = Arc::new(Barrier::new(2));
        let failing_barrier = Arc::clone(&barrier);
        let failing = std::thread::spawn(move || {
            failing_barrier.wait();
            crate::fsperm::with_private_write_fault(crate::fsperm::PrivateWriteFault::Write, || {
                create_managed_home("codex", "concurrent-failure")
            })
        });
        let other_barrier = Arc::clone(&barrier);
        let other = std::thread::spawn(move || {
            other_barrier.wait();
            create_managed_home("codex", "concurrent-failure")
        });
        let failing = failing.join().unwrap();
        let other = other.join().unwrap();
        assert!(
            matches!(
                &failing,
                Err(AccountHomeError::HomeExists { .. }) | Err(AccountHomeError::UnsafePath { .. })
            ),
            "failing creator: {failing:?}"
        );
        assert!(
            matches!(&other, Ok(_) | Err(AccountHomeError::HomeExists { .. })),
            "other creator: {other:?}"
        );
        if let Err(AccountHomeError::UnsafePath { error, .. }) = &failing {
            assert!(
                error.contains("managed account home rolled back"),
                "{error}"
            );
        }

        let home = managed_dir("codex", "concurrent-failure");
        if !home.exists() {
            create_managed_home("codex", "concurrent-failure").unwrap();
        }
        assert_eq!(
            std::fs::read(home.join(OWNER_MANIFEST)).unwrap(),
            owner_manifest("codex", "concurrent-failure")
        );
    }
}
