//! Token auth for the control API: minting, hashing, and per-request
//! verification against the `pairings` store.
//!
//! The pure format/scope decisions live in `thegn_core::control` (tested
//! under the coverage gate); this layer adds the two things core deliberately
//! doesn't have — a CSPRNG and a hasher. Stored form is `sha256(secret)` hex:
//! the secrets are 256-bit CSPRNG output, so a fast hash already makes a DB
//! leak useless (argon2 would add per-request latency + a dependency to
//! defend low-entropy inputs we never store). Comparison is constant-time.

use std::fmt::Write as _;
use thegn_core::control::{
    ScopeSet, TOKEN_ID_HEX, TOKEN_SECRET_HEX, TokenKind, format_token, parse_token,
};
use thegn_core::store::{ControlStore, PairingRow};

use crate::ipc::PeerIdentity;

/// The authenticated caller adapters attach to a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthCtx {
    /// The token's public id (`pairings.pairing_id`) — safe to log.
    pub pairing_id: String,
    pub label: String,
    pub scopes: ScopeSet,
    /// Parsed device authorization carried by a paired device credential.
    pub device: Option<DeviceCtx>,
    /// The caller is the Lead ([`thegn_core::lead_confine`]): set only at
    /// authentication time, from a non-device pairing label or listener. No
    /// request field reaches it; device credentials are never Lead-confined.
    pub lead_confined: bool,
    /// User-level view topics this pairing may read. The local owner is
    /// unrestricted ([`AuthCtx::is_local_owner`]).
    pub allow_topics: Vec<String>,
    /// `Some(capability id)` for an in-process dispatch the push inbox admitted
    /// on behalf of a REMOTE sender ([`AuthCtx::admitted`]). It is set only by
    /// [`AuthCtx::admitted`], from the transport-owned request extension, and
    /// travels with the ctx so no handler has to remember to consult a
    /// separate header: such a caller is never the local owner.
    pub(crate) admitted: Option<String>,
    /// The transport verified that this request comes from the daemon's own
    /// user on this machine, whether or not it also presented a token. Set for
    /// each request at authentication, never stored. It grants no scope: see
    /// [`AuthCtx::composes_launches_here`].
    pub(crate) same_user_peer: bool,
}

/// The device policy and transport peer bound when the pairing was redeemed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCtx {
    pub policy: thegn_core::device_policy::DevicePolicy,
    pub bound_peer: Option<String>,
}

/// `pairing_id` carried by [`AuthCtx::local_admin`]. Minted token ids are
/// 16 lowercase hex digits, so no stored credential can ever equal it.
pub const LOCAL_PAIRING_ID: &str = "local";

impl AuthCtx {
    /// TRANSPORT locality: this caller arrived over a local transport and
    /// carries no stored pairing (there is no row to revoke or expire). It is
    /// true for the owner AND for an in-process dispatch admitted on behalf of
    /// a remote sender, so it answers "is there a credential row to
    /// re-verify?", never "is this the owner?". Every entitlement (whole vs
    /// redacted, user-level topics, caps and rate-limit exemptions, ...) asks
    /// [`Self::is_local_owner`] instead; `control_locality_ratchet_tests`
    /// pins the sites that may still use this one.
    pub fn is_local(&self) -> bool {
        self.pairing_id == LOCAL_PAIRING_ID
    }

    /// OWNERSHIP: this is the machine's own operator (the unix-socket peer
    /// with the daemon's uid, or the owner's in-process handle), not an
    /// in-process dispatch admitted on behalf of a remote sender. The one
    /// predicate every entitlement keyed on "the caller is the local admin"
    /// goes through.
    pub fn is_local_owner(&self) -> bool {
        self.is_local() && self.admitted.is_none()
    }

    /// Whether a launch this caller composed was composed on this machine, by
    /// this user: its paths are paths here, and its claims about them can be
    /// true. Unlike [`Self::is_local_owner`] this holds for a same-user peer
    /// that authenticates with a token. It is not an entitlement: scopes still
    /// decide what the caller may do. A dispatch admitted for a remote sender
    /// never qualifies.
    pub fn composes_launches_here(&self) -> bool {
        self.same_user_peer && self.admitted.is_none()
    }

    /// Whether this principal may read a registered user-level view topic.
    pub fn allows_user_topic(&self, topic: &str) -> bool {
        self.is_local_owner()
            || self
                .allow_topics
                .iter()
                .any(|allowed| allowed == "*" || allowed == topic)
    }

    /// The identity namespace that owns this caller's attach subscriptions and
    /// idempotency records. A local peer is [`super::LOCAL_PRINCIPAL`]; a token
    /// is `t:<pairing id>`, so no remote caller can ever name the local
    /// namespace. A Lead-confined caller is `l:<pairing id>`: the same token
    /// seen through the Lead's confinement is a different policy, so a stored
    /// reply recorded unconfined is never replayed to it (and vice versa).
    pub fn principal(&self) -> String {
        if let Some(capability) = &self.admitted {
            // An admitted dispatch is a different principal from the owner and
            // from every token: it must never share the owner's attach
            // subscriptions or idempotency records.
            format!("a:{capability}")
        } else if self.is_local() {
            super::LOCAL_PRINCIPAL.to_string()
        } else if self.lead_confined {
            format!("l:{}", self.pairing_id)
        } else {
            format!("t:{}", self.pairing_id)
        }
    }

    /// A transport-authenticated local peer (`[serve] local_admin`): full
    /// access, with no token row behind it.
    pub fn local_admin() -> Self {
        AuthCtx {
            pairing_id: "local".into(),
            label: "local unix-socket peer".into(),
            scopes: ScopeSet::parse("admin"),
            device: None,
            lead_confined: false,
            allow_topics: vec!["*".into()],
            admitted: None,
            same_user_peer: true,
        }
    }

    /// The caller for an in-process dispatch the push inbox admitted on
    /// behalf of a REMOTE sender: exactly the one capability it was admitted
    /// for, at that capability's scope, and nothing else.
    ///
    /// - `scopes` is the catalog scope of `capability` alone (the same
    ///   `capability::scope_of` the admission judged), empty for an unknown id
    ///   and never `admin` (the inbox's unconditional admin deny, repeated
    ///   here so a direct call cannot widen it);
    /// - `allow_topics` is empty: user-level view topics are refused unless
    ///   an admission itself names them (none does today);
    /// - [`Self::is_local_owner`] is false, so every ownership entitlement
    ///   (full Info report, the notification inbox, cap and rate-limit
    ///   exemptions, ...) treats it as a remote caller.
    pub fn admitted(capability: &str) -> Self {
        let scope = thegn_core::capability::lookup(capability)
            .map(thegn_core::capability::scope_of)
            .filter(|scope| *scope != thegn_core::control::Scope::Admin);
        AuthCtx {
            pairing_id: LOCAL_PAIRING_ID.into(),
            label: format!("push inbox: {capability}"),
            scopes: scope.map_or_else(ScopeSet::empty, |scope| ScopeSet::of(&[scope])),
            lead_confined: false,
            allow_topics: Vec::new(),
            device: None,
            admitted: Some(capability.to_string()),
            same_user_peer: false,
        }
    }

    /// The capability an in-process dispatch was admitted for on behalf of a
    /// remote sender, or `None` for the owner and for every token.
    pub fn admitted_capability(&self) -> Option<&str> {
        self.admitted.as_deref()
    }

    /// A stored-pairing caller holding exactly `scopes`, for tests in other
    /// crates (the fields that mark ownership are not constructible there).
    pub fn scoped_token(pairing_id: &str, label: &str, scopes: ScopeSet) -> Self {
        AuthCtx {
            pairing_id: pairing_id.into(),
            label: label.into(),
            scopes,
            device: None,
            lead_confined: false,
            allow_topics: Vec::new(),
            admitted: None,
            same_user_peer: false,
        }
    }

    /// Whether this caller may use `merge.add` / `merge.drain` for
    /// `worktree`. An admitted dispatch for exactly one of those two
    /// capabilities (the inbox allowlist named it) skips the route-to-host
    /// token binding, which exists to confine provider credentials; any other
    /// admitted capability gets no exemption of its own.
    pub fn may_route_merge(&self, worktree: &str) -> bool {
        matches!(self.admitted.as_deref(), Some("merge.add" | "merge.drain"))
            || thegn_core::control::route_to_host_token_allows_worktree(
                self.scopes,
                &self.label,
                worktree,
            )
    }

    /// Confine a non-device caller when it arrived on the Lead listener. Only
    /// ever tightens: a Lead-labelled ordinary token stays confined anywhere.
    #[must_use]
    pub fn on_listener(mut self, lead_listener: bool) -> Self {
        if self.device.is_none() {
            self.lead_confined |= lead_listener;
        }
        self
    }

    /// Guard a verb: `Err(NoScope)` when the caller's grant doesn't satisfy it.
    pub fn require(&self, need: thegn_core::control::Scope) -> Result<(), super::ControlError> {
        if self.scopes.allows(need) {
            Ok(())
        } else {
            Err(super::ControlError::NoScope { need })
        }
    }
}

/// Decide whether transport authentication is sufficient for implicit admin.
/// A Unix listener is not itself an identity: the accepted stream must carry
/// a kernel-authenticated effective uid equal to the daemon's. Unknown and
/// mismatched identities deliberately return false so the caller can try the
/// ordinary scoped-token path.
pub fn implicit_local_admin(
    enabled: bool,
    daemon_euid: Option<u32>,
    peer: Option<&PeerIdentity>,
) -> bool {
    if !enabled {
        return false;
    }
    match peer {
        Some(PeerIdentity::UnixEuid(peer_euid)) => daemon_euid == Some(*peer_euid),
        Some(PeerIdentity::WindowsPipeSids { client, daemon }) => {
            crate::ipc::matching_windows_sids(client, daemon)
        }
        // Internal dispatch is separately authenticated before entering the router.
        Some(PeerIdentity::TrustedInternal) => true,
        Some(PeerIdentity::IrohEndpointId(_) | PeerIdentity::Unavailable(_)) | None => false,
    }
}

