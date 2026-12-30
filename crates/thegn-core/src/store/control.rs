//! Control-plane registry seam: running pane daemons, session leases, and
//! pairing credentials (v40; see `crate::db_control` for the SQLite impl).
//!
//! git stays the source of truth for worktrees; these tables are pure
//! cache/coordination state — a daemon registers itself so clients can discover
//! and attach, leases record the grace period that keeps a detached session's
//! PTY warm, and pairings hold the **hashed** scoped tokens thin clients redeem.

use anyhow::Result;

/// A running pane daemon, registered so clients can discover and attach.
/// `endpoint` is the unix control socket; `tcp_addr` is the actual TCP listener
/// while `control_origin` is the canonical client-facing HTTP(S) origin after
/// advertise overrides. Both are set only while `thegn serve` is active. All
/// times are unix **ms**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonRow {
    pub daemon_id: String,
    pub pid: i64,
    /// Scope key: the canonicalized state dir this daemon serves (one daemon
    /// per `$XDG_STATE_HOME/thegn`).
    pub scope: String,
    /// Unix control-socket path.
    pub endpoint: String,
    /// `host:port` while serve mode listens for remote clients, else `None`.
    pub tcp_addr: Option<String>,
    /// Public HTTP(S) origin clients should dial. This can differ from
    /// `tcp_addr` when TLS terminates or a trusted tunnel fronts loopback.
    pub control_origin: Option<String>,
    pub hostname: String,
    pub version: String,
    pub started_at: i64,
    pub heartbeat_at: i64,
}

impl DaemonRow {
    /// Whether the process behind **another** daemon's row (its `pid`) is
    /// still running, as seen by the process `own_pid`. A reused pid is not
    /// proof of life: after a hard stop a restarted container can hand the new
    /// daemon its predecessor's pid, and the new daemon owns the control
    /// socket, so a different daemon registered under `own_pid` is gone
    /// (THE-4631). Do not ask this about the caller's own row.
    pub fn other_process_alive(pid: i64, own_pid: u32, pid_alive: impl Fn(i64) -> bool) -> bool {
        pid != i64::from(own_pid) && pid_alive(pid)
    }
}

/// A session lease: `kind = "attached"` while a client holds the session
/// (`expires_at` is `NULL` — it lives until detach), `kind = "relay"` for the
/// grace period keeping a detached session's PTY warm (`expires_at` set).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRow {
    pub lease_id: i64,
    pub session_id: String,
    pub daemon_id: String,
    /// The holding client for `attached` leases; `None` for `relay`.
    pub client_id: Option<String>,
    pub kind: String,
    pub created_at: i64,
    pub expires_at: Option<i64>,
}

/// A pairing credential. `kind = "code"` is the single-use secret embedded in a
/// pairing URL; redeeming it mints a `kind = "token"` row (the long-lived scoped
/// bearer credential, `parent_id` pointing back at the code). Only the sha-256
/// hex of the secret half is stored — never plaintext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingRow {
    /// The token's public id half (lookup key; safe to log).
    pub pairing_id: String,
    pub kind: String,
    pub token_hash: String,
    /// [`crate::control::ScopeSet`] in csv form, e.g. `"read,git"`.
    pub scope: String,
    /// User-level view topics granted to the token minted from this pairing.
    pub allow_topics: Vec<String>,
    pub label: String,
    pub parent_id: Option<String>,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub redeemed_at: Option<i64>,
    /// A `token` row authorizes requests only once approved. Auto-approve
    /// pairing sets this at mint time; `[serve] require_approval` parks it
    /// `NULL` until an in-app / `thegn pair approve` decision.
    pub approved_at: Option<i64>,
    pub revoked_at: Option<i64>,
    /// `None` for an ordinary token; `Some("phone")` for a device token (v136).
    pub device_kind: Option<String>,
    /// Device policy JSON, stored verbatim. `None` for ordinary tokens (v136).
    pub device_policy: Option<String>,
    /// The iroh endpoint id this token is bound to, when present (v136).
    pub bound_peer: Option<String>,
}

/// Durable, secret-free progress for publishing a route-to-host token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteCredentialState {
    Pending,
    Verified,
    Active,
    Retiring,
}

