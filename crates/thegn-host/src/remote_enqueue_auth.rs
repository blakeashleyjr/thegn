//! Lifecycle for the route-to-host merge credential owned by a provisioned
//! provider sandbox. Plaintext exists only long enough to cross the provider's
//! secret exec environment and is never persisted on the host.

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use thegn_core::config::{Config, EnvProviderConfig, MergeRemoteMode, ServeExposure};
use thegn_core::control::{RouteToHostTokenBinding, Scope, ScopeSet, TokenKind};
use thegn_core::db::Db;
use thegn_core::remote::SshTarget;
use thegn_core::store::{ControlStore, DaemonRow, RouteCredentialRotation, RouteCredentialState};
use thegn_svc::provider::Provider;

const LEGACY_CREDENTIAL_PATH: &str = ".config/thegn/route-to-host.env";
const CREDENTIAL_DIR: &str = ".config/thegn/route-to-host";
const TOKEN_LIFETIME_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const CREDENTIAL_READ_CAP: usize = 4096;
const CREDENTIAL_LINE_MAX: usize = 2048;
/// Keep a reused token usable for at least a week of its 30-day life.
const MIN_REMAINING_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const SSH_CREDENTIAL_TIMEOUT: Duration = Duration::from_secs(60);

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| thegn_core::time_policy::saturating_i64(duration.as_millis()))
        .unwrap_or(0)
}

fn provider_owner_label(provider: &EnvProviderConfig, sandbox_id: &str) -> String {
    // Provider ids are not globally unique. Include the non-secret account
    // reference identity so equal sandbox ids in two providers/accounts cannot
    // rotate or revoke each other's return credential.
    let identity = (
        provider.provider.trim(),
        crate::provider_factory::managed_key_account(provider),
        sandbox_id,
    );
    serde_json::to_string(&identity).expect("route credential owner tuple serializes")
}

fn ssh_owner_label(target: &SshTarget, worktree: &str) -> String {
    // The host string includes the SSH account (`user@host`). Hash the rest of
    // the connection identity before putting it in the pairing label: identity
    // paths and advanced args are host-local routing metadata and do not belong
    // in audit/config surfaces, even though the credential itself is never in
    // this tuple. The worktree is included here as well as in the authorization
    // binding so two worktrees sharing one SSH account cannot rotate each other.
    let connection = serde_json::to_vec(target).expect("ssh route owner serializes");
    let digest = thegn_core::util::hex_lower(Sha256::digest(connection));
    serde_json::to_string(&(
        "ssh",
        target.host.trim(),
        target.port,
        digest,
        canonical_worktree_identity(worktree),
    ))
    .expect("ssh route owner tuple serializes")
}

/// Bind local worktree aliases to the same credential name, while making a
/// delete/recreate at the same path a new identity on filesystems with inode
/// identities. Remote-only paths retain their exact spelling; remote
/// canonicalization must be supplied by the remote operation.
fn canonical_worktree_identity(worktree: &str) -> String {
    let path = std::path::Path::new(worktree);
    let Ok(canonical) = std::fs::canonicalize(path) else {
        return worktree.to_string();
    };
    let generation = thegn_core::util::file_identity(&canonical).unwrap_or_default();
    format!("{}\0{generation}", canonical.to_string_lossy())
}

pub(crate) fn credential_path(worktree: &str) -> String {
    // An unmanaged SSH account can host many thegn worktrees in one $HOME.
    // One global file would make the last launch steal every other worktree's
    // credential, so use a stable opaque per-worktree name.
    let identity = canonical_worktree_identity(worktree);
    let digest = thegn_core::util::hex_lower(Sha256::digest(identity.as_bytes()));
    format!("{CREDENTIAL_DIR}/{digest}.env")
}

fn credential_lock_keys(owner: Option<&str>, worktree: Option<&str>) -> Vec<String> {
    let mut keys = Vec::with_capacity(2);
    if let Some(owner) = owner {
        keys.push(format!("owner:{owner}"));
    }
    if let Some(worktree) = worktree {
        keys.push(format!("worktree:{worktree}"));
    }
    keys.sort_unstable();
    keys.dedup();
    keys
}

fn credential_locks(owner: Option<&str>, worktree: Option<&str>) -> Result<Vec<std::fs::File>> {
    credential_locks_at(&thegn_core::util::thegn_dir(), owner, worktree)
}

fn credential_locks_at(
    root: &std::path::Path,
    owner: Option<&str>,
    worktree: Option<&str>,
) -> Result<Vec<std::fs::File>> {
    thegn_core::fsperm::ensure_private_dir(root)
        .context("initialize private route-credential lock anchor")?;
    let dir = thegn_core::fsperm::ensure_private_dir_beneath(
        root,
        std::path::Path::new("run/route-credential-locks"),
    )
    .context("open private SSH route-credential lock directory")?;
    let names: Vec<String> = credential_lock_keys(owner, worktree)
        .into_iter()
        .map(|stable_key| {
            let digest = thegn_core::util::hex_lower(Sha256::digest(stable_key.as_bytes()));
            format!("{digest}.lock")
        })
        .collect();
    let held = names
        .iter()
        .map(|name| acquire_credential_lock(&dir, name))
        .collect::<Result<Vec<_>>>()?;
    // Retention is bounded by sweeping idle lock inodes once this operation is
    // serialized. A sweep failure never fails the lifecycle operation itself.
    if let Err(error) = sweep_idle_credential_locks(&dir, &names, CREDENTIAL_LOCK_SWEEP_BUDGET) {
        tracing::debug!(target: "thegn::route_credential", error = %format!("{error:#}"), "route-credential lock sweep skipped");
    }
    Ok(held)
}

/// Retries when a concurrent sweep unlinks the inode between open and lock.
const CREDENTIAL_LOCK_ATTEMPTS: usize = 4;
/// Upper bound on idle lock files examined per acquisition.
const CREDENTIAL_LOCK_SWEEP_BUDGET: usize = 64;

/// Open, validate and exclusively lock one lifecycle lock. The lock is only
/// granted when, after `flock`, the directory entry still names the locked
/// inode: a sweeper unlinks idle locks while holding them, so a waiter that
/// opened the old inode must reopen instead of serializing on an orphan.
fn acquire_credential_lock(
    dir: &thegn_core::fsperm::PrivateDir,
    name: &str,
) -> Result<std::fs::File> {
    for _ in 0..CREDENTIAL_LOCK_ATTEMPTS {
        let file = dir
            .open_or_create_regular_nofollow(name)
            .context("open route-credential lifecycle lock")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let mut metadata = file.metadata().context("inspect route-credential lock")?;
            anyhow::ensure!(
                metadata.is_file() && metadata.uid() == nix::unistd::geteuid().as_raw(),
                "route-credential lock is not an owner-owned regular file"
            );
            // A second name for the inode is a pre-created alias: sweeping
            // or replacing it would not release the other name.
            anyhow::ensure!(
                metadata.nlink() == 1,
                "route-credential lock has multiple hardlinks"
            );
            // The prior implementation created lock files under the
            // process umask, so eligible locks may be 0644. Tighten the
            // already-open inode in place; never replace it while another
            // process may still hold its advisory lock.
            if metadata.permissions().mode() & 0o077 != 0 {
                file.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .context("restrict legacy route-credential lock")?;
                metadata = file.metadata().context("recheck route-credential lock")?;
            }
            anyhow::ensure!(
                metadata.permissions().mode() & 0o077 == 0,
                "route-credential lock is not owner-only"
            );
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
                "another process is updating this route credential owner/worktree; retry"
            ),
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error).context("lock route-credential lifecycle");
            }
        }
        if lock_entry_names_inode(dir, name, &file)? {
            return Ok(file);
        }
    }
    anyhow::bail!("route-credential lifecycle lock was replaced repeatedly while acquiring; retry")
}

/// True when `name` in `dir` (not following links) is the same inode as the
/// already-open `file`. Platforms without inode identity never sweep, so the
/// entry cannot have been replaced by this protocol there.
#[cfg(unix)]
fn lock_entry_names_inode(
    dir: &thegn_core::fsperm::PrivateDir,
    name: &str,
    file: &std::fs::File,
) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let held = file
        .metadata()
        .context("inspect held route-credential lock")?;
    let Some(named) = dir
        .metadata_nofollow(name)
        .context("recheck route-credential lock entry")?
    else {
        return Ok(false);
    };
    Ok(named.is_file()
        && named.dev() == held.dev()
        && named.ino() == held.ino()
        && held.nlink() == 1)
}

#[cfg(not(unix))]
fn lock_entry_names_inode(
    _dir: &thegn_core::fsperm::PrivateDir,
    _name: &str,
    _file: &std::fs::File,
) -> Result<bool> {
    Ok(true)
}