/// Strip the `Bearer` auth scheme from an `Authorization` value and return the
/// trimmed credential. The scheme is matched case-insensitively (RFC 9110
/// §11.1: auth schemes are case-insensitive), so `bearer <t>` and
/// `BEARER <t>` are accepted like `Bearer <t>`. Shared by the HTTP adapters
/// so every route parses the header identically.
pub fn strip_bearer_scheme(value: &str) -> Option<&str> {
    const SCHEME: &str = "bearer";
    let scheme = value.get(..SCHEME.len())?;
    if !scheme.eq_ignore_ascii_case(SCHEME) {
        return None;
    }
    let rest = &value[SCHEME.len()..];
    // At least one separating space/tab is required (`Bearerxyz` is not a
    // bearer credential).
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some(rest.trim())
}

pub(super) fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(s, "{b:02x}").expect("writing to String cannot fail");
    }
    s
}

/// sha-256 of a token's secret half, in the stored hex form.
pub fn hash_secret(secret: &str) -> String {
    use sha2::{Digest, Sha256};
    hex(&Sha256::digest(secret.as_bytes()))
}

pub(super) fn ct_eq(a: &str, b: &str) -> bool {
    // Constant-time compare: never short-circuits on the first differing byte
    // (both sides are our own fixed-length hashes, so length leaks nothing).
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// A freshly minted credential: the full token string (shown once, never
/// stored) and the row persisted for it.
pub struct Minted {
    pub token: String,
    pub row: PairingRow,
    /// Parsed inherited policy, validated before consuming a phone code.
    pub device_policy: Option<thegn_core::device_policy::DevicePolicy>,
}

/// A fresh random secret half for a credential.
fn mint_secret() -> String {
    let mut secret_bytes = [0u8; TOKEN_SECRET_HEX / 2];
    getrandom::fill(&mut secret_bytes).expect("csprng for control token secret");
    hex(&secret_bytes)
}

/// Mint a credential of `kind` with `scope`, returning the plaintext token and
/// the (hashed) row for [`ControlStore::put_pairing`]. `expires_at` is unix ms.
/// The row is minted pre-approved; the `require_approval` redeem path parks it
/// by clearing `approved_at` before persisting.
pub fn mint(
    kind: TokenKind,
    scope: ScopeSet,
    label: &str,
    parent_id: Option<&str>,
    expires_at: Option<i64>,
    now_ms: i64,
) -> Minted {
    let mut id_bytes = [0u8; TOKEN_ID_HEX / 2];
    getrandom::fill(&mut id_bytes).expect("csprng for control token id");
    let id = hex(&id_bytes);
    let secret = mint_secret();
    let token = format_token(kind, &id, &secret);
    let row = PairingRow {
        pairing_id: id,
        kind: match kind {
            TokenKind::Control => "token".into(),
            TokenKind::PairingCode => "code".into(),
        },
        token_hash: hash_secret(&secret),
        scope: scope.to_csv(),
        label: label.to_string(),
        parent_id: parent_id.map(str::to_string),
        created_at: now_ms,
        expires_at,
        redeemed_at: None,
        approved_at: Some(now_ms),
        revoked_at: None,
        device_kind: None,
        device_policy: None,
        bound_peer: None,
        allow_topics: Vec::new(),
    };
    Minted {
        token,
        row,
        device_policy: None,
    }
}

/// Why [`verify_detailed`] refused a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFailure {
    /// Malformed, unknown, revoked, expired, wrong kind or wrong secret —
    /// deliberately indistinguishable.
    Invalid,
    /// A genuine token (its secret verified) that the operator has not
    /// approved yet. Only a holder of the real secret can learn this.
    PendingApproval,
}

/// [`verify`] that also tells a not-yet-approved token apart from an invalid
/// one. The pending lookup happens only after the presented secret matched the
/// stored hash, so it is not an oracle for guessers.
pub fn verify_detailed(
    store: &dyn ControlStore,
    token: &str,
    now_ms: i64,
) -> Result<AuthCtx, AuthFailure> {
    verify_detailed_with_lifetime(store, token, now_ms).map(|(ctx, _)| ctx)
}

/// The lifetime columns of the row a token verified against, as read by that
/// verification. A request path that holds the store for the whole
/// authentication passes this to [`slide_lead_expiry_from`],
/// [`slide_device_expiry_from`] and [`within_device_hard_cap`] instead of
/// reading the same row again for each of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenLifetime {
    pub created_at: i64,
    pub expires_at: Option<i64>,
}

/// [`verify_detailed`] that also returns the verified row's
/// [`TokenLifetime`], so the caller's expiry slide and hard-cap check need no
/// second read.
pub fn verify_detailed_with_lifetime(
    store: &dyn ControlStore,
    token: &str,
    now_ms: i64,
) -> Result<(AuthCtx, TokenLifetime), AuthFailure> {
    if let Some(verified) = verify_checked_with_lifetime(store, token, now_ms)
        .ok()
        .flatten()
    {
        return Ok(verified);
    }
    let Some((TokenKind::Control, parts)) = parse_token(token) else {
        return Err(AuthFailure::Invalid);
    };
    // best-effort: auth remains fail-closed if the pending-row lookup fails.
    let pending = store.pending_pairing(&parts.id, now_ms).ok().flatten();
    if pending.is_some_and(|p| ct_eq(&p.token_hash, &hash_secret(&parts.secret))) {
        Err(AuthFailure::PendingApproval)
    } else {
        Err(AuthFailure::Invalid)
    }
}

/// Verify a presented bearer token against the store. `None` covers every
/// rejection identically (malformed, unknown id, revoked, expired, wrong kind,
/// hash mismatch) so callers have one 401 path.
pub fn verify(store: &dyn ControlStore, token: &str, now_ms: i64) -> Option<AuthCtx> {
    verify_checked(store, token, now_ms).ok().flatten()
}

/// Verify a control bearer while preserving storage failures for lifecycle
/// decisions that must not treat an unavailable database as invalid auth.
pub fn verify_checked(
    store: &dyn ControlStore,
    token: &str,
    now_ms: i64,
) -> anyhow::Result<Option<AuthCtx>> {
    Ok(verify_checked_with_lifetime(store, token, now_ms)?.map(|(ctx, _)| ctx))
}

fn verify_checked_with_lifetime(
    store: &dyn ControlStore,
    token: &str,
    now_ms: i64,
) -> anyhow::Result<Option<(AuthCtx, TokenLifetime)>> {
    let Some((kind, parts)) = parse_token(token) else {
        return Ok(None);
    };
    if kind != TokenKind::Control {
        return Ok(None); // a pairing code is not a bearer credential
    }
    let Some(row) = store.pairing_for_auth(&parts.id, now_ms)? else {
        return Ok(None);
    };
    // Older redeemed rows may predate the redeem-time reserved-label check.
    // Host-minted credentials have no pairing parent, so preserve their
    // reserved labels while refusing labels claimed through pairing codes.
    if row.parent_id.is_some() && is_host_reserved_label(&row.label) {
        return Ok(None);
    }
    if !ct_eq(&row.token_hash, &hash_secret(&parts.secret)) {
        return Ok(None);
    }
    // Reject reserved labels on rows redeemed from a pairing code, including
    // rows minted before redemption began enforcing this rule. Host-minted
    // Lead and route-to-host tokens have no parent and remain valid.
    if row.parent_id.is_some() && is_reserved_label(&row.label) {
        return Ok(None);
    }
    let device = match row.device_kind.as_deref() {
        None => None,
        Some(_) => {
            let Some(policy) = row
                .device_policy
                .as_deref()
                .and_then(|json| thegn_core::device_policy::DevicePolicy::from_json(json).ok())
            else {
                return Ok(None);
            };
            Some(DeviceCtx {
                policy,
                bound_peer: row.bound_peer,
            })
        }
    };
    let lifetime = TokenLifetime {
        created_at: row.created_at,
        expires_at: row.expires_at,
    };
    Ok(Some((
        AuthCtx {
            lead_confined: device.is_none() && thegn_core::lead_confine::is_lead_label(&row.label),
            pairing_id: row.pairing_id,
            label: row.label,
            scopes: ScopeSet::parse(&row.scope),
            device,
            allow_topics: row.allow_topics,
            admitted: None,
            same_user_peer: false,
        },
        lifetime,
    )))
}

pub(super) fn is_host_reserved_label(label: &str) -> bool {
    thegn_core::lead_confine::is_lead_label(label)
        || label.starts_with(thegn_core::control::ROUTE_TO_HOST_TOKEN_LABEL_PREFIX)
}

/// The Lead token's sliding refresh (b155): when a Lead-confined token is
/// used with less than half of `ttl_secs` left, move `expires_at` to
/// `now + ttl`, capped at `created_at + 7 days`. Best-effort; writes at most
/// once per half-TTL.
///
/// Only a live row moves: the read goes through
/// [`ControlStore::pairing_for_auth`] (unrevoked, approved, unexpired at
/// `now_ms`) and the write through [`ControlStore::slide_pairing_expiry`]
/// (unrevoked only), so neither a revoked nor an expired token is revived. A
/// row with no expiry is left alone (the next spawn re-mints with one).
pub fn slide_lead_expiry(store: &dyn ControlStore, ctx: &AuthCtx, now_ms: i64, ttl_secs: u64) {
    // Only a Lead-labelled token slides: the Lead listener confines any
    // token it sees, but a non-Lead token must keep its own expiry.
    if !ctx.lead_confined || ttl_secs == 0 || !thegn_core::lead_confine::is_lead_label(&ctx.label) {
        return;
    }
    let row = match store.pairing_for_auth(&ctx.pairing_id, now_ms) {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(error) => {
            tracing::debug!(pairing_id = %ctx.pairing_id, %error, "lead token slide: read failed");
            return;
        }
    };
    let lifetime = TokenLifetime {
        created_at: row.created_at,
        expires_at: row.expires_at,
    };
    slide_lead_expiry_from(store, ctx, lifetime, now_ms, ttl_secs);
}

/// [`slide_lead_expiry`] for a caller that verified `ctx` at `now_ms` in the
/// same store critical section and still holds the row's `lifetime`: it skips
/// the re-read. The write stays unrevoked-only.
pub fn slide_lead_expiry_from(
    store: &dyn ControlStore,
    ctx: &AuthCtx,
    lifetime: TokenLifetime,
    now_ms: i64,
    ttl_secs: u64,
) {
    if !ctx.lead_confined || ttl_secs == 0 || !thegn_core::lead_confine::is_lead_label(&ctx.label) {
        return;
    }
    let Some(next) = slid_expiry(lifetime.created_at, lifetime.expires_at, now_ms, ttl_secs) else {
        return;
    };
    match store.slide_pairing_expiry(&ctx.pairing_id, next) {
        Ok(true) => {
            tracing::debug!(pairing_id = %ctx.pairing_id, expires_at = next, "lead token slid");
        }
        Ok(false) => {}
        Err(error) => {
            tracing::debug!(pairing_id = %ctx.pairing_id, %error, "lead token slide: write failed");
        }
    }
}