impl RouteCredentialState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Verified => "verified",
            Self::Active => "active",
            Self::Retiring => "retiring",
        }
    }

    pub(crate) fn parse(value: &str) -> rusqlite::Result<Self> {
        match value {
            "pending" => Ok(Self::Pending),
            "verified" => Ok(Self::Verified),
            "active" => Ok(Self::Active),
            "retiring" => Ok(Self::Retiring),
            _ => Err(rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("unknown route credential state: {value}"),
                )),
            )),
        }
    }
}

/// A route credential publication operation. It contains no bearer material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteCredentialRotation {
    pub operation_id: String,
    pub owner: String,
    pub worktree: String,
    pub generation: String,
    pub predecessor_pairing_id: Option<String>,
    pub successor_pairing_id: Option<String>,
    pub state: RouteCredentialState,
    pub updated_at: i64,
}

/// Daemon registry + session leases + pairings — the control-plane store.
///
/// Sync like every store seam (`thegn-core` carries no tokio); the daemon
/// and clients call it off their hot paths. `now_ms` is always injected so the
/// time-dependent queries stay deterministic under test.
///
/// It extends [`super::IdempotencyStore`]: the control API keeps its durable
/// idempotency rows in the same database as its pairings (a key is scoped to a
/// pairing and deleted with it), so the one `Arc<Mutex<dyn ControlStore>>` the
/// HTTP layer holds is all R1b needs.
pub trait ControlStore: super::IdempotencyStore {
    /// `(worktree, repo_root)` for registered worktrees with a non-empty root.
    /// Device workspace fences resolve against this registry.
    fn worktree_repo_roots(&self) -> Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }

    // --- daemon registry ---
    /// Register (or replace, keyed by `daemon_id`) a running daemon.
    fn put_daemon(&self, row: &DaemonRow) -> Result<()>;
    fn daemons(&self) -> Result<Vec<DaemonRow>>;
    /// Every registry row whose `scope` equals `scope` (any heartbeat), oldest start first.
    /// This read is unbounded; startup paths use [`Self::daemons_in_scope_newest`] (THE-295).
    fn daemons_in_scope(&self, scope: &str) -> Result<Vec<DaemonRow>>;
    /// The newest `limit` registry rows of `scope` (largest heartbeat first, then newest insert), read through `idx_daemons_scope_heartbeat` with `LIMIT` so a flooded scope is never materialised (THE-295).
    fn daemons_in_scope_newest(&self, scope: &str, limit: usize) -> Result<Vec<DaemonRow>>;
    /// Up to `limit` rows in `scope` older than `heartbeat_before`, oldest first (THE-295).
    fn expired_daemons_in_scope(
        &self,
        scope: &str,
        heartbeat_before: i64,
        limit: usize,
    ) -> Result<Vec<DaemonRow>>;
    fn del_daemon(&self, daemon_id: &str) -> Result<()>;
    fn touch_daemon_heartbeat(&self, daemon_id: &str, now_ms: i64) -> Result<()>;
    /// Daemons for `scope` whose heartbeat is within `ttl_ms` of `now_ms` — the
    /// discovery query clients attach through.
    fn live_daemons(&self, scope: &str, now_ms: i64, ttl_ms: i64) -> Result<Vec<DaemonRow>>;
    /// The single freshest live daemon for `scope` (largest heartbeat, then the
    /// latest start, then the largest id), read with `LIMIT 1` so discovery never
    /// materialises the whole registry. Same liveness rule as [`Self::live_daemons`].
    fn freshest_live_daemon(
        &self,
        scope: &str,
        now_ms: i64,
        ttl_ms: i64,
    ) -> Result<Option<DaemonRow>>;

    // --- session leases ---
    /// Open a lease; returns its rowid.
    fn put_lease(
        &self,
        session_id: &str,
        daemon_id: &str,
        client_id: Option<&str>,
        kind: &str,
        expires_at: Option<i64>,
        now_ms: i64,
    ) -> Result<i64>;
    fn leases(&self, daemon_id: &str) -> Result<Vec<LeaseRow>>;
    fn refresh_lease(&self, lease_id: i64, expires_at: i64) -> Result<()>;
    fn release_lease(&self, lease_id: i64) -> Result<()>;
    /// Release every lease for a session (attach cancels its relay lease).
    fn release_session_leases(&self, session_id: &str) -> Result<()>;
    /// Delete-and-return the expired relay leases for `daemon_id` — the daemon
    /// reaps the returned sessions' PTYs.
    fn reap_expired_leases(&self, daemon_id: &str, now_ms: i64) -> Result<Vec<LeaseRow>>;
    /// Boot-time sweep: drop every lease owned by `daemon_id` (a restarted
    /// daemon's PTYs died with the old process, so its leases are meaningless).
    fn clear_daemon_leases(&self, daemon_id: &str) -> Result<()>;

    // --- pairings ---
    fn put_pairing(&self, row: &PairingRow) -> Result<()>;
    fn pairings(&self) -> Result<Vec<PairingRow>>;
    /// One pairing row (any kind or state) by its public id, read by primary
    /// key so a lookup never materialises the whole pairings table.
    fn pairing_by_id(&self, pairing_id: &str) -> Result<Option<PairingRow>>;
    /// Parked token lookup by primary key for the pending-approval response.
    fn pending_pairing(&self, pairing_id: &str, now_ms: i64) -> Result<Option<PairingRow>>;
    /// Pairing-code lookup by primary key before its atomic single-use redeem.
    fn pairing_code(&self, pairing_id: &str) -> Result<Option<PairingRow>>;
    /// Live-token lookup by public id for request auth: `kind = "token"`,
    /// approved, unrevoked, unexpired at `now_ms`. The caller compares the
    /// secret hash.
    fn pairing_for_auth(&self, pairing_id: &str, now_ms: i64) -> Result<Option<PairingRow>>;
    /// Approve a parked `token` row (the `[serve] require_approval` flow).
    /// Only an unexpired, unrevoked, not-yet-approved `kind = "token"` row
    /// moves; `Ok(false)` when nothing matched (missing id, revoked, already
    /// approved, a `code` row, or expired at `now_ms`).
    fn approve_pairing(&self, pairing_id: &str, now_ms: i64) -> Result<bool>;
    /// Atomic single-use redeem of a `kind = "code"` row: returns it iff it was
    /// live (unexpired, unrevoked) and unredeemed, marking `redeemed_at` in the
    /// same UPDATE so a racing second redeem gets `None` (no TOCTOU).
    fn redeem_pairing_code(&self, pairing_id: &str, now_ms: i64) -> Result<Option<PairingRow>>;
    /// Give the parked phone token redeemed from code `code_id` a new secret
    /// hash and expiry, so the endpoint that lost the first reply can redeem
    /// again. The row keeps its id and label; the previous secret stops
    /// matching in the same UPDATE. `Ok(None)` unless the code is live
    /// (unexpired at `now_ms`, unrevoked) and its token is bound to `peer`,
    /// unapproved and unrevoked.
    fn replace_parked_phone_token(
        &self,
        code_id: &str,
        peer: &str,
        token_hash: &str,
        expires_at: Option<i64>,
        now_ms: i64,
    ) -> Result<Option<PairingRow>>;
    /// Revoke a pairing. `Ok(false)` when nothing matched (missing id or
    /// already revoked); revocation stays idempotent for callers that ignore it.
    fn revoke_pairing(&self, pairing_id: &str, now_ms: i64) -> Result<bool>;
    /// Move a live pairing's `expires_at` (the Lead or device token's sliding
    /// refresh). Only an unrevoked row moves; `Ok(false)` otherwise.
    fn slide_pairing_expiry(&self, pairing_id: &str, expires_at: i64) -> Result<bool>;

    // --- route credential publication ---
    fn put_route_credential_rotation(&self, row: &RouteCredentialRotation) -> Result<()>;
    fn route_credential_rotations(&self) -> Result<Vec<RouteCredentialRotation>>;
    fn delete_route_credential_rotation(&self, operation_id: &str) -> Result<()>;
    /// Bind an unrevoked `kind = "token"` row to `peer`, only while its
    /// `bound_peer` is still NULL. Returns `Ok(false)` for a missing, revoked,
    /// non-token or already-bound row; it never overwrites a bound peer.
    fn bind_pairing_peer(&self, pairing_id: &str, peer: &str) -> Result<bool>;
    /// Whether a live token row (approved, unrevoked, unexpired at `now_ms`) is bound to
    /// iroh endpoint `peer` (THE-4101).
    fn has_live_bound_peer(&self, peer: &str, now_ms: i64) -> Result<bool>;
}