/// Remove at most `budget` idle lock files other than `keep`. An entry is
/// removed only while this process holds its `flock` and the entry still names
/// that inode, so a live owner's lock is never removed or replaced, and a waiter
/// that opened it before removal reopens (see `acquire_credential_lock`).
/// Returns the number of entries removed.
#[cfg(unix)]
fn sweep_idle_credential_locks(
    dir: &thegn_core::fsperm::PrivateDir,
    keep: &[String],
    budget: usize,
) -> Result<usize> {
    let mut removed = 0;
    let entries = std::fs::read_dir(dir.path()).context("list route-credential locks")?;
    for entry in entries.take(budget) {
        let Ok(entry) = entry else { continue };
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !is_credential_lock_name(&name) || keep.contains(&name) {
            continue;
        }
        // Read-only, no-follow, regular-file-only open: never creates.
        let Ok(file) = dir.open_regular_nofollow(&name) else {
            continue;
        };
        if file.try_lock().is_err() {
            continue;
        }
        if lock_entry_names_inode(dir, &name, &file)? && dir.remove_file(&name)? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Windows refuses to unlink an open, locked file; retention there is left to
/// the existing per-identity reuse.
#[cfg(not(unix))]
fn sweep_idle_credential_locks(
    _dir: &thegn_core::fsperm::PrivateDir,
    _keep: &[String],
    _budget: usize,
) -> Result<usize> {
    Ok(0)
}

fn is_credential_lock_name(name: &str) -> bool {
    name.strip_suffix(".lock").is_some_and(|stem| {
        stem.len() == 64
            && stem
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn binding_matches_owner(row_label: &str, owner: &str) -> bool {
    matches!(
        RouteToHostTokenBinding::parse_label(row_label),
        Some(Ok(binding)) if binding.owner == owner
    )
}

fn revoke_owner_label(
    store: &dyn ControlStore,
    owner: &str,
    legacy_label: Option<&str>,
    except_pairing_id: Option<&str>,
    at_ms: i64,
) -> Result<usize> {
    let ids: Vec<String> = store
        .pairings()?
        .into_iter()
        .filter(|row| {
            row.kind == "token"
                && row.revoked_at.is_none()
                && except_pairing_id != Some(row.pairing_id.as_str())
                && (legacy_label.is_some_and(|label| row.label == label)
                    || binding_matches_owner(&row.label, owner))
        })
        .map(|row| row.pairing_id)
        .collect();
    for id in &ids {
        store.revoke_pairing(id, at_ms)?;
    }
    Ok(ids.len())
}

/// Revoke every current route grant for exactly one host-canonical worktree,
/// independent of the mutable provider account or SSH connection settings in
/// its owner label. The worktree binding is the immutable authorization
/// boundary enforced by the server, so this retires an old owner after config
/// changes without touching any neighboring worktree.
fn revoke_worktree_grants(
    store: &dyn ControlStore,
    worktree: &str,
    except_pairing_id: Option<&str>,
    at_ms: i64,
) -> Result<usize> {
    let ids: Vec<String> = store
        .pairings()?
        .into_iter()
        .filter(|row| {
            row.kind == "token"
                && row.revoked_at.is_none()
                && except_pairing_id != Some(row.pairing_id.as_str())
                && matches!(
                    RouteToHostTokenBinding::parse_label(&row.label),
                    Some(Ok(binding)) if binding.worktree == worktree
                )
        })
        .map(|row| row.pairing_id)
        .collect();
    for id in &ids {
        store.revoke_pairing(id, at_ms)?;
    }
    Ok(ids.len())
}

fn retire_other_grants(
    store: &dyn ControlStore,
    worktree: &str,
    owner: &str,
    legacy_label: Option<&str>,
    except_pairing_id: &str,
    at_ms: i64,
) -> Result<usize> {
    let mut retired = revoke_worktree_grants(store, worktree, Some(except_pairing_id), at_ms)?;
    retired += revoke_owner_label(store, owner, legacy_label, Some(except_pairing_id), at_ms)?;
    Ok(retired)
}

fn revoke_owner(
    store: &dyn ControlStore,
    provider: &EnvProviderConfig,
    sandbox_id: &str,
    at_ms: i64,
) -> Result<usize> {
    let owner = provider_owner_label(provider, sandbox_id);
    // The exact label comparison retires credentials minted before worktree
    // binding existed; parsed labels cover current credentials.
    let legacy = format!("route-to-host:{owner}");
    revoke_owner_label(store, &owner, Some(&legacy), None, at_ms)
}

fn normalize_origin(raw: &str, scheme: &str) -> Result<String> {
    let url =
        url::Url::parse(raw).context("serving daemon advertised an invalid control origin URL")?;
    // Keep the raw prefix check case-sensitive; URL parsing alone normalizes scheme case.
    anyhow::ensure!(
        url.scheme() == scheme && raw.starts_with(&format!("{scheme}://")),
        "serving daemon control origin scheme does not exactly match the configured topology"
    );
    anyhow::ensure!(
        url.username().is_empty() && url.password().is_none(),
        "serving daemon control origin must not contain userinfo"
    );
    anyhow::ensure!(
        url.query().is_none(),
        "serving daemon control origin must not contain a query"
    );
    anyhow::ensure!(
        url.fragment().is_none(),
        "serving daemon control origin must not contain a fragment"
    );
    anyhow::ensure!(
        url.path().is_empty() || url.path() == "/",
        "serving daemon control origin must not contain a path"
    );
    anyhow::ensure!(
        url.host().is_some(),
        "serving daemon control origin must contain a host"
    );
    Ok(url.origin().ascii_serialization())
}

/// Why no secure origin exists *yet*. A miss is a recoverable, expected state
/// (no `thegn serve` running, or a plaintext topology): provisioning proceeds
/// without a credential and the next open/reattach mints lazily. Hard faults
/// (an invalid serve config, a malformed advertised origin, ambiguous live
/// daemons) stay `Err` and keep blocking: they need an operator fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OriginMiss {
    /// No live, same-host serving daemon in this state scope advertises an origin.
    NoLiveEndpoint,
    /// `[serve]` resolves to a topology that is not eligible (plaintext direct).
    IneligibleTopology(String),
}

impl OriginMiss {
    fn describe(&self) -> String {
        match self {
            Self::NoLiveEndpoint => "no live `thegn serve` endpoint".to_string(),
            Self::IneligibleTopology(reason) => reason.clone(),
        }
    }

    fn into_error(self) -> anyhow::Error {
        match self {
            Self::NoLiveEndpoint => anyhow::anyhow!(
                "route-to-host provisioning needs a live `thegn serve` endpoint; start the secure serving topology and retry"
            ),
            Self::IneligibleTopology(reason) => anyhow::anyhow!(reason),
        }
    }
}

/// Outer `Err` = hard fault; inner `Err` = a recoverable [`OriginMiss`].
type OriginLookup = Result<std::result::Result<String, OriginMiss>>;

const UNAVAILABLE_NOTICE: &str = "route-to-host merges are unavailable until `thegn serve` is live with a tls-terminated or tunnel topology; reopen the worktree afterwards to install the credential";

/// Process-global, per-worktree dedup: the first miss for a worktree reports,
/// every later miss in this process is silent.
fn first_miss_for(worktree: &str) -> bool {
    static NOTIFIED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    NOTIFIED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(worktree.to_string())
}

fn post_unavailable_notice(worktree: &str, miss: &OriginMiss) {
    if !first_miss_for(worktree) {
        return;
    }
    tracing::info!(target: "thegn::route_credential", worktree, cause = %miss.describe(), "route-to-host credential deferred");
    thegn_core::msg::info(UNAVAILABLE_NOTICE);
    crate::launch_notice::post(worktree, UNAVAILABLE_NOTICE);
}

/// Route mode with no secure origin yet: leave the worktree exactly as push
/// mode would (no live grant, no credential file) so `merge add` fails closed,
/// tell the user once, and let provisioning continue. No token is minted here.
fn retire_for_miss(
    store: &dyn ControlStore,
    worktree: &str,
    miss: &OriginMiss,
    at_ms: i64,
    revoke_owner_grants: impl FnOnce() -> Result<usize>,
    remove_file: impl FnOnce() -> Result<()>,
) -> Result<()> {
    revoke_worktree_grants(store, worktree, None, at_ms)?;
    revoke_owner_grants()?;
    remove_file()?;
    post_unavailable_notice(worktree, miss);
    Ok(())
}

fn select_control_origin(
    rows: &[DaemonRow],
    scopes: &[String],
    scheme: &str,
    at_ms: i64,
    pid_alive: impl Fn(i64) -> bool,
) -> OriginLookup {
    let local_hostname = thegn_core::util::hostname();
    let mut origins = Vec::new();
    for row in rows {
        if scopes.contains(&row.scope)
            && row.hostname == local_hostname
            && row.heartbeat_at <= at_ms
            && at_ms.saturating_sub(row.heartbeat_at)
                <= thegn_svc::control::client::DAEMON_HEARTBEAT_TTL_MS
            && pid_alive(row.pid)
            && let Some(raw) = row.control_origin.as_deref()
        {
            origins.push(normalize_origin(raw, scheme)?);
        }
    }
    let Some(origin) = origins.first() else {
        return Ok(Err(OriginMiss::NoLiveEndpoint));
    };
    anyhow::ensure!(
        origins.iter().all(|candidate| candidate == origin),
        "ambiguous: {} live serving daemons in this state scope advertise different origins",
        origins.len()
    );
    Ok(Ok(origin.clone()))
}

fn secure_control_origin(cfg: &Config, store: &dyn ControlStore, at_ms: i64) -> OriginLookup {
    let transport = cfg
        .serve
        .resolve_transport(None, false)
        .map_err(anyhow::Error::msg)
        .context("route-to-host control endpoint is invalid")?;
    if !matches!(
        transport.exposure,
        ServeExposure::TlsTerminated | ServeExposure::Tunnel
    ) {
        return Ok(Err(OriginMiss::IneligibleTopology(
            "route-to-host provisioning requires [serve] topology = \"tls-terminated\" or \"tunnel\"; plaintext direct endpoints are not eligible".to_string(),
        )));
    }
    let rows = store.daemons()?;
    select_control_origin(
        &rows,
        &crate::daemon::scope_aliases(),
        transport.http_scheme(),
        at_ms,
        crate::platform::pid_alive,
    )
}

struct RouteCredential {
    origin: String,
    token: String,
    pairing_id: String,
}

fn rotate_credential(
    cfg: &Config,
    store: &dyn ControlStore,
    provider: &EnvProviderConfig,
    sandbox_id: &str,
    worktree: &str,
    at_ms: i64,
) -> Result<RouteCredential> {
    // Fail closed: a miss is an error here, never a token without an origin.
    let origin = secure_control_origin(cfg, store, at_ms)?.map_err(OriginMiss::into_error)?;
    mint_bound_credential(
        store,
        origin,
        provider_owner_label(provider, sandbox_id),
        worktree,
        at_ms,
    )
}

fn mint_bound_credential(
    store: &dyn ControlStore,
    origin: String,
    owner: String,
    worktree: &str,
    at_ms: i64,
) -> Result<RouteCredential> {
    let minted = thegn_svc::control::auth::mint(
        TokenKind::Control,
        ScopeSet::of(&[Scope::MergeAdd]),
        &RouteToHostTokenBinding {
            owner,
            worktree: worktree.to_string(),
        }
        .label(),
        None,
        Some(at_ms.saturating_add(TOKEN_LIFETIME_MS)),
        at_ms,
    );
    store.put_pairing(&minted.row)?;
    Ok(RouteCredential {
        origin,
        token: minted.token,
        pairing_id: minted.row.pairing_id,
    })
}

fn rotate_verified(
    store: &dyn ControlStore,
    credential: RouteCredential,
    install: impl FnOnce(&RouteCredential) -> Result<()>,
    read_back: impl FnOnce() -> Result<Option<(String, String)>>,
    retire_others: impl FnOnce(&str) -> Result<usize>,
) -> Result<()> {
    let pairing = store
        .pairings()?
        .into_iter()
        .find(|row| row.pairing_id == credential.pairing_id)
        .context("route-to-host rotation pairing disappeared before publication")?;
    let binding = RouteToHostTokenBinding::parse_label(&pairing.label)
        .and_then(Result::ok)
        .context("route-to-host rotation pairing has no worktree binding")?;
    let operation_owner = binding.owner.clone();
    let operation_worktree = binding.worktree.clone();
    let operation_id = credential.pairing_id.clone();
    let mut operation = RouteCredentialRotation {
        operation_id: operation_id.clone(),
        owner: operation_owner.clone(),
        worktree: operation_worktree.clone(),
        generation: credential.pairing_id.clone(),
        predecessor_pairing_id: store
            .route_credential_rotations()?
            .into_iter()
            .find(|row| {
                row.owner == operation_owner
                    && row.worktree == operation_worktree
                    && row.state == RouteCredentialState::Active
            })
            .map(|row| row.successor_pairing_id.unwrap_or(row.generation)),
        successor_pairing_id: Some(credential.pairing_id.clone()),
        state: RouteCredentialState::Pending,
        updated_at: now_ms(),
    };
    store.put_route_credential_rotation(&operation)?;
    let verification = install(&credential)
        .context("install route-to-host credential")
        .and_then(|()| {
            let installed = read_back().context("read back route-to-host credential")?;
            anyhow::ensure!(
                installed.as_ref().is_some_and(|(origin, token)| {
                    origin == &credential.origin && token == &credential.token
                }),
                "route-to-host credential read-back did not match the installed generation"
            );
            Ok(())
        });
    // Publication may have taken effect even when the acknowledgement or
    // read-back failed. Keep the successor live and its pending journal so
    // restart reconciliation can authenticate the installed generation;
    // revoking it here could strand a pane that read it after rename.
    verification?;
    operation.state = RouteCredentialState::Verified;
    operation.updated_at = now_ms();
    store.put_route_credential_rotation(&operation)?;
    operation.state = RouteCredentialState::Retiring;
    operation.updated_at = now_ms();
    store.put_route_credential_rotation(&operation)?;
    for mut prior in store.route_credential_rotations()? {
        if prior.operation_id != operation.operation_id
            && prior.owner == operation.owner
            && prior.worktree == operation.worktree
            && prior.state == RouteCredentialState::Active
        {
            prior.state = RouteCredentialState::Retiring;
            prior.updated_at = operation.updated_at;
            store.put_route_credential_rotation(&prior)?;
        }
    }
    retire_others(&credential.pairing_id).context("retire superseded route-to-host grants")?;
    operation.state = RouteCredentialState::Active;
    operation.updated_at = now_ms();
    store.put_route_credential_rotation(&operation)?;
    Ok(())
}

/// Reconcile a durable publication record after a process restart. The remote
/// bearer is matched through its authenticated pairing id; no token value is
/// written to the operation ledger.
fn recover_rotation_state(
    store: &dyn ControlStore,
    owner: &str,
    worktree: &str,
    expected_origin: &str,
    installed: Option<(String, String)>,
    at_ms: i64,
) -> Result<()> {
    let installed_pairing = if let Some((origin, token)) = installed {
        if origin == expected_origin {
            thegn_svc::control::auth::verify_checked(store, &token, at_ms)?
                .filter(|auth| {
                    auth.scopes == ScopeSet::of(&[Scope::MergeAdd])
                        && matches!(
                            RouteToHostTokenBinding::parse_label(&auth.label),
                            Some(Ok(binding)) if binding.owner == owner && binding.worktree == worktree
                        )
                })
                .map(|auth| auth.pairing_id)
        } else {
            None
        }
    } else {
        None
    };
    for mut operation in store.route_credential_rotations()? {
        if operation.owner != owner || operation.worktree != worktree {
            continue;
        }
        if operation.state == RouteCredentialState::Active {
            continue;
        }
        let successor = operation.successor_pairing_id.as_deref();
        if successor.is_some() && successor == installed_pairing.as_deref() {
            if operation.state == RouteCredentialState::Pending {
                operation.state = RouteCredentialState::Verified;
                operation.updated_at = at_ms;
                store.put_route_credential_rotation(&operation)?;
            }
            if let Some(predecessor) = operation.predecessor_pairing_id.as_deref() {
                operation.state = RouteCredentialState::Retiring;
                operation.updated_at = at_ms;
                store.put_route_credential_rotation(&operation)?;
                store.revoke_pairing(predecessor, at_ms)?;
            }
            operation.state = RouteCredentialState::Active;
            operation.updated_at = at_ms;
            store.put_route_credential_rotation(&operation)?;
        } else {
            if let Some(successor) = successor {
                store.revoke_pairing(successor, at_ms)?;
            }
            store.delete_route_credential_rotation(&operation.operation_id)?;
        }
    }
    Ok(())
}

fn clear_rotation_records(
    store: &dyn ControlStore,
    owner: Option<&str>,
    worktree: Option<&str>,
) -> Result<()> {
    for operation in store.route_credential_rotations()? {
        if owner.is_none_or(|owner| owner == operation.owner)
            && worktree.is_none_or(|worktree| worktree == operation.worktree)
        {
            store.delete_route_credential_rotation(&operation.operation_id)?;
        }
    }
    Ok(())
}

fn install_credential(
    provider: &Provider,
    sandbox_id: &str,
    worktree: &str,
    credential: &RouteCredential,
) -> Result<()> {
    // Values travel in the provider exec's secret environment (Sprites JSON;
    // SSH-backed providers stream an exports preamble on stdin). The argv and
    // script contain variable names only. `umask 077` makes the runtime file
    // private from creation; it is written after base checkpointing.
    let script = provider_install_script(worktree);
    let argv = vec!["/bin/sh".into(), "-lc".into(), script];
    let env = vec![
        ("THEGN_ROUTE_ORIGIN".into(), credential.origin.clone()),
        ("THEGN_ROUTE_TOKEN".into(), credential.token.clone()),
    ];
    let (code, _output) = crate::agent::block_on_provider(|| async {
        provider.run_exec(sandbox_id, &argv, None, &env).await
    })?;
    anyhow::ensure!(
        code == 0,
        "provider rejected route-to-host credential installation (exit {code})"
    );
    Ok(())
}

fn provider_install_script(worktree: &str) -> String {
    let path = credential_path(worktree);
    format!(
        "umask 077; d=\"$HOME/{CREDENTIAL_DIR}\"; p=\"$HOME/{path}\"; \
         mkdir -p \"$d\" && chmod 700 \"$d\" || exit 73; \
         t=$(mktemp \"$p.tmp.XXXXXX\") || exit 74; \
         trap 'rm -f \"$t\"' EXIT HUP INT TERM; \
         printf '%s\\n%s\\n' \
         \"$THEGN_ROUTE_ORIGIN\" \"$THEGN_ROUTE_TOKEN\" > \"$t\" && \
         chmod 600 \"$t\" && mv -f \"$t\" \"$p\"; rc=$?; \
         trap - EXIT HUP INT TERM; [ $rc -eq 0 ] || {{ rm -f \"$t\"; exit $rc; }}"
    )
}

fn read_script(worktree: &str) -> String {
    let path = credential_path(worktree);
    format!(
        "p=\"$HOME/{path}\"; [ -r \"$p\" ] || exit 44; \
         printf '%s\\n' __THEGN_ROUTE_V1__; head -c {} -- \"$p\"; \
         printf '%s\\n' __THEGN_ROUTE_END__",
        CREDENTIAL_READ_CAP + 1
    )
}

fn remove_credential_file(provider: &Provider, sandbox_id: &str, worktree: &str) -> Result<()> {
    let script = format!(
        "rm -f \"$HOME/{}\" \"$HOME/{LEGACY_CREDENTIAL_PATH}\"",
        credential_path(worktree)
    );
    let argv = vec!["/bin/sh".into(), "-lc".into(), script];
    let (code, _output) = crate::agent::block_on_provider(|| async {
        provider.run_exec(sandbox_id, &argv, None, &[]).await
    })?;
    anyhow::ensure!(
        code == 0,
        "provider rejected route-to-host credential removal (exit {code})"
    );
    Ok(())
}

fn read_provider_credential(
    provider: &Provider,
    sandbox_id: &str,
    worktree: &str,
) -> Result<Option<(String, String)>> {
    let script = read_script(worktree);
    let argv = vec!["/bin/sh".into(), "-lc".into(), script];
    let (code, output) = crate::agent::block_on_provider(|| async {
        provider.run_exec(sandbox_id, &argv, None, &[]).await
    })?;
    if code == 44 {
        return Ok(None);
    }
    anyhow::ensure!(
        code == 0,
        "provider rejected route-to-host credential read (exit {code})"
    );
    parse_credential_response(&output)
}

fn parse_credential_response(text: &str) -> Result<Option<(String, String)>> {
    anyhow::ensure!(
        text.len() <= CREDENTIAL_READ_CAP + 64,
        "route-to-host credential response exceeded its output bound"
    );
    let Some((_, tail)) = text.split_once("__THEGN_ROUTE_V1__\n") else {
        anyhow::bail!("route-to-host credential response was missing its protocol marker");
    };
    let search_len = CREDENTIAL_READ_CAP + 1 + "\n__THEGN_ROUTE_END__\n".len();
    let Some(end) = tail.find("\n__THEGN_ROUTE_END__\n") else {
        anyhow::bail!("route-to-host credential file was oversized or malformed");
    };
    anyhow::ensure!(
        end + "\n__THEGN_ROUTE_END__\n".len() <= search_len,
        "route-to-host credential file was oversized or malformed"
    );
    let payload = &tail[..end + 1];
    anyhow::ensure!(
        payload.len() <= CREDENTIAL_READ_CAP,
        "route-to-host credential file was oversized or malformed"
    );
    let Some(contents) = payload.strip_suffix('\n') else {
        anyhow::bail!("route-to-host credential file was oversized or malformed");
    };
    let Some((origin, token)) = contents.split_once('\n') else {
        anyhow::bail!("route-to-host credential file was oversized or malformed");
    };
    anyhow::ensure!(
        !origin.is_empty()
            && !token.is_empty()
            && origin.len() <= CREDENTIAL_LINE_MAX
            && token.len() <= CREDENTIAL_LINE_MAX
            && !origin.chars().any(char::is_control)
            && !token.chars().any(char::is_control)
            && !origin.contains('\u{fffd}')
            && !token.contains('\u{fffd}'),
        "route-to-host credential file was oversized or malformed"
    );
    Ok(Some((origin.to_string(), token.to_string())))
}

/// Reconcile the route-to-host credential after provider provisioning. A valid
/// installed token is reused across reattach; mismatch/expiry rotates it. A
/// spare/base image receives none, and push mode actively retires stale grants.
/// Route mode without a secure origin yet ([`OriginMiss`]) is retired the same
/// way and returns `Ok`, so provisioning never blocks on `thegn serve`.
pub(crate) fn reconcile_provider_credential(
    cfg: &Config,
    provider: &Provider,
    provider_config: &EnvProviderConfig,
    sandbox_id: &str,
    repo_root: &std::path::Path,
    worktree: &str,
    assigned_worktree: bool,
) -> Result<()> {
    let db = Db::open().context("open host state for route-to-host credential")?;
    let owner = provider_owner_label(provider_config, sandbox_id);
    // Take both identities in deterministic order. Worktree serialization
    // survives mutable owner settings; the owner lock also overlaps account
    // inventory/reaper teardown paths that cannot safely infer a worktree.
    let _credential_locks = credential_locks(Some(&owner), assigned_worktree.then_some(worktree))?;
    let mq = cfg.repo_merge_queue(repo_root);
    if !assigned_worktree || !mq.enabled || mq.remote_mode != MergeRemoteMode::RouteToHost {
        if assigned_worktree {
            revoke_worktree_grants(&db, worktree, None, now_ms())?;
        }
        revoke_owner(&db, provider_config, sandbox_id, now_ms())?;
        remove_credential_file(provider, sandbox_id, worktree)?;
        clear_rotation_records(&db, Some(&owner), assigned_worktree.then_some(worktree))?;
        return Ok(());
    }
    let at_ms = now_ms();
    let origin = match secure_control_origin(cfg, &db, at_ms)? {
        Ok(origin) => origin,
        // No secure origin yet: provision without a credential (fail closed in
        // `merge add`); the next open/reattach reaches this function again and
        // mints once `thegn serve` is live.
        Err(miss) => {
            return retire_for_miss(
                &db,
                worktree,
                &miss,
                at_ms,
                || revoke_owner(&db, provider_config, sandbox_id, at_ms),
                || remove_credential_file(provider, sandbox_id, worktree),
            );
        }
    };
    let installed = read_provider_credential(provider, sandbox_id, worktree)?;
    recover_rotation_state(&db, &owner, worktree, &origin, installed.clone(), at_ms)?;
    if let Some(credential) = reusable_credential(&db, &owner, worktree, &origin, installed, at_ms)?
    {
        let legacy = format!("route-to-host:{owner}");
        revoke_worktree_grants(&db, worktree, Some(&credential.pairing_id), at_ms)?;
        revoke_owner_label(
            &db,
            &owner,
            Some(&legacy),
            Some(&credential.pairing_id),
            at_ms,
        )?;
        return Ok(());
    }
    let credential = rotate_credential(cfg, &db, provider_config, sandbox_id, worktree, at_ms)?;
    let legacy = format!("route-to-host:{owner}");
    rotate_verified(
        &db,
        credential,
        |credential| install_credential(provider, sandbox_id, worktree, credential),
        || read_provider_credential(provider, sandbox_id, worktree),
        |except_pairing_id| {
            retire_other_grants(
                &db,
                worktree,
                &owner,
                Some(&legacy),
                except_pairing_id,
                at_ms,
            )
        },
    )
}

/// Revoke every return token owned by a sandbox before it is recycled or
/// destroyed. Idempotent and safe to call on a sandbox that never had one.
/// Callers with durable worktree custody must pass it so mutable account
/// settings cannot strand an older grant. `None` deliberately stays within
/// the currently selected provider account: an inventory/reaper operating
/// after an account-ref change is controlling a different account, and must
/// not infer ownership from a coincidentally equal sandbox id.
pub(crate) fn revoke_for_sandbox(
    provider: &EnvProviderConfig,
    sandbox_id: &str,
    worktree: Option<&str>,
) -> Result<usize> {
    let db = Db::open().context("open host state to revoke route-to-host credential")?;
    let owner = provider_owner_label(provider, sandbox_id);
    let _credential_locks = credential_locks(Some(&owner), worktree)?;
    let at_ms = now_ms();
    let mut revoked = 0;
    if let Some(worktree) = worktree {
        revoked += revoke_worktree_grants(&db, worktree, None, at_ms)?;
    }
    revoked += revoke_owner(&db, provider, sandbox_id, at_ms)?;
    clear_rotation_records(&db, worktree.is_none().then_some(owner.as_str()), worktree)?;
    Ok(revoked)
}

fn ssh_command(target: &SshTarget, remote_script: &str) -> Command {
    let mut argv = target.ssh_base(true);
    argv.push(target.host.clone());
    argv.push(thegn_core::remote::ssh_remote_command(remote_script));
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    command
}

fn read_ssh_credential(target: &SshTarget, worktree: &str) -> Result<Option<(String, String)>> {
    let (code, output, stderr) = run_ssh_bounded(
        ssh_command(target, &read_script(worktree)),
        SSH_CREDENTIAL_TIMEOUT,
    )
    .context("read existing route-to-host credential over SSH")?;
    if code == Some(44) {
        return Ok(None);
    }
    anyhow::ensure!(
        code == Some(0),
        "SSH rejected route-to-host credential read (exit {}): {}",
        code.unwrap_or(-1),
        String::from_utf8_lossy(&stderr).trim()
    );
    parse_credential_bytes(&output)
}

/// Parse a raw SSH credential response. A login profile may print bytes that
/// are not UTF-8 (a Latin-1 banner) before the protocol marker, so the marker
/// is found in the raw bytes and only what follows it is decoded; invalid
/// bytes there become U+FFFD, which the payload check rejects.
fn parse_credential_bytes(output: &[u8]) -> Result<Option<(String, String)>> {
    const MARKER: &[u8] = b"__THEGN_ROUTE_V1__\n";
    let Some(start) = output
        .windows(MARKER.len())
        .position(|window| window == MARKER)
    else {
        anyhow::bail!("route-to-host credential response was missing its protocol marker");
    };
    parse_credential_response(&String::from_utf8_lossy(&output[start..]))
}

fn install_ssh_credential(
    target: &SshTarget,
    worktree: &str,
    credential: &RouteCredential,
) -> Result<()> {
    let script = ssh_install_script(worktree);
    stream_credential(ssh_command(target, &script), credential)
}

fn ssh_install_script(worktree: &str) -> String {
    let path = credential_path(worktree);
    // The only dynamic argv value is an opaque SHA-256 filename. Credential
    // bytes cross the SSH channel on stdin and are written atomically under a
    // 0077 umask; they never enter argv, tracing, or captured output.
    format!(
        "umask 077; d=\"$HOME/{CREDENTIAL_DIR}\"; p=\"$HOME/{path}\"; \
         mkdir -p \"$d\" && chmod 700 \"$d\" || exit 73; \
         t=$(mktemp \"$p.tmp.XXXXXX\") || exit 74; trap 'rm -f \"$t\"' EXIT HUP INT TERM; \
         IFS= read -r origin && IFS= read -r token && ! IFS= read -r extra && \
         [ -n \"$origin\" ] && [ -n \"$token\" ] || exit 65; \
         printf '%s\\n%s\\n' \"$origin\" \"$token\" > \"$t\" && chmod 600 \"$t\" && mv -f \"$t\" \"$p\"; \
         rc=$?; trap - EXIT HUP INT TERM; [ $rc -eq 0 ] || {{ rm -f \"$t\"; exit $rc; }}"
    )
}

fn run_ssh_bounded(
    mut command: Command,
    timeout: Duration,
) -> Result<(Option<i32>, Vec<u8>, Vec<u8>)> {
    let output_cap = CREDENTIAL_READ_CAP + 64;
    let limits = thegn_proc::Limits {
        stdout: thegn_proc::Stream::HeadOrFail { cap: output_cap },
        stderr: thegn_proc::Stream::Tail { cap: 1024 },
        quiesce_after_leader: Some(Duration::ZERO),
        ..thegn_proc::Limits::silent(timeout)
    };
    let run = thegn_proc::run(&mut command, &limits, &AtomicBool::new(false));
    let stderr = String::from_utf8_lossy(&run.stderr.bytes)
        .trim()
        .to_string();
    let detail = if stderr.is_empty() {
        String::new()
    } else {
        format!(": {stderr}")
    };
    match &run.end {
        thegn_proc::End::LeaderExited => Ok((
            run.exit_status().and_then(|status| status.code()),
            run.stdout.bytes,
            run.stderr.bytes,
        )),
        thegn_proc::End::TimedOut => {
            anyhow::bail!("SSH credential command timed out after {timeout:?}{detail}")
        }
        thegn_proc::End::OutputLimit(_) => {
            anyhow::bail!("SSH credential command output over {output_cap} bytes{detail}")
        }
        thegn_proc::End::Spawn(error) => {
            anyhow::bail!("start SSH credential command: {error}{detail}")
        }
        thegn_proc::End::Supervise(error) => {
            anyhow::bail!("supervise SSH credential command: {error}{detail}")
        }
        thegn_proc::End::Cancelled => {
            anyhow::bail!("SSH credential command was cancelled{detail}")
        }
    }
}

fn stream_credential(command: Command, credential: &RouteCredential) -> Result<()> {
    stream_credential_within(command, credential, SSH_CREDENTIAL_TIMEOUT)
}

/// Install over SSH under the same deadline as the read and removal commands:
/// a stalled connection or remote filesystem must not hold the credential
/// lifecycle locks (and the provisioning worker) forever.
fn stream_credential_within(
    mut command: Command,
    credential: &RouteCredential,
    timeout: Duration,
) -> Result<()> {
    let mut input = Vec::with_capacity(credential.origin.len() + credential.token.len() + 2);
    input.extend_from_slice(credential.origin.as_bytes());
    input.push(b'\n');
    input.extend_from_slice(credential.token.as_bytes());
    input.push(b'\n');
    let limits = thegn_proc::Limits {
        quiesce_after_leader: Some(Duration::ZERO),
        ..thegn_proc::Limits::silent(timeout)
    };
    let (run, feed) =
        thegn_proc::run_with_input(&mut command, &limits, &input, &AtomicBool::new(false));
    match &run.end {
        thegn_proc::End::LeaderExited => {}
        thegn_proc::End::TimedOut => {
            anyhow::bail!("SSH route-to-host credential installation timed out after {timeout:?}")
        }
        thegn_proc::End::Spawn(error) => {
            anyhow::bail!("start SSH route-to-host credential installation: {error}")
        }
        thegn_proc::End::Supervise(error) => {
            anyhow::bail!("wait for SSH route-to-host credential installation: {error}")
        }
        thegn_proc::End::Cancelled | thegn_proc::End::OutputLimit(_) => {
            anyhow::bail!("SSH route-to-host credential installation was interrupted")
        }
    }
    if !feed.complete {
        anyhow::bail!(
            "stream route-to-host credential over SSH: {}",
            feed.error.map_or_else(
                || "input was not fully written".to_string(),
                |kind| kind.to_string()
            )
        );
    }
    let code = run.exit_status().and_then(|status| status.code());
    anyhow::ensure!(
        code == Some(0),
        "SSH rejected route-to-host credential installation (exit {})",
        code.unwrap_or(-1)
    );
    Ok(())
}

fn remove_ssh_credential(target: &SshTarget, worktree: &str) -> Result<()> {
    let path = credential_path(worktree);
    let (code, _, stderr) = run_ssh_bounded(
        ssh_command(target, &format!("rm -f \"$HOME/{path}\"")),
        SSH_CREDENTIAL_TIMEOUT,
    )
    .context("remove route-to-host credential over SSH")?;
    anyhow::ensure!(
        code == Some(0),
        "SSH rejected route-to-host credential removal (exit {}): {}",
        code.unwrap_or(-1),
        String::from_utf8_lossy(&stderr).trim()
    );
    Ok(())
}

fn reusable_credential(
    store: &dyn ControlStore,
    owner: &str,
    worktree: &str,
    expected_origin: &str,
    installed: Option<(String, String)>,
    at_ms: i64,
) -> Result<Option<RouteCredential>> {
    let Some((origin, token)) = installed else {
        return Ok(None);
    };
    if origin != expected_origin {
        return Ok(None);
    }
    let Some(auth) = thegn_svc::control::auth::verify_checked(store, &token, at_ms)? else {
        return Ok(None);
    };
    if thegn_svc::control::auth::verify_checked(
        store,
        &token,
        at_ms.saturating_add(MIN_REMAINING_MS),
    )?
    .is_none()
    {
        return Ok(None);
    }
    if auth.scopes != ScopeSet::of(&[Scope::MergeAdd]) {
        return Ok(None);
    }
    let Some(Ok(binding)) = RouteToHostTokenBinding::parse_label(&auth.label) else {
        return Ok(None);
    };
    if binding.owner != owner || binding.worktree != worktree {
        return Ok(None);
    }
    Ok(Some(RouteCredential {
        origin,
        token,
        pairing_id: auth.pairing_id,
    }))
}

/// Ensure a user-managed SSH worktree has one reusable, worktree-bound return
/// credential before its pane starts. A valid installed credential is reused so
/// opening a second pane does not revoke the token already exported by the
/// first. Any mismatch rotates fail-closed: the replacement is installed and
/// read back before old owner grants are revoked; a failed install or read-back
/// retains the pending successor for restart reconciliation.
pub(crate) fn reconcile_ssh_credential(
    cfg: &Config,
    target: &SshTarget,
    repo_root: &std::path::Path,
    worktree: &str,
) -> Result<()> {
    let db = Db::open().context("open host state for SSH route-to-host credential")?;
    let owner = ssh_owner_label(target, worktree);
    let _credential_locks = credential_locks(Some(&owner), Some(worktree))?;
    let mq = cfg.repo_merge_queue(repo_root);
    let at_ms = now_ms();
    if !mq.enabled || mq.remote_mode != MergeRemoteMode::RouteToHost {
        revoke_worktree_grants(&db, worktree, None, at_ms)?;
        revoke_owner_label(&db, &owner, None, None, at_ms)?;
        // Retry file removal even when a prior attempt already committed the
        // revocation but lost its SSH connection before cleanup.
        remove_ssh_credential(target, worktree)?;
        clear_rotation_records(&db, Some(&owner), Some(worktree))?;
        return Ok(());
    }

    let origin = match secure_control_origin(cfg, &db, at_ms)? {
        Ok(origin) => origin,
        Err(miss) => {
            return retire_for_miss(
                &db,
                worktree,
                &miss,
                at_ms,
                || revoke_owner_label(&db, &owner, None, None, at_ms),
                || remove_ssh_credential(target, worktree),
            );
        }
    };
    let installed = read_ssh_credential(target, worktree)?;
    recover_rotation_state(&db, &owner, worktree, &origin, installed.clone(), at_ms)?;
    if let Some(credential) = reusable_credential(&db, &owner, worktree, &origin, installed, at_ms)?
    {
        // Clean up any orphan duplicate grants without invalidating the token
        // already held by live panes.
        revoke_worktree_grants(&db, worktree, Some(&credential.pairing_id), at_ms)?;
        revoke_owner_label(&db, &owner, None, Some(&credential.pairing_id), at_ms)?;
        return Ok(());
    }

    let credential = mint_bound_credential(&db, origin, owner.clone(), worktree, at_ms)?;
    rotate_verified(
        &db,
        credential,
        |credential| install_ssh_credential(target, worktree, credential),
        || read_ssh_credential(target, worktree),
        |except_pairing_id| {
            retire_other_grants(&db, worktree, &owner, None, except_pairing_id, at_ms)
        },
    )
}

/// Revoke and remove the return credential while the worktree's SSH ownership
/// metadata still exists. Revocation is authoritative; removal prevents an
/// unusable bearer string lingering in the remote account after deletion.
pub(crate) fn revoke_for_ssh(target: &SshTarget, worktree: &str) -> Result<usize> {
    let db = Db::open().context("open host state to revoke SSH route-to-host credential")?;
    let owner = ssh_owner_label(target, worktree);
    let _credential_locks = credential_locks(Some(&owner), Some(worktree))?;
    let at_ms = now_ms();
    let mut revoked = revoke_worktree_grants(&db, worktree, None, at_ms)?;
    revoked += revoke_owner_label(&db, &owner, None, None, at_ms)?;
    // Local grant revocation is authoritative. Remote file removal is
    // independently idempotent, but an unreachable host must not block
    // worktree removal after the grants have already been revoked.
    if let Err(error) = remove_ssh_credential(target, worktree) {
        thegn_core::msg::warn(&format!(
            "could not remove the revoked SSH route credential from the remote host: {error:#}"
        ));
    }
    clear_rotation_records(&db, Some(&owner), Some(worktree))?;
    Ok(revoked)
}

/// Shell prefix for every off-host pane. The marker makes a missing credential
/// fail closed in `merge add`; the private file supplies two raw data lines.
/// `read -r` deliberately does not evaluate them as shell source.
pub(crate) fn source_prefix(worktree: &str) -> String {
    let path = credential_path(worktree);
    format!(
        "export THEGN_REMOTE_ENV=1; if [ -r \"$HOME/{path}\" ] && \
         {{ IFS= read -r THEGN_CONTROL_URL && IFS= read -r THEGN_CONTROL_TOKEN; }} \
         < \"$HOME/{path}\"; then export THEGN_CONTROL_URL THEGN_CONTROL_TOKEN; \
         else unset THEGN_CONTROL_URL THEGN_CONTROL_TOKEN; fi\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::config::ServeTopology;
    use thegn_core::store::{ControlStore, DaemonRow};

    fn serving_db(path: &std::path::Path, at_ms: i64) -> Db {
        let db = Db::open_at(path).unwrap();
        db.put_daemon(&DaemonRow {
            daemon_id: "serve".into(),
            pid: i64::from(std::process::id()),
            scope: crate::daemon::scope_key(),
            endpoint: "/run/thegn.sock".into(),
            tcp_addr: Some("127.0.0.1:8484".into()),
            control_origin: Some("http://host.example:8443".into()),
            hostname: thegn_core::util::hostname(),
            version: "test".into(),
            started_at: at_ms,
            heartbeat_at: at_ms,
        })
        .unwrap();
        db
    }

    fn daemon_row(scope: &str, pid: i64, origin: &str, heartbeat_at: i64) -> DaemonRow {
        DaemonRow {
            daemon_id: format!("daemon-{pid}"),
            pid,
            scope: scope.into(),
            endpoint: "/run/thegn.sock".into(),
            tcp_addr: Some("127.0.0.1:8484".into()),
            control_origin: Some(origin.into()),
            hostname: thegn_core::util::hostname(),
            version: "test".into(),
            started_at: heartbeat_at,
            heartbeat_at,
        }
    }

    fn scopes() -> Vec<String> {
        vec!["/state".into()]
    }

    fn provider(kind: &str, account_ref: &str) -> EnvProviderConfig {
        EnvProviderConfig {
            api_version: None,
            provider: kind.into(),
            api_key_env: account_ref.into(),
            ..EnvProviderConfig::default()
        }
    }

    #[test]
    fn origin_with_userinfo_is_refused() {
        let rows = [daemon_row(
            "/state",
            41,
            "https://evil.example@host.example:8443",
            10_000,
        )];
        assert!(select_control_origin(&rows, &scopes(), "https", 10_000, |_| true).is_err());
    }

    #[test]
    fn origin_with_path_query_or_fragment_is_refused() {
        for raw in [
            "https://host.example/path",
            "https://host.example?token=secret",
            "https://host.example#fragment",
        ] {
            let rows = [daemon_row("/state", 41, raw, 10_000)];
            assert!(
                select_control_origin(&rows, &scopes(), "https", 10_000, |_| true).is_err(),
                "accepted {raw}"
            );
        }
    }

    #[test]
    fn origin_scheme_must_match_exactly() {
        for raw in ["http://host.example", "https:/x"] {
            let rows = [daemon_row("/state", 41, raw, 10_000)];
            assert!(
                select_control_origin(&rows, &scopes(), "https", 10_000, |_| true).is_err(),
                "accepted {raw}"
            );
        }
    }

    #[test]
    fn rows_from_another_scope_or_a_dead_pid_are_ignored() {
        let live = 41;
        let rows = [
            daemon_row("/other", live, "https://other.example", 10_000),
            daemon_row("/state", live + 1, "https://dead.example", 9_999),
            daemon_row("/state", live, "https://live.example", 9_000),
        ];
        let selected =
            select_control_origin(&rows, &scopes(), "https", 10_000, |pid| pid == live).unwrap();
        assert_eq!(selected, Ok("https://live.example".to_string()));

        assert_eq!(
            select_control_origin(&rows[..2], &scopes(), "https", 10_000, |pid| {
                pid == live
            })
            .unwrap(),
            Err(OriginMiss::NoLiveEndpoint)
        );
    }

    #[test]
    fn future_heartbeat_is_not_treated_as_a_live_endpoint() {
        let rows = [daemon_row("/state", 41, "https://future.example", 10_001)];
        assert_eq!(
            select_control_origin(&rows, &scopes(), "https", 10_000, |_| true).unwrap(),
            Err(OriginMiss::NoLiveEndpoint)
        );
    }

    #[test]
    fn two_live_daemons_with_different_origins_refuse() {
        let rows = [
            daemon_row("/state", 41, "https://one.example", 9_000),
            daemon_row("/state", 42, "https://two.example", 10_000),
        ];
        let result = select_control_origin(&rows, &scopes(), "https", 10_000, |_| true);
        match result {
            Err(error) => assert!(error.to_string().contains("ambiguous")),
            Ok(origin) => panic!("accepted ambiguous origin {origin:?}"),
        }
    }

    #[test]
    fn equal_origins_are_accepted_in_any_order() {
        let rows = [
            daemon_row("/state", 41, "https://HOST.example:443/", 9_000),
            daemon_row("/state", 42, "https://host.example", 10_000),
        ];
        let forward = select_control_origin(&rows, &scopes(), "https", 10_000, |_| true)
            .unwrap()
            .unwrap();
        let reverse = select_control_origin(
            &rows.iter().rev().cloned().collect::<Vec<_>>(),
            &scopes(),
            "https",
            10_000,
            |_| true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(forward, "https://host.example");
        assert_eq!(reverse, forward);
    }

    #[test]
    fn default_port_is_normalized() {
        assert_eq!(
            normalize_origin("https://host.example:443", "https").unwrap(),
            "https://host.example"
        );
    }

    #[test]
    fn row_from_another_hostname_is_ignored_even_when_its_pid_is_alive() {
        let mut row = daemon_row("/state", 41, "https://remote.example", 10_000);
        row.hostname = format!("{}-remote", thegn_core::util::hostname());
        let rows = [row];
        assert_eq!(
            select_control_origin(&rows, &scopes(), "https", 10_000, |_| true).unwrap(),
            Err(OriginMiss::NoLiveEndpoint)
        );
    }

    fn ssh_target(host: &str) -> SshTarget {
        SshTarget::plain(host.to_string(), 22, false)
    }

    fn put_route_token(
        db: &Db,
        owner: String,
        worktree: &str,
        at_ms: i64,
    ) -> thegn_svc::control::auth::Minted {
        let minted = thegn_svc::control::auth::mint(
            TokenKind::Control,
            ScopeSet::of(&[Scope::MergeAdd]),
            &RouteToHostTokenBinding {
                owner,
                worktree: worktree.into(),
            }
            .label(),
            None,
            Some(at_ms + TOKEN_LIFETIME_MS),
            at_ms,
        );
        db.put_pairing(&minted.row).unwrap();
        minted
    }

    #[test]
    fn lifecycle_lock_keys_are_namespaced_and_deterministically_ordered() {
        let expected = vec!["owner:z".to_string(), "worktree:a".to_string()];
        assert_eq!(credential_lock_keys(Some("z"), Some("a")), expected);
        assert_eq!(
            credential_lock_keys(Some("same"), Some("same")),
            vec!["owner:same".to_string(), "worktree:same".to_string()],
            "namespacing prevents an owner label and worktree path from aliasing"
        );
    }

    #[test]
    fn credential_response_rejects_output_beyond_the_read_bound() {
        let oversized = format!(
            "__THEGN_ROUTE_V1__\nhttps://o\n{}\n__THEGN_ROUTE_END__\n{}",
            "x".repeat(CREDENTIAL_LINE_MAX),
            "warning".repeat(CREDENTIAL_READ_CAP)
        );
        assert!(
            parse_credential_response(&oversized)
                .unwrap_err()
                .to_string()
                .contains("output bound")
        );
    }

    #[cfg(unix)]
    #[test]
    fn canonical_worktree_aliases_share_storage_but_replacement_gets_a_new_name() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("checkout");
        std::fs::create_dir(&worktree).unwrap();
        let alias = temp.path().join("alias");
        symlink(&worktree, &alias).unwrap();

        let original = credential_path(worktree.to_str().unwrap());
        assert_eq!(original, credential_path(alias.to_str().unwrap()));
        let retired = temp.path().join("retired-checkout");
        std::fs::rename(&worktree, &retired).unwrap();
        std::fs::create_dir(&worktree).unwrap();
        assert_ne!(original, credential_path(worktree.to_str().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn lock_root_is_private_and_released_locks_can_be_recovered() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let locks = credential_locks_at(temp.path(), Some("owner"), Some("worktree")).unwrap();
        let lock_path = temp
            .path()
            .join("run/route-credential-locks")
            .read_dir()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(
            std::fs::metadata(lock_path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert!(
            locks
                .iter()
                .all(|file| { file.metadata().unwrap().permissions().mode() & 0o077 == 0 })
        );
        drop(locks);

        let recovered = credential_locks_at(temp.path(), Some("owner"), Some("worktree"));
        assert!(
            recovered.is_ok(),
            "the OS lock is recoverable after its descriptor is released"
        );
    }

    #[cfg(unix)]
    #[test]
    fn lifecycle_lock_contention_fails_bounded_and_then_recovers() {
        let temp = tempfile::tempdir().unwrap();
        let held =
            credential_locks_at(temp.path(), Some("same-owner"), Some("same-worktree")).unwrap();
        assert!(
            credential_locks_at(temp.path(), Some("same-owner"), Some("same-worktree")).is_err()
        );
        drop(held);
        assert!(
            credential_locks_at(temp.path(), Some("same-owner"), Some("same-worktree")).is_ok()
        );
    }

    #[cfg(unix)]
    fn lock_dir(root: &std::path::Path) -> thegn_core::fsperm::PrivateDir {
        thegn_core::fsperm::ensure_private_dir(root).unwrap();
        thegn_core::fsperm::ensure_private_dir_beneath(
            root,
            std::path::Path::new("run/route-credential-locks"),
        )
        .unwrap()
    }

    #[cfg(unix)]
    fn lock_count(root: &std::path::Path) -> usize {
        root.join("run/route-credential-locks")
            .read_dir()
            .unwrap()
            .filter(|entry| {
                is_credential_lock_name(entry.as_ref().unwrap().file_name().to_str().unwrap())
            })
            .count()
    }

    #[cfg(unix)]
    #[test]
    fn lifecycle_lock_churn_retains_only_live_locks() {
        let temp = tempfile::tempdir().unwrap();
        for index in 0..40 {
            let worktree = format!("/work/{index}");
            drop(credential_locks_at(temp.path(), Some("owner"), Some(&worktree)).unwrap());
        }
        // Each acquisition sweeps the idle locks left by its predecessors, so
        // churn leaves only the last operation's (now idle) entries.
        assert!(lock_count(temp.path()) <= 2, "{}", lock_count(temp.path()));
    }

    #[cfg(unix)]
    #[test]
    fn lock_sweep_never_removes_a_live_owners_inode_and_is_budgeted() {
        use std::os::unix::fs::MetadataExt;

        let temp = tempfile::tempdir().unwrap();
        let live = credential_locks_at(temp.path(), Some("live-owner"), None).unwrap();
        let live_inode = live[0].metadata().unwrap().ino();
        let dir = lock_dir(temp.path());
        for index in 0..10 {
            let name = format!("{:064x}.lock", index + 1);
            drop(dir.open_or_create_regular_nofollow(&name).unwrap());
        }
        // Unrelated names are never touched.
        drop(dir.open_or_create_regular_nofollow("notes.txt").unwrap());

        assert!(sweep_idle_credential_locks(&dir, &[], 4).unwrap() <= 4);
        let removed = sweep_idle_credential_locks(&dir, &[], 64).unwrap();
        assert!(removed > 0);
        assert_eq!(lock_count(temp.path()), 1, "only the held lock survives");
        assert!(dir.entry_exists_nofollow("notes.txt").unwrap());
        let digest = thegn_core::util::hex_lower(Sha256::digest(b"owner:live-owner"));
        let survivor = dir
            .metadata_nofollow(&format!("{digest}.lock"))
            .unwrap()
            .unwrap();
        assert_eq!(survivor.ino(), live_inode);
        assert!(credential_locks_at(temp.path(), Some("live-owner"), None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn swept_lock_inode_is_not_accepted_as_the_lifecycle_lock() {
        let temp = tempfile::tempdir().unwrap();
        let dir = lock_dir(temp.path());
        let name = format!("{:064x}.lock", 7);
        // A waiter opened the inode before a sweeper unlinked it.
        let stale = dir.open_or_create_regular_nofollow(&name).unwrap();
        assert!(lock_entry_names_inode(&dir, &name, &stale).unwrap());
        assert!(dir.remove_file(&name).unwrap());
        assert!(!lock_entry_names_inode(&dir, &name, &stale).unwrap());
        // A replacement at the same name is a different inode, not the stale one.
        drop(dir.open_or_create_regular_nofollow(&name).unwrap());
        assert!(!lock_entry_names_inode(&dir, &name, &stale).unwrap());
        stale.try_lock().unwrap();
        // The real acquisition locks the current inode, so it does not
        // serialize on the orphan the stale waiter holds.
        let fresh = acquire_credential_lock(&dir, &name).unwrap();
        assert!(lock_entry_names_inode(&dir, &name, &fresh).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn hardlinked_lifecycle_lock_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        drop(credential_locks_at(temp.path(), Some("linked-owner"), None).unwrap());
        let digest = thegn_core::util::hex_lower(Sha256::digest(b"owner:linked-owner"));
        let dir = temp.path().join("run/route-credential-locks");
        std::fs::hard_link(
            dir.join(format!("{digest}.lock")),
            temp.path().join("alias"),
        )
        .unwrap();
        let error = credential_locks_at(temp.path(), Some("linked-owner"), None).unwrap_err();
        assert!(format!("{error:#}").contains("hardlinks"), "{error:#}");
    }

    #[cfg(unix)]
    #[test]
    fn lifecycle_lock_initializes_missing_anchor_and_tightens_legacy_inode() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("new-thegn-root");
        let initial = credential_locks_at(&root, Some("upgrade-owner"), None).unwrap();
        drop(initial);
        let stable_key = "owner:upgrade-owner";
        let digest = thegn_core::util::hex_lower(Sha256::digest(stable_key.as_bytes()));
        let legacy = root
            .join("run/route-credential-locks")
            .join(format!("{digest}.lock"));
        let original_inode = std::fs::metadata(&legacy).unwrap().ino();
        std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o644)).unwrap();

        let locks = credential_locks_at(&root, Some("upgrade-owner"), None).unwrap();
        assert_eq!(
            std::fs::metadata(root.join("run/route-credential-locks"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            locks[0].metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(locks[0].metadata().unwrap().ino(), original_inode);
    }

    #[test]
    fn rotated_token_is_merge_add_only_hashed_expiring_and_revocable() {
        let temp = tempfile::tempdir().unwrap();
        let at_ms = 10_000;
        let db = serving_db(&temp.path().join("db.sqlite"), at_ms);
        let mut cfg = Config::default();
        cfg.serve.topology = ServeTopology::Tunnel;
        // The live daemon applied CLI advertise overrides that differ from the
        // static config visible to this provisioning process. Its registry
        // origin is authoritative.
        cfg.serve.advertise_host = "stale-config.example".into();
        cfg.serve.advertise_port = 9443;
        let provider = provider("sprites", "SPRITES_ACCOUNT_A");

        let first =
            rotate_credential(&cfg, &db, &provider, "sandbox-a", "/remote/a", at_ms).unwrap();
        assert_eq!(first.origin, "http://host.example:8443");
        let row = db
            .pairings()
            .unwrap()
            .into_iter()
            .find(|row| row.pairing_id == first.pairing_id)
            .unwrap();
        assert_eq!(row.scope, "merge_add");
        assert!(!row.token_hash.contains(&first.token));
        assert_eq!(row.expires_at, Some(at_ms + TOKEN_LIFETIME_MS));
        let ctx = thegn_svc::control::auth::verify(&db, &first.token, at_ms + 1).unwrap();
        assert!(ctx.require(Scope::MergeAdd).is_ok());
        assert!(ctx.require(Scope::Read).is_err());
        assert!(ctx.require(Scope::Git).is_err());

        let second =
            rotate_credential(&cfg, &db, &provider, "sandbox-a", "/remote/a", at_ms + 2).unwrap();
        assert!(thegn_svc::control::auth::verify(&db, &first.token, at_ms + 3).is_some());
        let second_origin = second.origin.clone();
        let second_token = second.token.clone();
        rotate_verified(
            &db,
            second,
            |_| Ok(()),
            || Ok(Some((second_origin, second_token.clone()))),
            |except_pairing_id| {
                retire_other_grants(
                    &db,
                    "/remote/a",
                    &provider_owner_label(&provider, "sandbox-a"),
                    Some("route-to-host:legacy"),
                    except_pairing_id,
                    at_ms + 4,
                )
            },
        )
        .unwrap();
        assert!(thegn_svc::control::auth::verify(&db, &first.token, at_ms + 3).is_none());
        assert!(thegn_svc::control::auth::verify(&db, &second_token, at_ms + 5).is_some());
        assert_eq!(
            revoke_owner(&db, &provider, "sandbox-a", at_ms + 6).unwrap(),
            1
        );
        assert!(thegn_svc::control::auth::verify(&db, &second_token, at_ms + 7).is_none());
    }

    #[test]
    fn install_failure_keeps_both_grants_and_the_pending_operation_for_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let at_ms = 10_000;
        let db = serving_db(&temp.path().join("db.sqlite"), at_ms);
        let mut cfg = Config::default();
        cfg.serve.topology = ServeTopology::Tunnel;
        cfg.serve.advertise_host = "host.example".into();
        let provider = provider("sprites", "SPRITES_ACCOUNT_A");
        let owner = provider_owner_label(&provider, "sandbox-a");
        let old = put_route_token(&db, owner, "/remote/a", at_ms);
        let new =
            rotate_credential(&cfg, &db, &provider, "sandbox-a", "/remote/a", at_ms + 1).unwrap();
        let new_token = new.token.clone();

        let result = rotate_verified(
            &db,
            new,
            |_| anyhow::bail!("simulated install failure"),
            || Ok(None),
            |_| panic!("old grants must not be retired after install failure"),
        );

        assert!(result.is_err());
        assert!(thegn_svc::control::auth::verify(&db, &old.token, at_ms + 2).is_some());
        assert!(thegn_svc::control::auth::verify(&db, &new_token, at_ms + 2).is_some());
        assert_eq!(
            db.route_credential_rotations().unwrap()[0].state,
            RouteCredentialState::Pending
        );
    }

    #[test]
    fn restart_promotes_a_read_back_successor_and_preserves_its_grant() {
        let temp = tempfile::tempdir().unwrap();
        let at_ms = 10_000;
        let db = serving_db(&temp.path().join("db.sqlite"), at_ms);
        let owner = "owner-a".to_string();
        let minted = put_route_token(&db, owner.clone(), "/remote/a", at_ms);
        db.put_route_credential_rotation(&RouteCredentialRotation {
            operation_id: minted.row.pairing_id.clone(),
            owner: owner.clone(),
            worktree: "/remote/a".into(),
            generation: minted.row.pairing_id.clone(),
            predecessor_pairing_id: None,
            successor_pairing_id: Some(minted.row.pairing_id.clone()),
            state: RouteCredentialState::Pending,
            updated_at: at_ms,
        })
        .unwrap();

        recover_rotation_state(
            &db,
            &owner,
            "/remote/a",
            "https://host.example",
            Some(("https://host.example".into(), minted.token.clone())),
            at_ms + 1,
        )
        .unwrap();

        let rows = db.route_credential_rotations().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, RouteCredentialState::Active);
        assert!(thegn_svc::control::auth::verify(&db, &minted.token, at_ms + 1).is_some());
    }

    #[test]
    fn restart_discards_unpublished_successor_and_keeps_prior_grant_live() {
        let temp = tempfile::tempdir().unwrap();
        let at_ms = 10_000;
        let db = serving_db(&temp.path().join("db.sqlite"), at_ms);
        let owner = "owner-a".to_string();
        let old = put_route_token(&db, owner.clone(), "/remote/a", at_ms);
        let new = put_route_token(&db, owner.clone(), "/remote/a", at_ms + 1);
        db.put_route_credential_rotation(&RouteCredentialRotation {
            operation_id: new.row.pairing_id.clone(),
            owner: owner.clone(),
            worktree: "/remote/a".into(),
            generation: new.row.pairing_id.clone(),
            predecessor_pairing_id: Some(old.row.pairing_id.clone()),
            successor_pairing_id: Some(new.row.pairing_id.clone()),
            state: RouteCredentialState::Pending,
            updated_at: at_ms + 1,
        })
        .unwrap();

        recover_rotation_state(
            &db,
            &owner,
            "/remote/a",
            "https://host.example",
            Some(("https://host.example".into(), old.token.clone())),
            at_ms + 2,
        )
        .unwrap();

        assert!(db.route_credential_rotations().unwrap().is_empty());
        assert!(thegn_svc::control::auth::verify(&db, &old.token, at_ms + 2).is_some());
        assert!(thegn_svc::control::auth::verify(&db, &new.token, at_ms + 2).is_none());
    }

    #[test]
    fn cleanup_removes_only_rotation_records_for_the_selected_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let db = Db::open_at(&temp.path().join("db.sqlite")).unwrap();
        for (operation_id, worktree) in [
            ("generation-a", "/remote/a"),
            ("generation-b", "/remote/a"),
            ("generation-c", "/remote/c"),
        ] {
            db.put_route_credential_rotation(&RouteCredentialRotation {
                operation_id: operation_id.into(),
                owner: "owner-a".into(),
                worktree: worktree.into(),
                generation: operation_id.into(),
                predecessor_pairing_id: None,
                successor_pairing_id: Some(operation_id.into()),
                state: RouteCredentialState::Active,
                updated_at: 1,
            })
            .unwrap();
        }

        clear_rotation_records(&db, None, Some("/remote/a")).unwrap();

        let remaining = db.route_credential_rotations().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].operation_id, "generation-c");
    }

    #[test]
    fn read_back_mismatch_is_a_failed_install() {
        let temp = tempfile::tempdir().unwrap();
        let at_ms = 10_000;
        let db = serving_db(&temp.path().join("db.sqlite"), at_ms);
        let mut cfg = Config::default();
        cfg.serve.topology = ServeTopology::Tunnel;
        cfg.serve.advertise_host = "host.example".into();
        let provider = provider("sprites", "SPRITES_ACCOUNT_A");
        let owner = provider_owner_label(&provider, "sandbox-a");
        let old = put_route_token(&db, owner, "/remote/a", at_ms);
        let new =
            rotate_credential(&cfg, &db, &provider, "sandbox-a", "/remote/a", at_ms + 1).unwrap();
        let new_origin = new.origin.clone();
        let new_token = new.token.clone();

        let result = rotate_verified(
            &db,
            new,
            |_| Ok(()),
            || Ok(Some((new_origin, "different-token".into()))),
            |_| panic!("old grants must not be retired after a read-back mismatch"),
        );

        assert!(matches!(
            result,
            Err(ref error) if error.to_string().contains(
                "route-to-host credential read-back did not match the installed generation"
            )
        ));
        assert!(thegn_svc::control::auth::verify(&db, &old.token, at_ms + 2).is_some());
        assert!(thegn_svc::control::auth::verify(&db, &new_token, at_ms + 2).is_some());
        assert_eq!(
            db.route_credential_rotations().unwrap()[0].state,
            RouteCredentialState::Pending
        );
    }

    #[test]
    fn successful_rotation_leaves_exactly_one_live_grant() {
        let temp = tempfile::tempdir().unwrap();
        let at_ms = 10_000;
        let db = serving_db(&temp.path().join("db.sqlite"), at_ms);
        let mut cfg = Config::default();
        cfg.serve.topology = ServeTopology::Tunnel;
        cfg.serve.advertise_host = "host.example".into();
        let provider = provider("sprites", "SPRITES_ACCOUNT_A");
        let owner = provider_owner_label(&provider, "sandbox-a");
        let old = put_route_token(&db, owner.clone(), "/remote/a", at_ms);
        let duplicate = put_route_token(&db, "older-owner".into(), "/remote/a", at_ms + 1);
        let neighbor = put_route_token(&db, "neighbor-owner".into(), "/remote/neighbor", at_ms + 2);
        let new =
            rotate_credential(&cfg, &db, &provider, "sandbox-a", "/remote/a", at_ms + 3).unwrap();
        let new_origin = new.origin.clone();
        let new_token = new.token.clone();
        let new_pairing_id = new.pairing_id.clone();

        rotate_verified(
            &db,
            new,
            |_| Ok(()),
            || Ok(Some((new_origin, new_token.clone()))),
            |except_pairing_id| {
                retire_other_grants(&db, "/remote/a", &owner, None, except_pairing_id, at_ms + 4)
            },
        )
        .unwrap();

        let live_worktree_grants: Vec<_> = db
            .pairings()
            .unwrap()
            .into_iter()
            .filter(|row| {
                row.kind == "token"
                    && row.revoked_at.is_none()
                    && matches!(
                        RouteToHostTokenBinding::parse_label(&row.label),
                        Some(Ok(binding)) if binding.worktree == "/remote/a"
                    )
            })
            .collect();
        assert_eq!(live_worktree_grants.len(), 1);
        assert_eq!(live_worktree_grants[0].pairing_id, new_pairing_id);
        assert!(thegn_svc::control::auth::verify(&db, &old.token, at_ms + 5).is_none());
        assert!(thegn_svc::control::auth::verify(&db, &duplicate.token, at_ms + 5).is_none());
        assert!(thegn_svc::control::auth::verify(&db, &new_token, at_ms + 5).is_some());
        assert!(thegn_svc::control::auth::verify(&db, &neighbor.token, at_ms + 5).is_some());
    }

    #[test]
    fn plaintext_direct_endpoint_is_never_injected() {
        let temp = tempfile::tempdir().unwrap();
        let db = serving_db(&temp.path().join("db.sqlite"), 10_000);
        let error = rotate_credential(
            &Config::default(),
            &db,
            &provider("sprites", "SPRITES_ACCOUNT_A"),
            "sandbox-a",
            "/remote/a",
            10_000,
        )
        .err()
        .expect("plaintext direct must fail")
        .to_string();
        assert!(error.contains("tls-terminated") && error.contains("tunnel"));
        assert!(db.pairings().unwrap().is_empty());
    }

    #[test]
    fn no_daemon_rows_is_a_no_live_endpoint_miss() {
        assert_eq!(
            select_control_origin(&[], &scopes(), "https", 10_000, |_| true).unwrap(),
            Err(OriginMiss::NoLiveEndpoint)
        );

        // The same miss through the config-aware lookup: an eligible topology
        // with an empty daemon registry is recoverable, not a hard error.
        let temp = tempfile::tempdir().unwrap();
        let db = Db::open_at(&temp.path().join("db.sqlite")).unwrap();
        let mut cfg = Config::default();
        cfg.serve.topology = ServeTopology::Tunnel;
        cfg.serve.advertise_host = "host.example".into();
        assert_eq!(
            secure_control_origin(&cfg, &db, 10_000).unwrap(),
            Err(OriginMiss::NoLiveEndpoint)
        );
    }

    #[test]
    fn plaintext_topology_is_an_ineligible_topology_miss() {
        let temp = tempfile::tempdir().unwrap();
        let db = serving_db(&temp.path().join("db.sqlite"), 10_000);
        match secure_control_origin(&Config::default(), &db, 10_000).unwrap() {
            Err(OriginMiss::IneligibleTopology(reason)) => {
                assert!(reason.contains("tls-terminated") && reason.contains("tunnel"));
            }
            other => panic!("expected an ineligible-topology miss, got {other:?}"),
        }
    }

    #[test]
    fn differing_live_origins_stay_a_hard_error_not_a_miss() {
        let rows = [
            daemon_row("/state", 41, "https://one.example", 10_000),
            daemon_row("/state", 42, "https://two.example", 10_000),
        ];
        assert!(select_control_origin(&rows, &scopes(), "https", 10_000, |_| true).is_err());
    }

    #[test]
    fn miss_retires_grants_removes_the_file_and_mints_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let at_ms = 10_000;
        let db = Db::open_at(&temp.path().join("db.sqlite")).unwrap();
        let provider = provider("sprites", "SPRITES_ACCOUNT_A");
        let owner = provider_owner_label(&provider, "sandbox-a");
        let stale = put_route_token(&db, owner, "/remote/miss-a", at_ms);
        let other_owner = put_route_token(&db, "older-owner".into(), "/remote/miss-a", at_ms);
        let neighbor = put_route_token(&db, "neighbor".into(), "/remote/neighbor", at_ms);
        let pairings_before = db.pairings().unwrap().len();
        let removed = std::cell::Cell::new(false);
        let owner_revoked = std::cell::Cell::new(false);

        retire_for_miss(
            &db,
            "/remote/miss-a",
            &OriginMiss::NoLiveEndpoint,
            at_ms + 1,
            || {
                owner_revoked.set(true);
                revoke_owner(&db, &provider, "sandbox-a", at_ms + 1)
            },
            || {
                removed.set(true);
                Ok(())
            },
        )
        .unwrap();

        assert!(removed.get(), "the credential file removal path must run");
        assert!(owner_revoked.get(), "owner grants must be revoked");
        assert_eq!(
            db.pairings().unwrap().len(),
            pairings_before,
            "a miss never mints"
        );
        assert!(thegn_svc::control::auth::verify(&db, &stale.token, at_ms + 2).is_none());
        assert!(thegn_svc::control::auth::verify(&db, &other_owner.token, at_ms + 2).is_none());
        assert!(thegn_svc::control::auth::verify(&db, &neighbor.token, at_ms + 2).is_some());
    }

    #[test]
    fn miss_propagates_a_failed_file_removal() {
        let temp = tempfile::tempdir().unwrap();
        let db = Db::open_at(&temp.path().join("db.sqlite")).unwrap();
        let result = retire_for_miss(
            &db,
            "/remote/miss-b",
            &OriginMiss::IneligibleTopology("plaintext".into()),
            10_000,
            || Ok(0),
            || anyhow::bail!("simulated removal failure"),
        );
        assert!(result.is_err());
    }

    #[test]
    fn unavailable_notice_is_once_per_worktree_per_process() {
        let worktree = "/remote/notice-dedup-unique";
        assert!(first_miss_for(worktree));
        assert!(!first_miss_for(worktree));
        assert!(first_miss_for("/remote/notice-dedup-other"));
    }

    #[test]
    fn equal_sandbox_ids_in_different_provider_accounts_are_isolated() {
        let temp = tempfile::tempdir().unwrap();
        let at_ms = 10_000;
        let db = serving_db(&temp.path().join("db.sqlite"), at_ms);
        let mut cfg = Config::default();
        cfg.serve.topology = ServeTopology::Tunnel;
        cfg.serve.advertise_host = "host.example".into();
        cfg.serve.advertise_port = 8443;
        let account_a = provider("sprites", "SPRITES_ACCOUNT_A");
        let account_b = provider("sprites", "SPRITES_ACCOUNT_B");

        let a = rotate_credential(&cfg, &db, &account_a, "same-id", "/remote/a", at_ms).unwrap();
        let b =
            rotate_credential(&cfg, &db, &account_b, "same-id", "/remote/b", at_ms + 1).unwrap();
        assert_ne!(
            provider_owner_label(&account_a, "same-id"),
            provider_owner_label(&account_b, "same-id")
        );
        assert_eq!(
            revoke_owner(&db, &account_a, "same-id", at_ms + 2).unwrap(),
            1
        );
        assert!(thegn_svc::control::auth::verify(&db, &a.token, at_ms + 3).is_none());
        assert!(thegn_svc::control::auth::verify(&db, &b.token, at_ms + 3).is_some());
    }

    #[test]
    fn provider_account_change_retires_prior_worktree_grant_only() {
        let temp = tempfile::tempdir().unwrap();
        let at_ms = 10_000;
        let db = serving_db(&temp.path().join("db.sqlite"), at_ms);
        let mut cfg = Config::default();
        cfg.serve.topology = ServeTopology::Tunnel;
        cfg.serve.advertise_host = "host.example".into();
        cfg.serve.advertise_port = 8443;
        let old_account = provider("sprites", "SPRITES_ACCOUNT_A");
        let new_account = provider("sprites", "SPRITES_ACCOUNT_B");

        let old =
            rotate_credential(&cfg, &db, &old_account, "same-id", "/remote/a", at_ms).unwrap();
        let neighbor =
            rotate_credential(&cfg, &db, &old_account, "other-id", "/remote/b", at_ms + 1).unwrap();
        let replacement =
            rotate_credential(&cfg, &db, &new_account, "same-id", "/remote/a", at_ms + 2).unwrap();
        let replacement_origin = replacement.origin.clone();
        let replacement_token = replacement.token.clone();
        rotate_verified(
            &db,
            replacement,
            |_| Ok(()),
            || Ok(Some((replacement_origin, replacement_token.clone()))),
            |except_pairing_id| {
                retire_other_grants(
                    &db,
                    "/remote/a",
                    &provider_owner_label(&new_account, "same-id"),
                    Some("route-to-host:legacy"),
                    except_pairing_id,
                    at_ms + 3,
                )
            },
        )
        .unwrap();

        assert!(thegn_svc::control::auth::verify(&db, &old.token, at_ms + 3).is_none());
        assert!(thegn_svc::control::auth::verify(&db, &replacement_token, at_ms + 4).is_some());
        assert!(
            thegn_svc::control::auth::verify(&db, &neighbor.token, at_ms + 3).is_some(),
            "account migration must not revoke another worktree"
        );
    }

    #[test]
    fn account_inventory_cleanup_does_not_cross_account_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let db = Db::open_at(&temp.path().join("db.sqlite")).unwrap();
        let old_account = provider("sprites", "SPRITES_ACCOUNT_A");
        let new_account = provider("sprites", "SPRITES_ACCOUNT_B");
        let old = put_route_token(
            &db,
            provider_owner_label(&old_account, "same-id"),
            "/remote/a",
            10_000,
        );

        // This is the safe policy used by `revoke_for_sandbox(..., None)`:
        // after an account-ref change, current inventory controls a different
        // provider account even when it happens to expose the same sandbox id.
        assert_eq!(
            revoke_owner(&db, &new_account, "same-id", 10_001).unwrap(),
            0
        );
        assert!(thegn_svc::control::auth::verify(&db, &old.token, 10_002).is_some());
        assert_eq!(
            revoke_worktree_grants(&db, "/remote/a", None, 10_003).unwrap(),
            1,
            "durable worktree teardown remains authoritative across account changes"
        );
    }

    #[test]
    fn source_prefix_contains_only_path_and_fail_closed_marker() {
        let prefix = source_prefix("/host/worktree-a");
        assert!(prefix.contains("THEGN_REMOTE_ENV=1"));
        assert!(prefix.contains(CREDENTIAL_DIR));
        assert!(!prefix.contains("/host/worktree-a"));
        assert!(!prefix.contains("THEGN_CONTROL_TOKEN="));
        assert!(!prefix.contains(". \"$HOME"));
    }

    #[test]
    fn ssh_owners_and_files_are_isolated_per_account_host_and_worktree() {
        let a = ssh_target("alice@build.example");
        let b = ssh_target("bob@build.example");
        assert_ne!(
            ssh_owner_label(&a, "/host/worktree-a"),
            ssh_owner_label(&a, "/host/worktree-b")
        );
        assert_ne!(
            ssh_owner_label(&a, "/host/worktree-a"),
            ssh_owner_label(&b, "/host/worktree-a")
        );
        assert_ne!(
            credential_path("/host/worktree-a"),
            credential_path("/host/worktree-b")
        );
        assert!(!credential_path("/host/worktree-a").contains("/host/worktree-a"));
    }

    #[test]
    fn ssh_target_change_retires_prior_worktree_grant_only() {
        let temp = tempfile::tempdir().unwrap();
        let db = Db::open_at(&temp.path().join("db.sqlite")).unwrap();
        let at_ms = 10_000;
        let old_target = ssh_target("alice@old-build.example");
        let new_target = ssh_target("alice@new-build.example");
        let old = put_route_token(
            &db,
            ssh_owner_label(&old_target, "/host/worktree-a"),
            "/host/worktree-a",
            at_ms,
        );
        let neighbor = put_route_token(
            &db,
            ssh_owner_label(&old_target, "/host/worktree-b"),
            "/host/worktree-b",
            at_ms + 1,
        );

        assert_ne!(
            ssh_owner_label(&old_target, "/host/worktree-a"),
            ssh_owner_label(&new_target, "/host/worktree-a")
        );
        assert_eq!(
            revoke_worktree_grants(&db, "/host/worktree-a", None, at_ms + 2).unwrap(),
            1
        );
        assert!(thegn_svc::control::auth::verify(&db, &old.token, at_ms + 3).is_none());
        assert!(
            thegn_svc::control::auth::verify(&db, &neighbor.token, at_ms + 3).is_some(),
            "SSH target migration must not revoke another worktree"
        );
    }

    #[test]
    fn credential_parser_accepts_only_two_bounded_lines() {
        assert_eq!(
            parse_credential_response(
                "banner\n__THEGN_ROUTE_V1__\nhttps://o\ntok\n__THEGN_ROUTE_END__\n"
            )
            .unwrap(),
            Some(("https://o".into(), "tok".into()))
        );
        assert_eq!(
            parse_credential_response(
                "__THEGN_ROUTE_V1__\nhttps://o\ntok\n__THEGN_ROUTE_END__\nprofile warning\n"
            )
            .unwrap(),
            Some(("https://o".into(), "tok".into()))
        );
        assert!(
            parse_credential_response(
                "__THEGN_ROUTE_V1__\nhttps://o\ntok\njunk\n__THEGN_ROUTE_END__\n"
            )
            .is_err()
        );
        for payload in [
            "https://o\ntok\nextra\n".to_string(),
            "https://o\ntok".to_string(),
            "https://o\r\ntok\r\n".to_string(),
            "\n\ntok\n".to_string(),
            format!("{}\ntok\n", "o".repeat(CREDENTIAL_LINE_MAX + 1)),
            format!("{}\n", "x".repeat(CREDENTIAL_READ_CAP + 1)),
        ] {
            let response = format!("__THEGN_ROUTE_V1__\n{payload}__THEGN_ROUTE_END__\n");
            assert!(
                parse_credential_response(&response).is_err(),
                "accepted malformed payload with {} bytes",
                payload.len()
            );
        }
    }

    #[test]
    fn ssh_credential_parser_skips_a_non_utf8_banner() {
        let mut response = b"Willkommen \xe0 bord\n".to_vec();
        response.extend_from_slice(b"__THEGN_ROUTE_V1__\nhttps://o\ntok\n__THEGN_ROUTE_END__\n");
        assert_eq!(
            parse_credential_bytes(&response).unwrap(),
            Some(("https://o".into(), "tok".into()))
        );
        let bad_payload = b"__THEGN_ROUTE_V1__\nhttps://o\nt\xffk\n__THEGN_ROUTE_END__\n";
        assert!(parse_credential_bytes(bad_payload).is_err());
        assert!(parse_credential_bytes(b"\xe0 no marker\n").is_err());
    }

    #[test]
    fn install_scripts_use_mktemp_not_the_pid() {
        for script in [
            provider_install_script("/host/worktree-a"),
            ssh_install_script("/host/worktree-a"),
        ] {
            assert!(script.contains("mktemp \"$p.tmp.XXXXXX\""));
            assert!(!script.contains("$$"));
        }
    }

    #[test]
    fn read_scripts_cap_the_remote_read() {
        let script = read_script("/host/worktree-a");
        assert!(script.contains("head -c 4097"));
        assert!(script.contains("__THEGN_ROUTE_END__"));
        assert!(!script.contains("cat --"));
    }

    #[test]
    fn near_expiry_credential_is_not_reused() {
        let temp = tempfile::tempdir().unwrap();
        let db = Db::open_at(&temp.path().join("db.sqlite")).unwrap();
        let target = ssh_target("alice@build.example");
        let owner = ssh_owner_label(&target, "/host/worktree-a");
        let at_ms = 10_000;
        let mint = |expires_at| {
            thegn_svc::control::auth::mint(
                TokenKind::Control,
                ScopeSet::of(&[Scope::MergeAdd]),
                &RouteToHostTokenBinding {
                    owner: owner.clone(),
                    worktree: "/host/worktree-a".into(),
                }
                .label(),
                None,
                Some(expires_at),
                at_ms,
            )
        };
        let near = mint(at_ms + MIN_REMAINING_MS - 1);
        let safe = mint(at_ms + MIN_REMAINING_MS + 1_000);
        db.put_pairing(&near.row).unwrap();
        db.put_pairing(&safe.row).unwrap();

        let installed = |token: String| Some(("https://control.example".into(), token));
        assert!(
            reusable_credential(
                &db,
                &owner,
                "/host/worktree-a",
                "https://control.example",
                installed(near.token),
                at_ms,
            )
            .unwrap()
            .is_none()
        );
        assert!(
            reusable_credential(
                &db,
                &owner,
                "/host/worktree-a",
                "https://control.example",
                installed(safe.token),
                at_ms,
            )
            .unwrap()
            .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn bounded_ssh_run_caps_output_and_deadline() {
        let mut exits = Command::new("/bin/sh");
        exits.args(["-c", "exit 44"]);
        assert_eq!(
            run_ssh_bounded(exits, Duration::from_secs(2)).unwrap().0,
            Some(44)
        );

        let mut noisy = Command::new("/bin/sh");
        noisy.args(["-c", "head -c 4300 /dev/zero"]);
        let cap_error = run_ssh_bounded(noisy, Duration::from_secs(2)).unwrap_err();
        assert!(cap_error.to_string().contains("output over 4160 bytes"));

        let mut sleeper = Command::new("/bin/sh");
        sleeper.args(["-c", "sleep 5"]);
        let started = std::time::Instant::now();
        let timeout_error = run_ssh_bounded(sleeper, Duration::from_millis(200)).unwrap_err();
        assert!(timeout_error.to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn ssh_install_is_bounded_by_a_deadline() {
        let credential = RouteCredential {
            origin: "https://control.example".into(),
            token: "tg_1_token".into(),
            pairing_id: "public-id".into(),
        };
        // A remote that reads the credential and then stalls (hung $HOME,
        // dead connection) must not hold the lifecycle locks forever.
        let mut stalled = Command::new("/bin/sh");
        stalled.args(["-c", "read a; read b; sleep 5"]);
        let started = std::time::Instant::now();
        let error =
            stream_credential_within(stalled, &credential, Duration::from_millis(200)).unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(5));

        let mut rejects = Command::new("/bin/sh");
        rejects.args(["-c", "read a; exit 65"]);
        let error =
            stream_credential_within(rejects, &credential, Duration::from_secs(5)).unwrap_err();
        assert!(error.to_string().contains("exit 65"), "{error:#}");
    }

    #[cfg(unix)]
    #[test]
    fn ssh_install_waits_for_stdin_eof_before_publishing() {
        let temp = tempfile::tempdir().unwrap();
        let credential = RouteCredential {
            origin: "https://control.example".into(),
            token: "tg_1_token".into(),
            pairing_id: "public-id".into(),
        };
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(ssh_install_script("/host/worktree-a"));
        command.envs(thegn_core::testenv::state_env_for(
            thegn_core::sandbox_backend::host_os(),
            temp.path(),
        ));

        stream_credential_within(command, &credential, Duration::from_secs(5))
            .expect("install succeeds after consuming stdin through EOF");

        let installed = temp.path().join(credential_path("/host/worktree-a"));
        assert_eq!(
            std::fs::read_to_string(installed).unwrap(),
            "https://control.example\ntg_1_token\n"
        );
    }

    #[test]
    fn valid_ssh_credential_is_reused_without_revoking_live_panes() {
        let temp = tempfile::tempdir().unwrap();
        let db = Db::open_at(&temp.path().join("db.sqlite")).unwrap();
        let target = ssh_target("alice@build.example");
        let owner = ssh_owner_label(&target, "/host/worktree-a");
        let minted = thegn_svc::control::auth::mint(
            TokenKind::Control,
            ScopeSet::of(&[Scope::MergeAdd]),
            &RouteToHostTokenBinding {
                owner: owner.clone(),
                worktree: "/host/worktree-a".into(),
            }
            .label(),
            None,
            Some(10_000 + MIN_REMAINING_MS + 10_000),
            10_000,
        );
        db.put_pairing(&minted.row).unwrap();

        let reused = reusable_credential(
            &db,
            &owner,
            "/host/worktree-a",
            "https://control.example",
            Some(("https://control.example".into(), minted.token.clone())),
            10_001,
        )
        .unwrap()
        .expect("matching installed credential is reusable");
        assert_eq!(reused.pairing_id, minted.row.pairing_id);
        assert!(thegn_svc::control::auth::verify(&db, &minted.token, 10_002).is_some());
        assert!(
            reusable_credential(
                &db,
                &owner,
                "/host/worktree-b",
                "https://control.example",
                Some(("https://control.example".into(), minted.token)),
                10_001,
            )
            .unwrap()
            .is_none(),
            "a worktree-bound token is never reusable by its neighbor"
        );
    }

    #[test]
    fn valid_provider_reattach_credential_is_reused_and_duplicates_are_retired() {
        let temp = tempfile::tempdir().unwrap();
        let db = Db::open_at(&temp.path().join("db.sqlite")).unwrap();
        let provider = provider("sprites", "SPRITES_ACCOUNT_A");
        let owner = provider_owner_label(&provider, "sandbox-a");
        let mint = |at_ms| {
            thegn_svc::control::auth::mint(
                TokenKind::Control,
                ScopeSet::of(&[Scope::MergeAdd]),
                &RouteToHostTokenBinding {
                    owner: owner.clone(),
                    worktree: "/host/worktree-a".into(),
                }
                .label(),
                None,
                Some(10_000 + MIN_REMAINING_MS + 10_000),
                at_ms,
            )
        };
        let installed = mint(10_000);
        let duplicate = mint(10_001);
        db.put_pairing(&installed.row).unwrap();
        db.put_pairing(&duplicate.row).unwrap();

        let reused = reusable_credential(
            &db,
            &owner,
            "/host/worktree-a",
            "https://control.example",
            Some(("https://control.example".into(), installed.token.clone())),
            10_002,
        )
        .unwrap()
        .expect("reattach reuses the credential already exported by live panes");
        assert_eq!(reused.pairing_id, installed.row.pairing_id);
        assert_eq!(
            revoke_owner_label(&db, &owner, None, Some(&reused.pairing_id), 10_003).unwrap(),
            1
        );
        assert!(thegn_svc::control::auth::verify(&db, &installed.token, 10_004).is_some());
        assert!(thegn_svc::control::auth::verify(&db, &duplicate.token, 10_004).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn ssh_install_streams_secret_off_argv_into_owner_only_atomic_file() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let worktree = "/host/worktree-a";
        let credential = RouteCredential {
            origin: "https://control.example".into(),
            token: "tg_1_secret-must-not-be-in-argv".into(),
            pairing_id: "public-id".into(),
        };
        let script = ssh_install_script(worktree);
        assert!(!script.contains(&credential.origin));
        assert!(!script.contains(&credential.token));
        assert!(!script.contains(worktree));

        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", &script])
            .envs(thegn_core::testenv::state_env_all(temp.path()));
        assert!(!format!("{command:?}").contains(&credential.token));
        stream_credential(command, &credential).unwrap();

        let installed = temp.path().join(credential_path(worktree));
        assert_eq!(
            std::fs::read_to_string(&installed).unwrap(),
            format!("{}\n{}\n", credential.origin, credential.token)
        );
        assert_eq!(
            std::fs::metadata(&installed).unwrap().permissions().mode() & 0o077,
            0,
            "credential file must be owner-only"
        );
        assert!(
            std::fs::read_dir(installed.parent().unwrap())
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".tmp.")),
            "atomic-install temp file was cleaned"
        );
    }
}