/// Slide a paired-device token's idle expiry. The write is due at most once
/// per half-window; at the creation-based hard cap it stops so the phone must
/// pair again. Legacy device rows without an expiry are backfilled on use.
pub fn slide_device_expiry(
    store: &dyn ControlStore,
    ctx: &AuthCtx,
    now_ms: i64,
    idle_secs: u64,
    max_secs: u64,
) {
    if ctx.device.is_none() || idle_secs == 0 || max_secs == 0 {
        return;
    }
    let row = match store.pairing_for_auth(&ctx.pairing_id, now_ms) {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(error) => {
            tracing::debug!(pairing_id = %ctx.pairing_id, %error, "device token slide: read failed");
            return;
        }
    };
    let lifetime = TokenLifetime {
        created_at: row.created_at,
        expires_at: row.expires_at,
    };
    slide_device_expiry_from(store, ctx, lifetime, now_ms, idle_secs, max_secs);
}

/// [`slide_device_expiry`] for a caller that verified `ctx` at `now_ms` in the
/// same store critical section and still holds the row's `lifetime`: it skips
/// the re-read. The write stays unrevoked-only.
pub fn slide_device_expiry_from(
    store: &dyn ControlStore,
    ctx: &AuthCtx,
    lifetime: TokenLifetime,
    now_ms: i64,
    idle_secs: u64,
    max_secs: u64,
) {
    if ctx.device.is_none() || idle_secs == 0 || max_secs == 0 {
        return;
    }
    let Some(max_ms) = i64::try_from(max_secs)
        .ok()
        .and_then(|secs| secs.checked_mul(1000))
    else {
        return;
    };
    let cap = lifetime.created_at.saturating_add(max_ms);
    let next = match lifetime.expires_at {
        Some(expires_at) if expires_at > cap => Some(cap),
        Some(expires_at) => slid_expiry_capped(
            lifetime.created_at,
            Some(expires_at),
            now_ms,
            idle_secs,
            max_ms,
        ),
        None => {
            let Some(idle_ms) = i64::try_from(idle_secs)
                .ok()
                .and_then(|secs| secs.checked_mul(1000))
            else {
                return;
            };
            Some(
                now_ms
                    .saturating_add(idle_ms)
                    .min(lifetime.created_at.saturating_add(max_ms)),
            )
        }
    };
    let Some(next) = next else { return };
    match store.slide_pairing_expiry(&ctx.pairing_id, next) {
        Ok(true) => {
            tracing::debug!(pairing_id = %ctx.pairing_id, expires_at = next, "device token slid")
        }
        Ok(false) => {}
        Err(error) => {
            tracing::debug!(pairing_id = %ctx.pairing_id, %error, "device token slide: write failed")
        }
    }
}

/// Whether a device credential is still before its creation-based hard cap.
/// The store lookup also confirms that the pairing remains live and approved.
pub fn device_token_within_hard_cap(
    store: &dyn ControlStore,
    ctx: &AuthCtx,
    now_ms: i64,
    max_secs: u64,
) -> bool {
    if ctx.device.is_none() || max_secs == 0 {
        return true;
    }
    let Some(row) = store
        .pairing_for_auth(&ctx.pairing_id, now_ms)
        .ok()
        .flatten()
    else {
        return false;
    };
    within_device_hard_cap(true, row.created_at, now_ms, max_secs)
}

/// The one device hard-cap predicate: a non-device credential, or a disabled
/// cap (`max_secs == 0`), always passes; a device credential passes only before
/// `created_at + max_secs`. It ignores `expires_at`, so a legacy device row
/// whose expiry is NULL is still held to the cap. Shared by request auth and
/// every long-lived stream re-check.
pub fn within_device_hard_cap(
    is_device: bool,
    created_at: i64,
    now_ms: i64,
    max_secs: u64,
) -> bool {
    if !is_device || max_secs == 0 {
        return true;
    }
    i64::try_from(max_secs)
        .ok()
        .and_then(|secs| secs.checked_mul(1000))
        .is_some_and(|max_ms| now_ms < created_at.saturating_add(max_ms))
}

/// The hard ceiling on a Lead token's lifetime, however active it is.
pub const LEAD_TOKEN_MAX_LIFETIME_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// The pure slide decision: `Some(new expires_at)` when less than half of
/// `ttl_secs` remains, i.e. `min(now + ttl, created_at + 7 d)`; `None` when no
/// write is due (no expiry, above half, or the cap would not move it later).
pub fn slid_expiry(
    created_at: i64,
    expires_at: Option<i64>,
    now_ms: i64,
    ttl_secs: u64,
) -> Option<i64> {
    slid_expiry_capped(
        created_at,
        expires_at,
        now_ms,
        ttl_secs,
        LEAD_TOKEN_MAX_LIFETIME_MS,
    )
}

/// Pure sliding-expiry decision with a creation-based hard lifetime cap.
pub fn slid_expiry_capped(
    created_at: i64,
    expires_at: Option<i64>,
    now_ms: i64,
    ttl_secs: u64,
    cap_ms: i64,
) -> Option<i64> {
    let expires_at = expires_at?;
    if ttl_secs == 0 || expires_at <= now_ms {
        return None;
    }
    let ttl_ms = i64::try_from(ttl_secs).ok()?.checked_mul(1000)?;
    if expires_at.checked_sub(now_ms)? >= ttl_ms / 2 {
        return None;
    }
    let cap = created_at.saturating_add(cap_ms);
    let next = now_ms.saturating_add(ttl_ms).min(cap);
    (next > expires_at).then_some(next)
}

/// Labels only the host may mint: the Lead's (`lead`, `lead:*`) and a
/// route-to-host binding's.
fn is_reserved_label(label: &str) -> bool {
    thegn_core::lead_confine::is_lead_label(label)
        || label.starts_with(thegn_core::control::ROUTE_TO_HOST_TOKEN_LABEL_PREFIX)
}

/// A live phone code was presented with its correct secret over a transport
/// that carries no Iroh endpoint identity. The code is not consumed. Only a
/// caller that already holds the secret sees this, so it reveals nothing about
/// which codes exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IrohRedeemRequired;

impl std::fmt::Display for IrohRedeemRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this phone pairing code must be redeemed over Iroh")
    }
}

impl std::error::Error for IrohRedeemRequired {}

