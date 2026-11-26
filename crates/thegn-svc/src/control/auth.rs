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
    /// The caller is the Lead ([`thegn_core::lead_confine`]): set only at
    /// authentication time, from the stored pairing label the host minted or
    /// from the listener the request arrived on. No request field reaches it.
    pub lead_confined: bool,
    /// User-level view topics this pairing may read. Local callers are unrestricted.
    pub allow_topics: Vec<String>,
}

/// `pairing_id` carried by [`AuthCtx::local_admin`]. Minted token ids are
/// 16 lowercase hex digits, so no stored credential can ever equal it.
pub const LOCAL_PAIRING_ID: &str = "local";

impl AuthCtx {
    /// Whether this is a transport-authenticated local peer rather than a
    /// stored token (it has no pairing row to revoke or expire).
    pub fn is_local(&self) -> bool {
        self.pairing_id == LOCAL_PAIRING_ID
    }

    /// Whether this principal may read a registered user-level view topic.
    pub fn allows_user_topic(&self, topic: &str) -> bool {
        self.is_local()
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
        if self.is_local() {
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
            lead_confined: false,
            allow_topics: vec!["*".into()],
        }
    }

    /// Confine this caller when it arrived on the Lead listener. Only ever
    /// tightens: a Lead-labelled token stays confined on any listener.
    #[must_use]
    pub fn on_listener(mut self, lead_listener: bool) -> Self {
        self.lead_confined |= lead_listener;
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
        // Windows named pipes reject remote clients at creation time. Internal
        // dispatch is separately authenticated before entering the router.
        Some(PeerIdentity::LocalPipe | PeerIdentity::TrustedInternal) => true,
        Some(PeerIdentity::IrohEndpointId(_) | PeerIdentity::Unavailable(_)) | None => false,
    }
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
    let mut secret_bytes = [0u8; TOKEN_SECRET_HEX / 2];
    getrandom::fill(&mut id_bytes).expect("csprng for control token id");
    getrandom::fill(&mut secret_bytes).expect("csprng for control token secret");
    let id = hex(&id_bytes);
    let secret = hex(&secret_bytes);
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
        allow_topics: Vec::new(),
    };
    Minted { token, row }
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
    if let Some(ctx) = verify(store, token, now_ms) {
        return Ok(ctx);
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
    let (kind, parts) = parse_token(token)?;
    if kind != TokenKind::Control {
        return None; // a pairing code is not a bearer credential
    }
    let row = store.pairing_for_auth(&parts.id, now_ms).ok()??;
    if !ct_eq(&row.token_hash, &hash_secret(&parts.secret)) {
        return None;
    }
    Some(AuthCtx {
        lead_confined: thegn_core::lead_confine::is_lead_label(&row.label),
        pairing_id: row.pairing_id,
        label: row.label,
        scopes: ScopeSet::parse(&row.scope),
        allow_topics: row.allow_topics,
    })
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
    let Some(next) = slid_expiry(row.created_at, row.expires_at, now_ms, ttl_secs) else {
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
    let expires_at = expires_at?;
    if ttl_secs == 0 || expires_at <= now_ms {
        return None;
    }
    let ttl_ms = i64::try_from(ttl_secs).ok()?.checked_mul(1000)?;
    if expires_at.checked_sub(now_ms)? >= ttl_ms / 2 {
        return None;
    }
    let cap = created_at.saturating_add(LEAD_TOKEN_MAX_LIFETIME_MS);
    let next = now_ms.saturating_add(ttl_ms).min(cap);
    (next > expires_at).then_some(next)
}

/// Redeem a pairing code for a fresh control token (the unauthenticated
/// `/v1/pair` flow). Verifies the code's secret hash, consumes it atomically,
/// and mints a `kind = "token"` row inheriting the code's scope. The returned
/// [`Minted`] row is already persisted. With `require_approval` the token is
/// parked (`approved_at` NULL) — unusable until `approve_pairing`.
pub fn redeem(
    store: &dyn ControlStore,
    code: &str,
    label: &str,
    require_approval: bool,
    now_ms: i64,
) -> anyhow::Result<Option<Minted>> {
    let Some((TokenKind::PairingCode, parts)) = parse_token(code) else {
        return Ok(None);
    };
    // Hash-check BEFORE consuming: a wrong secret must not burn the code.
    let Some(row) = store.pairing_code(&parts.id)? else {
        return Ok(None);
    };
    if !ct_eq(&row.token_hash, &hash_secret(&parts.secret)) {
        return Ok(None);
    }
    // Atomic single-use consume (rejects expired/revoked/already-redeemed).
    let Some(code_row) = store.redeem_pairing_code(&parts.id, now_ms)? else {
        return Ok(None);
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
    minted.row.allow_topics = code_row.allow_topics;
    store.put_pairing(&minted.row)?;
    Ok(Some(minted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::control::Scope;
    use thegn_core::db::Db;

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
        assert!(implicit_local_admin(
            true,
            None,
            Some(&PeerIdentity::LocalPipe)
        ));
        assert!(implicit_local_admin(
            true,
            Some(1000),
            Some(&PeerIdentity::TrustedInternal)
        ));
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

        let minted = redeem(&db, &code.token, "my phone", false, 2_000)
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
            redeem(&db, &code.token, "again", false, 2_500)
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
            redeem(&db, &forged, "attacker", false, 2_000)
                .unwrap()
                .is_none()
        );
        assert!(
            redeem(&db, &fresh.token, "owner", false, 2_100)
                .unwrap()
                .is_some(),
            "code survives a forged attempt"
        );
        // A control token is not redeemable.
        assert!(
            redeem(&db, &minted.token, "x", false, 2_200)
                .unwrap()
                .is_none()
        );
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
        assert!(!verified("lead-phone").lead_confined);
        // The listener only ever tightens.
        assert!(verified("phone").on_listener(true).lead_confined);
        assert!(verified("lead:g/0").on_listener(false).lead_confined);
        assert!(!AuthCtx::local_admin().lead_confined);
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

    #[test]
    fn principals_never_collide_between_local_and_tokens() {
        let local = AuthCtx::local_admin();
        assert!(local.is_local());
        assert_eq!(local.principal(), crate::control::LOCAL_PRINCIPAL);
        let real = AuthCtx {
            pairing_id: "0123456789abcdef".into(),
            label: String::new(),
            scopes: ScopeSet::parse("read"),
            lead_confined: false,
            allow_topics: Vec::new(),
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
            lead_confined: false,
            allow_topics: Vec::new(),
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
            lead_confined: false,
            allow_topics: vec!["weather".into()],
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

    fn lead_ctx(id: &str, confined: bool) -> AuthCtx {
        AuthCtx {
            pairing_id: id.into(),
            label: "lead".into(),
            scopes: ScopeSet::parse("read"),
            lead_confined: confined,
            allow_topics: Vec::new(),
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