/// Redeem a pairing code for a fresh control token (the unauthenticated
/// `/v1/pair` flow). Verifies the code's secret hash, consumes it atomically,
/// and mints a `kind = "token"` row inheriting the code's scope. The returned
/// [`Minted`] row is already persisted. With `require_approval` the token is
/// parked (`approved_at` NULL) — unusable until `approve_pairing`. A live phone
/// code presented without an Iroh `peer` fails with [`IrohRedeemRequired`].
///
/// A reply can be lost after the code is consumed, so the endpoint a phone
/// token is bound to may redeem the same live code again until the token is
/// approved or revoked. That replaces the parked token's secret in place: the
/// row keeps its id and first label, and the earlier token stops working.
pub fn redeem(
    store: &dyn ControlStore,
    code: &str,
    label: &str,
    require_approval: bool,
    device_idle_secs: u64,
    peer: Option<&PeerIdentity>,
    now_ms: i64,
) -> anyhow::Result<Option<Minted>> {
    let Some((TokenKind::PairingCode, parts)) = parse_token(code) else {
        return Ok(None);
    };
    // The label is client-chosen on this unauthenticated path. Lead and
    // route-to-host labels are reserved for tokens the host mints itself: a
    // stored Lead label is what makes `verify` treat a caller as the Lead
    // (e.g. for its MCP profile env), so a redeemer must never pick one.
    // Refuse before consuming, so the code survives for a retry.
    if is_reserved_label(label) {
        return Ok(None);
    }
    // Hash-check BEFORE consuming: a wrong secret must not burn the code.
    // Point lookup by id: this route is unauthenticated, so it must not
    // scan every pairing row per attempt.
    let Some(row) = store.pairing_by_id(&parts.id)?.filter(|p| p.kind == "code") else {
        return Ok(None);
    };
    if !ct_eq(&row.token_hash, &hash_secret(&parts.secret)) {
        return Ok(None);
    }
    let phone_peer = if row.device_kind.as_deref() == Some("phone") {
        match peer {
            Some(PeerIdentity::IrohEndpointId(endpoint)) => Some(endpoint.clone()),
            _ => {
                // A dead code keeps the generic refusal: Iroh would not help.
                let dead = row.redeemed_at.is_some()
                    || row.revoked_at.is_some()
                    || row.expires_at.is_some_and(|expires| expires <= now_ms);
                return if dead {
                    Ok(None)
                } else {
                    Err(IrohRedeemRequired.into())
                };
            }
        }
    } else {
        None
    };
    let device_policy = if row.device_kind.as_deref() == Some("phone") {
        let policy_json = row
            .device_policy
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("phone pairing code has no device policy"))?;
        Some(
            thegn_core::device_policy::DevicePolicy::from_json(policy_json)
                .map_err(|error| anyhow::anyhow!("invalid stored device policy: {error}"))?,
        )
    } else {
        None
    };
    let device_expires_at = i64::try_from(device_idle_secs)
        .ok()
        .filter(|secs| *secs > 0)
        .and_then(|secs| secs.checked_mul(1000))
        .map(|idle_ms| now_ms.saturating_add(idle_ms));
    // Atomic single-use consume (rejects expired/revoked/already-redeemed).
    let Some(code_row) = store.redeem_pairing_code(&parts.id, now_ms)? else {
        let Some(peer) = phone_peer else {
            return Ok(None);
        };
        let secret = mint_secret();
        let replaced = store.replace_parked_phone_token(
            &parts.id,
            &peer,
            &hash_secret(&secret),
            device_expires_at,
            now_ms,
        )?;
        return Ok(replaced.map(|row| Minted {
            token: format_token(TokenKind::Control, &row.pairing_id, &secret),
            row,
            device_policy,
        }));
    };
    let mut minted = mint(
        TokenKind::Control,
        ScopeSet::parse(&code_row.scope),
        label,
        Some(&code_row.pairing_id),
        None,
        now_ms,
    );
    if require_approval {
        minted.row.approved_at = None;
    }
    if row.device_kind.as_deref() == Some("phone") {
        minted.row.device_kind = code_row.device_kind;
        minted.row.device_policy = code_row.device_policy;
        minted.row.bound_peer = phone_peer;
        minted.row.expires_at = device_expires_at;
        minted.row.approved_at = None;
        minted.device_policy = device_policy;
    }
    minted.row.allow_topics = code_row.allow_topics;
    store.put_pairing(&minted.row)?;
    Ok(Some(minted))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use thegn_core::control::Scope;
    use thegn_core::db::Db;

    #[test]
    fn bearer_scheme_is_matched_case_insensitively() {
        for value in ["Bearer tok", "bearer tok", "BEARER tok", "bEaReR\ttok "] {
            assert_eq!(strip_bearer_scheme(value), Some("tok"), "{value:?}");
        }
        for value in ["Bearertok", "Basic tok", "Bear tok", "", "béarer tok"] {
            assert_eq!(strip_bearer_scheme(value), None, "{value:?}");
        }
    }

    #[test]
    fn implicit_admin_requires_enabled_authenticated_matching_peer() {
        let same = PeerIdentity::UnixEuid(1000);
        let other = PeerIdentity::UnixEuid(1001);
        let unknown = PeerIdentity::Unavailable("unsupported".into());
        assert!(implicit_local_admin(true, Some(1000), Some(&same)));
        assert!(!implicit_local_admin(false, Some(1000), Some(&same)));
        assert!(!implicit_local_admin(true, Some(1000), Some(&other)));
        assert!(!implicit_local_admin(true, Some(1000), Some(&unknown)));
        assert!(!implicit_local_admin(
            true,
            Some(1000),
            Some(&PeerIdentity::IrohEndpointId("authenticated-peer".into()))
        ));
        assert!(!implicit_local_admin(true, Some(1000), None));
        let same_windows_sid = PeerIdentity::WindowsPipeSids {
            client: vec![1, 1, 0, 0, 0, 0, 0, 5, 0, 0, 0, 1],
            daemon: vec![1, 1, 0, 0, 0, 0, 0, 5, 0, 0, 0, 1],
        };
        let other_windows_sid = PeerIdentity::WindowsPipeSids {
            client: vec![1, 1, 0, 0, 0, 0, 0, 5, 0, 0, 0, 2],
            daemon: vec![1, 1, 0, 0, 0, 0, 0, 5, 0, 0, 0, 1],
        };
        let malformed_windows_sid = PeerIdentity::WindowsPipeSids {
            client: vec![1, 2, 0, 0, 0, 0, 0, 5, 0, 0, 0, 1],
            daemon: vec![1, 2, 0, 0, 0, 0, 0, 5, 0, 0, 0, 1],
        };
        assert!(implicit_local_admin(true, None, Some(&same_windows_sid)));
        assert!(!implicit_local_admin(true, None, Some(&other_windows_sid)));
        assert!(!implicit_local_admin(
            true,
            None,
            Some(&malformed_windows_sid)
        ));
        assert!(!implicit_local_admin(false, None, Some(&same_windows_sid)));
        assert!(!implicit_local_admin(
            true,
            None,
            Some(&PeerIdentity::Unavailable(
                "Windows pipe SID query failed".into()
            ))
        ));
        assert!(implicit_local_admin(
            true,
            Some(1000),
            Some(&PeerIdentity::TrustedInternal)
        ));
    }

    #[test]
    fn windows_pipe_sids_require_valid_matching_sid_bytes() {
        assert!(crate::ipc::matching_windows_sids(
            &[1, 1, 0, 0, 0, 0, 0, 5, 0, 0, 0, 1],
            &[1, 1, 0, 0, 0, 0, 0, 5, 0, 0, 0, 1]
        ));
        assert!(!crate::ipc::matching_windows_sids(
            &[1, 1, 0, 0, 0, 0, 0, 5, 0, 0, 0, 1],
            &[1, 1, 0, 0, 0, 0, 0, 5, 0, 0, 0, 2]
        ));
        assert!(!crate::ipc::matching_windows_sids(
            &[1, 1, 0, 0, 0, 0, 0, 5],
            &[1, 1, 0, 0, 0, 0, 0, 5]
        ));
    }

    #[test]
    fn unknown_windows_peer_uses_explicit_token_scopes() {
        let peer = PeerIdentity::Unavailable("token query failed".into());
        assert!(!implicit_local_admin(true, None, Some(&peer)));

        let db = Db::open_memory().unwrap();
        let minted = mint(
            TokenKind::Control,
            ScopeSet::parse("read"),
            "limited windows client",
            None,
            None,
            1_000,
        );
        db.put_pairing(&minted.row).unwrap();
        let ctx = verify(&db, &minted.token, 2_000).expect("explicit token verifies");
        assert!(ctx.scopes.allows(Scope::Read));
        assert!(!ctx.scopes.allows(Scope::Write));
    }

    #[test]
    fn mint_verify_round_trip_and_rejections() {
        let db = Db::open_memory().unwrap();
        let m = mint(
            TokenKind::Control,
            ScopeSet::parse("read,git"),
            "phone",
            None,
            None,
            1_000,
        );
        db.put_pairing(&m.row).unwrap();

        let ctx = verify(&db, &m.token, 2_000).expect("live token verifies");
        assert_eq!(ctx.pairing_id, m.row.pairing_id);
        assert!(ctx.scopes.allows(Scope::Read) && ctx.scopes.allows(Scope::Git));
        assert!(!ctx.scopes.allows(Scope::Write));

        // Wrong secret with a valid id: rejected.
        let (kind, parts) = parse_token(&m.token).unwrap();
        let forged = format_token(kind, &parts.id, &"0".repeat(TOKEN_SECRET_HEX));
        assert!(verify(&db, &forged, 2_000).is_none());
        // Malformed / unknown / code-kind tokens: rejected.
        assert!(verify(&db, "garbage", 2_000).is_none());
        let code = mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        db.put_pairing(&code.row).unwrap();
        assert!(verify(&db, &code.token, 2_000).is_none());

        // Revocation kills it.
        db.revoke_pairing(&m.row.pairing_id, 3_000).unwrap();
        assert!(verify(&db, &m.token, 4_000).is_none());
    }

    #[test]
    fn expiry_gates_verification() {
        let db = Db::open_memory().unwrap();
        let m = mint(
            TokenKind::Control,
            ScopeSet::parse("read"),
            "",
            None,
            Some(5_000),
            1_000,
        );
        db.put_pairing(&m.row).unwrap();
        assert!(verify(&db, &m.token, 4_999).is_some());
        assert!(verify(&db, &m.token, 5_000).is_none());
    }

    /// A [`Db`]-backed store whose full-table `pairings()` scan panics, so a
    /// redeem that still scans every row fails the test (THE-3333). It also
    /// counts `pairing_for_auth` reads, for the one-read-per-request tests.
    pub(crate) struct NoScanStore(
        Db,
        std::sync::atomic::AtomicUsize,
        std::sync::atomic::AtomicUsize,
    );

    impl NoScanStore {
        pub(crate) fn new() -> Self {
            Self::from_db(Db::open_memory().unwrap())
        }

        pub(crate) fn from_db(db: Db) -> Self {
            Self(
                db,
                std::sync::atomic::AtomicUsize::new(0),
                std::sync::atomic::AtomicUsize::new(0),
            )
        }

        pub(crate) fn auth_reads(&self) -> usize {
            self.1.load(std::sync::atomic::Ordering::Relaxed)
        }

        pub(crate) fn pairing_lookups(&self) -> usize {
            self.2.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    impl ControlStore for NoScanStore {
        fn put_route_credential_rotation(
            &self,
            row: &thegn_core::store::RouteCredentialRotation,
        ) -> anyhow::Result<()> {
            self.0.put_route_credential_rotation(row)
        }
        fn route_credential_rotations(
            &self,
        ) -> anyhow::Result<Vec<thegn_core::store::RouteCredentialRotation>> {
            self.0.route_credential_rotations()
        }
        fn delete_route_credential_rotation(&self, operation_id: &str) -> anyhow::Result<()> {
            self.0.delete_route_credential_rotation(operation_id)
        }
        fn put_daemon(&self, row: &thegn_core::store::DaemonRow) -> anyhow::Result<()> {
            self.0.put_daemon(row)
        }
        fn daemons(&self) -> anyhow::Result<Vec<thegn_core::store::DaemonRow>> {
            self.0.daemons()
        }
        fn daemons_in_scope(
            &self,
            scope: &str,
        ) -> anyhow::Result<Vec<thegn_core::store::DaemonRow>> {
            self.0.daemons_in_scope(scope)
        }
        fn daemons_in_scope_newest(
            &self,
            scope: &str,
            limit: usize,
        ) -> anyhow::Result<Vec<thegn_core::store::DaemonRow>> {
            self.0.daemons_in_scope_newest(scope, limit)
        }
        fn expired_daemons_in_scope(
            &self,
            scope: &str,
            heartbeat_before: i64,
            limit: usize,
        ) -> anyhow::Result<Vec<thegn_core::store::DaemonRow>> {
            self.0
                .expired_daemons_in_scope(scope, heartbeat_before, limit)
        }
        fn del_daemon(&self, daemon_id: &str) -> anyhow::Result<()> {
            self.0.del_daemon(daemon_id)
        }
        fn touch_daemon_heartbeat(&self, daemon_id: &str, now_ms: i64) -> anyhow::Result<()> {
            self.0.touch_daemon_heartbeat(daemon_id, now_ms)
        }
        fn live_daemons(
            &self,
            scope: &str,
            now_ms: i64,
            ttl_ms: i64,
        ) -> anyhow::Result<Vec<thegn_core::store::DaemonRow>> {
            self.0.live_daemons(scope, now_ms, ttl_ms)
        }
        fn freshest_live_daemon(
            &self,
            scope: &str,
            now_ms: i64,
            ttl_ms: i64,
        ) -> anyhow::Result<Option<thegn_core::store::DaemonRow>> {
            self.0.freshest_live_daemon(scope, now_ms, ttl_ms)
        }
        fn put_lease(
            &self,
            session_id: &str,
            daemon_id: &str,
            client_id: Option<&str>,
            kind: &str,
            expires_at: Option<i64>,
            now_ms: i64,
        ) -> anyhow::Result<i64> {
            self.0
                .put_lease(session_id, daemon_id, client_id, kind, expires_at, now_ms)
        }
        fn leases(&self, daemon_id: &str) -> anyhow::Result<Vec<thegn_core::store::LeaseRow>> {
            self.0.leases(daemon_id)
        }
        fn refresh_lease(&self, lease_id: i64, expires_at: i64) -> anyhow::Result<()> {
            self.0.refresh_lease(lease_id, expires_at)
        }
        fn release_lease(&self, lease_id: i64) -> anyhow::Result<()> {
            self.0.release_lease(lease_id)
        }
        fn release_session_leases(&self, session_id: &str) -> anyhow::Result<()> {
            self.0.release_session_leases(session_id)
        }
        fn reap_expired_leases(
            &self,
            daemon_id: &str,
            now_ms: i64,
        ) -> anyhow::Result<Vec<thegn_core::store::LeaseRow>> {
            self.0.reap_expired_leases(daemon_id, now_ms)
        }
        fn clear_daemon_leases(&self, daemon_id: &str) -> anyhow::Result<()> {
            self.0.clear_daemon_leases(daemon_id)
        }
        fn put_pairing(&self, row: &PairingRow) -> anyhow::Result<()> {
            self.0.put_pairing(row)
        }
        fn pairings(&self) -> anyhow::Result<Vec<PairingRow>> {
            panic!("redeem must look the code up by id, not scan every pairing row")
        }
        fn pairing_by_id(&self, pairing_id: &str) -> anyhow::Result<Option<PairingRow>> {
            self.2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.pairing_by_id(pairing_id)
        }
        fn pairing_for_auth(
            &self,
            pairing_id: &str,
            now_ms: i64,
        ) -> anyhow::Result<Option<PairingRow>> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.0.pairing_for_auth(pairing_id, now_ms)
        }
        fn approve_pairing(&self, pairing_id: &str, now_ms: i64) -> anyhow::Result<bool> {
            self.0.approve_pairing(pairing_id, now_ms)
        }
        fn redeem_pairing_code(
            &self,
            pairing_id: &str,
            now_ms: i64,
        ) -> anyhow::Result<Option<PairingRow>> {
            self.0.redeem_pairing_code(pairing_id, now_ms)
        }
        fn replace_parked_phone_token(
            &self,
            code_id: &str,
            peer: &str,
            token_hash: &str,
            expires_at: Option<i64>,
            now_ms: i64,
        ) -> anyhow::Result<Option<PairingRow>> {
            self.0
                .replace_parked_phone_token(code_id, peer, token_hash, expires_at, now_ms)
        }
        fn revoke_pairing(&self, pairing_id: &str, now_ms: i64) -> anyhow::Result<bool> {
            self.0.revoke_pairing(pairing_id, now_ms)
        }
        fn slide_pairing_expiry(&self, pairing_id: &str, expires_at: i64) -> anyhow::Result<bool> {
            self.0.slide_pairing_expiry(pairing_id, expires_at)
        }
        fn bind_pairing_peer(&self, pairing_id: &str, peer: &str) -> anyhow::Result<bool> {
            self.0.bind_pairing_peer(pairing_id, peer)
        }
        fn has_live_bound_peer(&self, peer: &str, now_ms: i64) -> anyhow::Result<bool> {
            self.0.has_live_bound_peer(peer, now_ms)
        }
        fn pending_pairing(
            &self,
            pairing_id: &str,
            now_ms: i64,
        ) -> anyhow::Result<Option<PairingRow>> {
            self.0.pending_pairing(pairing_id, now_ms)
        }
        fn pairing_code(&self, pairing_id: &str) -> anyhow::Result<Option<PairingRow>> {
            self.0.pairing_code(pairing_id)
        }
    }

    impl thegn_core::store::IdempotencyStore for NoScanStore {
        fn idempotency_record(
            &self,
            identity: &thegn_core::idempotency::IdempotencyKey,
        ) -> anyhow::Result<Option<thegn_core::idempotency::IdempotencyRecord>> {
            self.0.idempotency_record(identity)
        }
        fn insert_idempotency_if_absent(
            &self,
            row: &thegn_core::idempotency::IdempotencyRecord,
        ) -> anyhow::Result<bool> {
            self.0.insert_idempotency_if_absent(row)
        }
        fn complete_idempotency(
            &self,
            row: &thegn_core::idempotency::IdempotencyRecord,
            completed_ms: i64,
        ) -> anyhow::Result<bool> {
            self.0.complete_idempotency(row, completed_ms)
        }
        fn release_idempotency(
            &self,
            row: &thegn_core::idempotency::IdempotencyRecord,
        ) -> anyhow::Result<bool> {
            self.0.release_idempotency(row)
        }
        fn mark_idempotency_unknown(
            &self,
            identity: &thegn_core::idempotency::IdempotencyKey,
        ) -> anyhow::Result<bool> {
            self.0.mark_idempotency_unknown(identity)
        }
        fn evict_idempotency(
            &self,
            now_ms: i64,
        ) -> anyhow::Result<Vec<thegn_core::idempotency::IdempotencyKey>> {
            self.0.evict_idempotency(now_ms)
        }
        fn delete_idempotency_principal(&self, principal: &str) -> anyhow::Result<usize> {
            self.0.delete_idempotency_principal(principal)
        }
    }

    #[test]
    fn redeem_looks_the_code_up_by_id_without_scanning_pairings() {
        let store = NoScanStore::new();
        let code = mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            Some(60_000),
            1_000,
        );
        store.put_pairing(&code.row).unwrap();
        // A control token's id + secret presented as a code is not
        // redeemable: the hash matches, so only the kind check rejects it.
        let token = mint(
            TokenKind::Control,
            ScopeSet::parse("read"),
            "t",
            None,
            None,
            1_000,
        );
        store.put_pairing(&token.row).unwrap();
        let secret = token.token.rsplit('_').next().unwrap();
        let forged = thegn_core::control::format_token(
            TokenKind::PairingCode,
            &token.row.pairing_id,
            secret,
        );
        assert!(
            redeem(&store, &forged, "x", false, 0, None, 2_000)
                .unwrap()
                .is_none()
        );

        let minted = redeem(&store, &code.token, "phone", false, 0, None, 2_000)
            .unwrap()
            .expect("valid code redeems");
        assert!(verify(&store, &minted.token, 3_000).is_some());
    }

    #[test]
    fn redeem_flow_mints_scoped_token_once() {
        let db = Db::open_memory().unwrap();
        let code = mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read,git"),
            "",
            None,
            Some(60_000),
            1_000,
        );
        db.put_pairing(&code.row).unwrap();

        let minted = redeem(&db, &code.token, "my phone", false, 0, None, 2_000)
            .unwrap()
            .expect("valid code redeems");
        // The minted token verifies with the code's scope and parentage.
        let ctx = verify(&db, &minted.token, 3_000).unwrap();
        assert_eq!(ctx.label, "my phone");
        assert!(ctx.scopes.allows(Scope::Git) && !ctx.scopes.allows(Scope::Write));
        assert_eq!(
            minted.row.parent_id.as_deref(),
            Some(code.row.pairing_id.as_str())
        );

        // Single-use: a second redeem fails; the first token stays valid.
        assert!(
            redeem(&db, &code.token, "again", false, 0, None, 2_500)
                .unwrap()
                .is_none()
        );
        assert!(verify(&db, &minted.token, 3_000).is_some());

        // A wrong-secret redeem attempt never consumes the code.
        let fresh = mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        db.put_pairing(&fresh.row).unwrap();
        let (k, p) = parse_token(&fresh.token).unwrap();
        let forged = format_token(k, &p.id, &"0".repeat(TOKEN_SECRET_HEX));
        assert!(
            redeem(&db, &forged, "attacker", false, 0, None, 2_000)
                .unwrap()
                .is_none()
        );
        assert!(
            redeem(&db, &fresh.token, "owner", false, 0, None, 2_100)
                .unwrap()
                .is_some(),
            "code survives a forged attempt"
        );
        // A control token is not redeemable.
        assert!(
            redeem(&db, &minted.token, "x", false, 0, None, 2_200)
                .unwrap()
                .is_none()
        );
    }

    /// `/v1/pair` is unauthenticated and the label is client-chosen: a
    /// redeemer must not mint itself a Lead (or route-to-host) identity, and
    /// the refused attempt must not burn the code.
    #[test]
    fn redeem_refuses_reserved_labels_without_consuming_the_code() {
        let db = Db::open_memory().unwrap();
        let code = mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            None,
            1_000,
        );
        db.put_pairing(&code.row).unwrap();
        for label in ["lead", "lead:g/0", "route-to-host:{\"worktree\":\"w\"}"] {
            assert!(
                redeem(&db, &code.token, label, false, 0, None, 2_000)
                    .unwrap()
                    .is_none(),
                "reserved label {label:?} must not redeem"
            );
        }
        let minted = redeem(&db, &code.token, "phone", false, 0, None, 2_100)
            .unwrap()
            .expect("code survives refused attempts");
        let ctx = verify(&db, &minted.token, 3_000).unwrap();
        assert!(!ctx.lead_confined);
        assert_eq!(ctx.label, "phone");
    }

    /// Persisted redeemed tokens can predate reserved-label enforcement, so
    /// verification must reject those rows while retaining host-minted ones.
    #[test]
    fn verify_rejects_legacy_redeemed_reserved_labels_but_allows_host_mints() {
        let db = Db::open_memory().unwrap();
        let parent_id = "legacy-pairing-code";
        for (i, label) in ["lead", "route-to-host:{\"worktree\":\"w\"}"]
            .into_iter()
            .enumerate()
        {
            let redeemed = mint(
                TokenKind::Control,
                ScopeSet::parse("read,merge_add"),
                label,
                Some(parent_id),
                None,
                1_000 + i as i64,
            );
            db.put_pairing(&redeemed.row).unwrap();
            assert!(
                verify(&db, &redeemed.token, 2_000).is_none(),
                "legacy redeemed token with {label:?} must be rejected"
            );

            let host_minted = mint(
                TokenKind::Control,
                ScopeSet::parse("read,merge_add"),
                label,
                None,
                None,
                1_000 + i as i64,
            );
            db.put_pairing(&host_minted.row).unwrap();
            assert!(
                verify(&db, &host_minted.token, 2_000).is_some(),
                "host-minted token with {label:?} must verify"
            );
        }
    }

    #[test]
    fn redeem_device_code_copies_policy_and_binds_peer() {
        let db = Db::open_memory().unwrap();
        let code = stored_phone_code(&db, &["/work/alpha", "/work/beta"]);
        let peer = PeerIdentity::IrohEndpointId("authenticated-endpoint".into());

        let minted = redeem(&db, &code.token, "my phone", false, 0, Some(&peer), 2_000)
            .unwrap()
            .expect("valid phone code redeems over iroh");
        let stored = db
            .pairing_by_id(&minted.row.pairing_id)
            .unwrap()
            .expect("minted row is persisted");
        assert_eq!(stored.device_kind.as_deref(), Some("phone"));
        assert_eq!(stored.device_policy, code.row.device_policy);
        assert_eq!(stored.bound_peer.as_deref(), Some("authenticated-endpoint"));
        assert_eq!(stored.approved_at, None);
    }

    #[test]
    fn redeem_device_code_always_parks_for_approval() {
        for require_approval in [false, true] {
            let db = Db::open_memory().unwrap();
            let code = stored_phone_code(&db, &["/work/alpha"]);
            let peer = PeerIdentity::IrohEndpointId("approved-transport-peer".into());

            let minted = redeem(
                &db,
                &code.token,
                "phone",
                require_approval,
                0,
                Some(&peer),
                2_000,
            )
            .unwrap()
            .expect("valid phone code redeems");
            let stored = db
                .pairing_by_id(&minted.row.pairing_id)
                .unwrap()
                .expect("minted row is persisted");
            assert_eq!(stored.device_kind.as_deref(), Some("phone"));
            assert_eq!(stored.device_policy, code.row.device_policy);
            assert_eq!(
                stored.bound_peer.as_deref(),
                Some("approved-transport-peer")
            );
            assert_eq!(
                stored.approved_at, None,
                "require_approval={require_approval}"
            );
        }
    }

    #[test]
    fn redeem_device_code_without_iroh_peer_is_refused_and_not_consumed() {
        let db = Db::open_memory().unwrap();
        let code = stored_phone_code(&db, &["/work/alpha"]);
        let peers = [
            None,
            Some(PeerIdentity::UnixEuid(1000)),
            Some(PeerIdentity::Unavailable("identity unavailable".into())),
            Some(PeerIdentity::TrustedInternal),
        ];
        for peer in peers {
            let error = redeem(&db, &code.token, "phone", false, 0, peer.as_ref(), 2_000)
                .err()
                .expect("a phone code needs an Iroh peer");
            assert!(error.is::<IrohRedeemRequired>(), "{error:#}");
            let stored = db.pairing_by_id(&code.row.pairing_id).unwrap().unwrap();
            assert_eq!(stored.redeemed_at, None);
        }

        let (kind, parts) = parse_token(&code.token).unwrap();
        let wrong_secret = format_token(kind, &parts.id, &"0".repeat(TOKEN_SECRET_HEX));
        // Neither a wrong secret nor an expired code learns that it is a phone
        // code.
        for (token, now) in [(&wrong_secret, 2_000), (&code.token, 60_000)] {
            assert!(
                redeem(&db, token, "phone", false, 0, None, now)
                    .unwrap()
                    .is_none()
            );
        }
        let iroh_peer = PeerIdentity::IrohEndpointId("authenticated-endpoint".into());
        assert!(
            redeem(
                &db,
                &wrong_secret,
                "phone",
                false,
                0,
                Some(&iroh_peer),
                2_000,
            )
            .unwrap()
            .is_none()
        );
        let stored = db.pairing_by_id(&code.row.pairing_id).unwrap().unwrap();
        assert_eq!(stored.redeemed_at, None);

        let minted = redeem(&db, &code.token, "phone", false, 0, Some(&iroh_peer), 2_100)
            .unwrap()
            .expect("refused attempts did not consume the code");
        assert_eq!(
            minted.row.bound_peer.as_deref(),
            Some("authenticated-endpoint")
        );
    }

    /// THE-4750: the first reply can be lost after the code is consumed.
    #[test]
    fn redeem_device_code_again_from_the_same_endpoint_replaces_the_parked_token() {
        let db = Db::open_memory().unwrap();
        let code = stored_phone_code(&db, &["/work/alpha"]);
        let peer = PeerIdentity::IrohEndpointId("phone-endpoint".into());

        let first = redeem(&db, &code.token, "my phone", false, 60, Some(&peer), 2_000)
            .unwrap()
            .expect("first redeem");
        let second = redeem(&db, &code.token, "renamed", false, 60, Some(&peer), 3_000)
            .unwrap()
            .expect("same endpoint redeems again before approval");
        assert!(second.device_policy.is_some());

        let tokens: Vec<_> = db
            .pairings()
            .unwrap()
            .into_iter()
            .filter(|row| row.kind == "token")
            .collect();
        assert_eq!(tokens, vec![second.row.clone()], "one parked row");
        assert_eq!(second.row.pairing_id, first.row.pairing_id);
        assert_eq!(second.row.label, "my phone");
        assert_eq!(second.row.device_policy, code.row.device_policy);
        assert_eq!(second.row.bound_peer.as_deref(), Some("phone-endpoint"));
        assert_eq!(second.row.approved_at, None);
        assert_eq!(second.row.expires_at, Some(63_000));

        assert_eq!(
            verify_detailed(&db, &first.token, 3_100).err(),
            Some(AuthFailure::Invalid)
        );
        assert_eq!(
            verify_detailed(&db, &second.token, 3_100).err(),
            Some(AuthFailure::PendingApproval)
        );
        assert!(db.approve_pairing(&second.row.pairing_id, 3_200).unwrap());
        assert!(verify(&db, &first.token, 3_300).is_none());
        assert!(verify(&db, &second.token, 3_300).is_some());
    }

    #[test]
    fn redeem_device_code_again_is_refused_for_other_peers_dead_codes_and_decided_tokens() {
        let db = Db::open_memory().unwrap();
        let peer = PeerIdentity::IrohEndpointId("phone-endpoint".into());
        let other = PeerIdentity::IrohEndpointId("other-endpoint".into());
        let redeem_at = |code: &Minted, peer: Option<&PeerIdentity>, now_ms: i64| {
            redeem(&db, &code.token, "phone", false, 0, peer, now_ms).unwrap()
        };

        let code = stored_phone_code(&db, &["/work/alpha"]);
        let minted = redeem_at(&code, Some(&peer), 2_000).expect("first redeem");
        for (peer, now_ms, why) in [
            (Some(&other), 2_100, "different endpoint"),
            (None, 2_100, "no Iroh endpoint"),
            (Some(&peer), 60_000, "expired code"),
        ] {
            assert!(redeem_at(&code, peer, now_ms).is_none(), "{why}");
        }
        assert!(db.approve_pairing(&minted.row.pairing_id, 2_200).unwrap());
        assert!(
            redeem_at(&code, Some(&peer), 2_300).is_none(),
            "approved token"
        );
        assert!(
            verify(&db, &minted.token, 2_400).is_some(),
            "refused retries leave the approved token working"
        );

        let code = stored_phone_code(&db, &["/work/alpha"]);
        let minted = redeem_at(&code, Some(&peer), 2_000).expect("first redeem");
        assert!(db.revoke_pairing(&minted.row.pairing_id, 2_100).unwrap());
        assert!(
            redeem_at(&code, Some(&peer), 2_200).is_none(),
            "revoked token"
        );
    }

    #[test]
    fn redeem_ordinary_code_is_unchanged() {
        for require_approval in [false, true] {
            for peer in [
                None,
                Some(PeerIdentity::IrohEndpointId("ordinary-peer".into())),
            ] {
                let db = Db::open_memory().unwrap();
                let code = mint(
                    TokenKind::PairingCode,
                    ScopeSet::parse("read,git"),
                    "ordinary code",
                    None,
                    Some(60_000),
                    1_000,
                );
                db.put_pairing(&code.row).unwrap();

                let minted = redeem(
                    &db,
                    &code.token,
                    "browser",
                    require_approval,
                    0,
                    peer.as_ref(),
                    2_000,
                )
                .unwrap()
                .expect("ordinary redemption remains peer independent");
                let stored = db
                    .pairing_by_id(&minted.row.pairing_id)
                    .unwrap()
                    .expect("minted row is persisted");
                assert_eq!(stored.approved_at.is_some(), !require_approval);
                assert_eq!(stored.device_kind, None);
                assert_eq!(stored.device_policy, None);
                assert_eq!(stored.bound_peer, None);
            }
        }
    }

    fn stored_phone_code(db: &Db, worktrees: &[&str]) -> Minted {
        let mut code = mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read,git"),
            "phone code",
            None,
            Some(60_000),
            1_000,
        );
        code.row.device_kind = Some("phone".into());
        code.row.device_policy = Some(
            thegn_core::device_policy::DevicePolicy::phone_default(worktrees.iter().copied())
                .to_json()
                .unwrap(),
        );
        db.put_pairing(&code.row).unwrap();
        code
    }

    #[test]
    fn lead_confinement_comes_from_the_stored_label_and_the_listener_only() {
        let db = Db::open_memory().unwrap();
        let verified = |label: &str| {
            let m = mint(
                TokenKind::Control,
                ScopeSet::parse("read,write"),
                label,
                None,
                None,
                1_000,
            );
            db.put_pairing(&m.row).unwrap();
            verify(&db, &m.token, 2_000).expect("live token verifies")
        };
        assert!(verified("lead").lead_confined);
        assert!(verified("lead:g/0").lead_confined);
        assert!(!verified("phone").lead_confined);
        assert!(verified("phone").device.is_none());
        assert!(!verified("lead-phone").lead_confined);
        // The listener only ever tightens.
        assert!(verified("phone").on_listener(true).lead_confined);
        assert!(verified("lead:g/0").on_listener(false).lead_confined);
        assert!(!AuthCtx::local_admin().lead_confined);
    }

    #[test]
    fn device_verification_loads_policy_and_peer_without_lead_confinement() {
        let db = Db::open_memory().unwrap();
        let policy = thegn_core::device_policy::DevicePolicy::phone_default(["/work"]);
        let mut device = mint(
            TokenKind::Control,
            ScopeSet::parse("read,admin"),
            "lead",
            None,
            None,
            1_000,
        );
        device.row.device_kind = Some("phone".into());
        device.row.device_policy = Some(policy.to_json().unwrap());
        device.row.bound_peer = Some("device-peer".into());
        db.put_pairing(&device.row).unwrap();

        let ctx = verify(&db, &device.token, 2_000).expect("device token verifies");
        let device_ctx = ctx.device.as_ref().expect("device context");
        assert_eq!(device_ctx.policy, policy);
        assert_eq!(device_ctx.bound_peer.as_deref(), Some("device-peer"));
        assert!(!ctx.lead_confined);
        assert!(!ctx.on_listener(true).lead_confined);
        assert!(AuthCtx::local_admin().device.is_none());

        for bad_policy in [None, Some("{not json".to_string())] {
            let mut invalid = mint(
                TokenKind::Control,
                ScopeSet::parse("read"),
                "phone",
                None,
                None,
                1_000,
            );
            invalid.row.device_kind = Some("phone".into());
            invalid.row.device_policy = bad_policy;
            db.put_pairing(&invalid.row).unwrap();
            assert!(verify(&db, &invalid.token, 2_000).is_none());
        }
    }

    #[test]
    fn verify_rejects_legacy_paired_reserved_labels_only() {
        let db = Db::open_memory().unwrap();
        let parent_id = "old-pairing-code";

        for label in ["lead", "route-to-host:{\"worktree\":\"/w\"}"] {
            let legacy = mint(
                TokenKind::Control,
                ScopeSet::parse("read"),
                label,
                Some(parent_id),
                None,
                1_000,
            );
            db.put_pairing(&legacy.row).unwrap();
            assert!(verify(&db, &legacy.token, 2_000).is_none(), "{label}");
        }

        let host_lead = mint(
            TokenKind::Control,
            ScopeSet::parse("read"),
            "lead:host-minted",
            None,
            None,
            1_000,
        );
        db.put_pairing(&host_lead.row).unwrap();
        assert!(verify(&db, &host_lead.token, 2_000).unwrap().lead_confined);

        let host_route = mint(
            TokenKind::Control,
            ScopeSet::parse("merge_add"),
            "route-to-host:{\"worktree\":\"/w\"}",
            None,
            None,
            1_000,
        );
        db.put_pairing(&host_route.row).unwrap();
        assert!(verify(&db, &host_route.token, 2_000).is_some());

        let code = mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "",
            None,
            Some(60_000),
            1_000,
        );
        db.put_pairing(&code.row).unwrap();
        let ordinary_paired = redeem(&db, &code.token, "phone", false, 0, None, 2_000)
            .unwrap()
            .expect("ordinary paired credential is minted");
        assert!(verify(&db, &ordinary_paired.token, 3_000).is_some());
    }

    #[test]
    fn pending_approval_is_distinct_only_for_the_genuine_secret() {
        let db = Db::open_memory().unwrap();
        let mut m = mint(
            TokenKind::Control,
            ScopeSet::parse("read"),
            "phone",
            None,
            None,
            1_000,
        );
        m.row.approved_at = None;
        db.put_pairing(&m.row).unwrap();
        assert_eq!(
            verify_detailed(&db, &m.token, 2_000).unwrap_err(),
            AuthFailure::PendingApproval
        );
        let (kind, parts) = parse_token(&m.token).unwrap();
        let forged = format_token(kind, &parts.id, &"0".repeat(TOKEN_SECRET_HEX));
        assert_eq!(
            verify_detailed(&db, &forged, 2_000).unwrap_err(),
            AuthFailure::Invalid,
            "a wrong secret learns nothing about the pending row"
        );
        assert_eq!(
            verify_detailed(&db, "garbage", 2_000).unwrap_err(),
            AuthFailure::Invalid
        );
        db.approve_pairing(&m.row.pairing_id, 3_000).unwrap();
        assert!(verify_detailed(&db, &m.token, 4_000).is_ok());
        db.revoke_pairing(&m.row.pairing_id, 5_000).unwrap();
        assert_eq!(
            verify_detailed(&db, &m.token, 6_000).unwrap_err(),
            AuthFailure::Invalid,
            "a revoked token is plainly invalid, never pending"
        );
    }

    /// R14: an in-process dispatch the push inbox admitted for a REMOTE sender
    /// is on a local transport but is never the local owner, and holds exactly
    /// the one capability's scope.
    #[test]
    fn an_admitted_caller_is_local_transport_but_never_the_owner() {
        let owner = AuthCtx::local_admin();
        assert!(owner.is_local() && owner.is_local_owner());

        let info = AuthCtx::admitted("info.get");
        assert!(info.is_local(), "no pairing row: the transport is local");
        assert!(!info.is_local_owner());
        assert_eq!(info.admitted.as_deref(), Some("info.get"));
        // Exactly the capability's scope (info.get is read), nothing wider.
        assert!(info.scopes.allows(Scope::Read));
        assert!(!info.scopes.allows(Scope::Write) && !info.scopes.allows(Scope::Admin));
        // User-level topics are refused unless an admission names them.
        for topic in ["notifications", "calendar:2026-03", "shares", "usage"] {
            assert!(!info.allows_user_topic(topic), "{topic}");
            assert!(owner.allows_user_topic(topic), "{topic}");
        }
        // Its own principal: never the owner's namespace, never a token's.
        assert_eq!(info.principal(), "a:info.get");
        assert_ne!(info.principal(), owner.principal());
        assert!(!info.lead_confined);

        // A write capability holds write (and read) but not git or admin.
        let write = AuthCtx::admitted("notifications.ack");
        assert!(write.scopes.allows(Scope::Write) && write.scopes.allows(Scope::Read));
        assert!(!write.scopes.allows(Scope::Git) && !write.scopes.allows(Scope::Admin));

        // The inbox's admin deny is repeated: an admin capability, or an id the
        // catalog does not know, holds no scope at all.
        for id in ["approvals.resolve", "no.such.capability"] {
            let ctx = AuthCtx::admitted(id);
            assert!(ctx.scopes.is_empty(), "{id}");
            assert!(!ctx.is_local_owner(), "{id}");
        }

        // A stored pairing is not the owner either.
        let token = AuthCtx {
            pairing_id: "0123456789abcdef".into(),
            label: String::new(),
            scopes: ScopeSet::parse("admin"),
            device: None,
            lead_confined: false,
            allow_topics: Vec::new(),
            admitted: None,
            same_user_peer: false,
        };
        assert!(!token.is_local() && !token.is_local_owner());
    }

    /// The route-to-host binding confines provider credentials; an admitted
    /// capability is not one, and an ordinary caller still needs git or admin.
    #[test]
    fn merge_routing_binding_applies_to_tokens_not_to_an_admitted_capability() {
        assert!(AuthCtx::admitted("merge.add").may_route_merge("/w"));
        assert!(AuthCtx::local_admin().may_route_merge("/w"));
        // Only the two merge capabilities are exempt; any other admission gets
        // no route-to-host exemption of its own.
        assert!(AuthCtx::admitted("merge.drain").may_route_merge("/w"));
        assert!(!AuthCtx::admitted("info.get").may_route_merge("/w"));
        assert!(!AuthCtx::admitted("sessions.list").may_route_merge("/w"));
        assert_eq!(
            AuthCtx::admitted("info.get").admitted_capability(),
            Some("info.get")
        );
        assert_eq!(AuthCtx::local_admin().admitted_capability(), None);
        let naked = AuthCtx {
            pairing_id: "0123456789abcdef".into(),
            label: "x".into(),
            scopes: ScopeSet::parse("merge_add"),
            device: None,
            lead_confined: false,
            allow_topics: Vec::new(),
            admitted: None,
            same_user_peer: false,
        };
        assert!(!naked.may_route_merge("/w"));
    }

    #[test]
    fn principals_never_collide_between_local_and_tokens() {
        let local = AuthCtx::local_admin();
        assert!(local.is_local());
        assert_eq!(local.principal(), crate::control::LOCAL_PRINCIPAL);
        let real = AuthCtx {
            pairing_id: "0123456789abcdef".into(),
            label: String::new(),
            scopes: ScopeSet::parse("read"),
            device: None,
            lead_confined: false,
            allow_topics: Vec::new(),
            admitted: None,
            same_user_peer: false,
        };
        assert_eq!(real.principal(), "t:0123456789abcdef");
        assert_ne!(real.principal(), local.principal());
    }

    #[test]
    fn a_confined_caller_never_shares_a_principal_with_the_unconfined_token() {
        let plain = AuthCtx {
            pairing_id: "0123456789abcdef".into(),
            label: "phone".into(),
            scopes: ScopeSet::parse("read,write"),
            device: None,
            lead_confined: false,
            allow_topics: Vec::new(),
            admitted: None,
            same_user_peer: false,
        };
        // The same token arriving on the Lead listener is confined.
        let confined = plain.clone().on_listener(true);
        assert!(confined.lead_confined);
        assert_eq!(confined.principal(), "l:0123456789abcdef");
        // So an idempotency record made unconfined is not replayed to it.
        assert_ne!(plain.principal(), confined.principal());
        assert_ne!(confined.principal(), AuthCtx::local_admin().principal());
        // A caller already confined by its label keys the same way.
        let lead = AuthCtx {
            lead_confined: true,
            label: "lead:g/0".into(),
            ..plain
        };
        assert_eq!(lead.principal(), confined.principal());
    }

    #[test]
    fn only_explicit_pairing_grants_and_local_admin_allow_user_topics() {
        let mut remote = AuthCtx {
            pairing_id: "0123456789abcdef".into(),
            label: String::new(),
            scopes: ScopeSet::parse("read"),
            device: None,
            lead_confined: false,
            allow_topics: vec!["weather".into()],
            admitted: None,
            same_user_peer: false,
        };
        assert!(remote.allows_user_topic("weather"));
        assert!(!remote.allows_user_topic("usage"));
        // The personal inbox is default-deny for a remote pairing: only an
        // explicit `--allow-topic notifications` opens it.
        assert!(!remote.allows_user_topic("notifications"));
        assert!(!remote.allows_user_topic("calendar:2026-03"));
        // Share URLs may embed credentials: default-deny, opened only by an
        // explicit grant of exactly that topic.
        assert!(!remote.allows_user_topic("shares"));
        // Calendar grants name the canonical month topic, not every month.
        remote.allow_topics.push("calendar:2026-03".into());
        assert!(remote.allows_user_topic("calendar:2026-03"));
        assert!(!remote.allows_user_topic("calendar:2026-04"));
        remote.allow_topics.push("notifications".into());
        assert!(remote.allows_user_topic("notifications"));
        assert!(
            !remote.allows_user_topic("shares"),
            "one grant opens one topic"
        );
        remote.allow_topics.push("shares".into());
        assert!(remote.allows_user_topic("shares"));
        remote.allow_topics.clear();
        assert!(!remote.allows_user_topic("shares"));
        assert!(!remote.allows_user_topic("weather"));
        assert!(!remote.allows_user_topic("notifications"));
        assert!(!remote.allows_user_topic("calendar:2026-03"));
        assert!(AuthCtx::local_admin().allows_user_topic("usage"));
        assert!(AuthCtx::local_admin().allows_user_topic("notifications"));
        assert!(AuthCtx::local_admin().allows_user_topic("calendar:2026-03"));
        assert!(AuthCtx::local_admin().allows_user_topic("shares"));
    }

    #[test]
    fn local_admin_holds_every_scope() {
        let ctx = AuthCtx::local_admin();
        for s in [
            Scope::Read,
            Scope::Write,
            Scope::Git,
            Scope::MergeAdd,
            Scope::Exec,
            Scope::Admin,
        ] {
            assert!(ctx.require(s).is_ok());
        }
    }

    #[test]
    fn slid_expiry_math() {
        const TTL: u64 = 300; // 300_000 ms; half = 150_000
        // Above half left: no slide.
        assert_eq!(slid_expiry(0, Some(400_000), 200_000, TTL), None);
        // Exactly half left: no slide.
        assert_eq!(slid_expiry(0, Some(350_000), 200_000, TTL), None);
        // Under half left: slide to now + ttl.
        assert_eq!(slid_expiry(0, Some(300_000), 200_000, TTL), Some(500_000));
        // Capped at created + 7 d.
        let cap = LEAD_TOKEN_MAX_LIFETIME_MS;
        assert_eq!(
            slid_expiry(0, Some(cap - 10_000), cap - 20_000, TTL),
            Some(cap)
        );
        // At the cap already: nothing to write.
        assert_eq!(slid_expiry(0, Some(cap), cap - 1_000, TTL), None);
        // Expired, no expiry, or ttl 0: never.
        assert_eq!(slid_expiry(0, Some(100), 200, TTL), None);
        assert_eq!(slid_expiry(0, None, 200, TTL), None);
        assert_eq!(slid_expiry(0, Some(300_000), 200_000, 0), None);
    }

    #[test]
    fn slid_expiry_with_cap_respects_custom_cap() {
        assert_eq!(
            slid_expiry_capped(0, Some(300_000), 200_000, 400, 450_000),
            Some(450_000)
        );
        assert_eq!(
            slid_expiry_capped(0, Some(450_000), 300_000, 400, 450_000),
            None
        );
    }

    #[test]
    fn lead_slide_still_caps_at_seven_days() {
        let cap = LEAD_TOKEN_MAX_LIFETIME_MS;
        assert_eq!(
            slid_expiry(0, Some(cap - 10_000), cap - 20_000, 300),
            Some(cap)
        );
    }

    #[test]
    fn device_token_minted_with_idle_expiry() {
        let db = Db::open_memory().unwrap();
        let code = stored_phone_code(&db, &["/work"]);
        let peer = PeerIdentity::IrohEndpointId("device-token-peer".into());
        let idle_secs = 30 * 86_400;
        let minted = redeem(
            &db,
            &code.token,
            "phone",
            false,
            idle_secs,
            Some(&peer),
            2_000,
        )
        .unwrap()
        .expect("phone pairing code redeems");
        assert_eq!(minted.row.expires_at, Some(2_000 + 30_i64 * 86_400_000));

        let ordinary_code = mint(
            TokenKind::PairingCode,
            ScopeSet::parse("read"),
            "ordinary",
            None,
            None,
            1_000,
        );
        db.put_pairing(&ordinary_code.row).unwrap();
        let ordinary = redeem(
            &db,
            &ordinary_code.token,
            "browser",
            false,
            idle_secs,
            None,
            2_000,
        )
        .unwrap()
        .expect("ordinary code redeems");
        assert_eq!(ordinary.row.expires_at, None);
    }

    fn stored_device_token(db: &Db, created_at: i64, expires_at: Option<i64>) -> (Minted, AuthCtx) {
        let policy =
            thegn_core::device_policy::DevicePolicy::phone_default(std::iter::empty::<&str>());
        let mut minted = mint(
            TokenKind::Control,
            ScopeSet::parse("read"),
            "phone",
            Some("phone-code"),
            expires_at,
            created_at,
        );
        minted.row.device_kind = Some("phone".into());
        minted.row.device_policy = Some(policy.to_json().unwrap());
        minted.row.approved_at = Some(created_at);
        db.put_pairing(&minted.row).unwrap();
        let ctx = verify(db, &minted.token, created_at).expect("device token verifies");
        (minted, ctx)
    }

    #[test]
    fn device_token_slides_when_under_half_window() {
        let db = Db::open_memory().unwrap();
        let idle_ms = 30_i64 * 86_400_000;
        let (minted, ctx) = stored_device_token(&db, 0, Some(idle_ms));
        let now = idle_ms * 6 / 10;
        slide_device_expiry(&db, &ctx, now, 30 * 86_400, 90 * 86_400);
        assert_eq!(expiry_of(&db, &minted.row.pairing_id), Some(now + idle_ms));
    }

    #[test]
    fn device_token_does_not_slide_above_half_window() {
        let db = Db::open_memory().unwrap();
        let idle_ms = 30_i64 * 86_400_000;
        let (minted, ctx) = stored_device_token(&db, 0, Some(idle_ms));
        let now = idle_ms * 4 / 10;
        slide_device_expiry(&db, &ctx, now, 30 * 86_400, 90 * 86_400);
        assert_eq!(expiry_of(&db, &minted.row.pairing_id), Some(idle_ms));
    }

    #[test]
    fn device_token_never_slides_past_hard_cap() {
        let db = Db::open_memory().unwrap();
        let day_ms = 86_400_000_i64;
        let cap = 90 * day_ms;
        let (minted, ctx) = stored_device_token(&db, 0, Some(88 * day_ms));
        slide_device_expiry(&db, &ctx, 85 * day_ms, 30 * 86_400, 90 * 86_400);
        assert_eq!(expiry_of(&db, &minted.row.pairing_id), Some(cap));
        slide_device_expiry(
            &db,
            &ctx,
            89 * day_ms + day_ms * 9 / 10,
            30 * 86_400,
            90 * 86_400,
        );
        assert_eq!(expiry_of(&db, &minted.row.pairing_id), Some(cap));
        assert!(verify(&db, &minted.token, cap + 1).is_none());
    }

    #[test]
    fn expired_device_token_is_not_revived() {
        let db = Db::open_memory().unwrap();
        let (minted, ctx) = stored_device_token(&db, 0, Some(100));
        slide_device_expiry(&db, &ctx, 101, 30 * 86_400, 90 * 86_400);
        assert_eq!(expiry_of(&db, &minted.row.pairing_id), Some(100));
        assert!(verify(&db, &minted.token, 101).is_none());

        let (revoked, revoked_ctx) = stored_device_token(&db, 0, Some(10_000));
        db.revoke_pairing(&revoked.row.pairing_id, 1).unwrap();
        slide_device_expiry(&db, &revoked_ctx, 2, 30 * 86_400, 90 * 86_400);
        assert_eq!(expiry_of(&db, &revoked.row.pairing_id), Some(10_000));
    }

    #[test]
    fn legacy_device_expiry_is_backfilled_with_hard_cap() {
        let db = Db::open_memory().unwrap();
        let (minted, ctx) = stored_device_token(&db, 0, None);
        slide_device_expiry(&db, &ctx, 80_000, 30, 90);
        assert_eq!(expiry_of(&db, &minted.row.pairing_id), Some(90_000));
    }

    fn lead_ctx(id: &str, confined: bool) -> AuthCtx {
        AuthCtx {
            pairing_id: id.into(),
            label: "lead".into(),
            scopes: ScopeSet::parse("read"),
            device: None,
            lead_confined: confined,
            allow_topics: Vec::new(),
            admitted: None,
            same_user_peer: false,
        }
    }

    fn expiry_of(db: &Db, id: &str) -> Option<i64> {
        db.pairings()
            .unwrap()
            .into_iter()
            .find(|p| p.pairing_id == id)
            .unwrap()
            .expires_at
    }

    #[test]
    fn slide_lead_expiry_moves_only_live_lead_tokens() {
        let db = Db::open_memory().unwrap();
        let ttl = 300u64;
        let live = mint(
            TokenKind::Control,
            ScopeSet::parse("read"),
            "lead",
            None,
            Some(300_000),
            0,
        );
        db.put_pairing(&live.row).unwrap();
        let id = live.row.pairing_id.clone();

        // Unconfined caller, non-Lead label, or ttl 0: untouched.
        slide_lead_expiry(&db, &lead_ctx(&id, false), 200_000, ttl);
        let mut phone = lead_ctx(&id, true);
        phone.label = "phone".into();
        slide_lead_expiry(&db, &phone, 200_000, ttl);
        slide_lead_expiry(&db, &lead_ctx(&id, true), 200_000, 0);
        assert_eq!(expiry_of(&db, &id), Some(300_000));
        // Above half: untouched.
        slide_lead_expiry(&db, &lead_ctx(&id, true), 100_000, ttl);
        assert_eq!(expiry_of(&db, &id), Some(300_000));
        // Under half: slides.
        slide_lead_expiry(&db, &lead_ctx(&id, true), 200_000, ttl);
        assert_eq!(expiry_of(&db, &id), Some(500_000));

        // Expired: never revived.
        slide_lead_expiry(&db, &lead_ctx(&id, true), 600_000, ttl);
        assert_eq!(expiry_of(&db, &id), Some(500_000));

        // Revoked: untouched.
        let gone = mint(
            TokenKind::Control,
            ScopeSet::parse("read"),
            "lead",
            None,
            Some(300_000),
            0,
        );
        db.put_pairing(&gone.row).unwrap();
        db.revoke_pairing(&gone.row.pairing_id, 1_000).unwrap();
        slide_lead_expiry(&db, &lead_ctx(&gone.row.pairing_id, true), 200_000, ttl);
        assert_eq!(expiry_of(&db, &gone.row.pairing_id), Some(300_000));
    }
}
