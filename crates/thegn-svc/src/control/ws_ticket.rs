//! Single-use WebSocket tickets for browser clients (`auth.ws_ticket`).
//!
//! A browser cannot set an `Authorization` header on a WebSocket, and a bearer
//! token must never ride in a URL (it lands in proxy and server logs). The
//! browser instead makes an ordinary authenticated `POST /v1/auth/ws-ticket`
//! (where it *can* send the header), receives a short-lived, single-use ticket,
//! and presents it in the WebSocket subprotocol list:
//!
//! ```text
//! Sec-WebSocket-Protocol: thegn.v1, thegn.ticket.tgw1_<id:16hex>_<secret:64hex>
//! ```
//!
//! The server echoes back only the non-secret [`WS_SUBPROTOCOL`]. A ticket
//! carries the minting caller's identity and scopes — never more — and is
//! consumed on its first presentation whether or not the upgrade then
//! succeeds. Tickets live in daemon memory only (a bounded map, expired entries
//! pruned on mint), are never persisted or logged, and their secret half is
//! compared in constant time against a stored sha-256.
//!
//! [`TicketBook`] is the pure, clock-injected policy; [`WsTicketStore`] adds
//! the CSPRNG, the wall clock and a mutex.

use std::collections::HashMap;
use std::sync::Mutex;

use super::auth::{self, AuthCtx};

/// The non-secret subprotocol a browser client offers and the server echoes.
pub const WS_SUBPROTOCOL: &str = "thegn.v1";
/// Subprotocol prefix carrying a ticket (`thegn.ticket.<ticket>`). Never echoed.
pub const TICKET_SUBPROTOCOL_PREFIX: &str = "thegn.ticket.";
/// Ticket string prefix (`tgw1_<id>_<secret>`), so a leaked ticket is
/// recognisable to secret scanners and never mistaken for a control token.
pub const TICKET_PREFIX: &str = "tgw1_";
/// Default ticket lifetime: long enough for a page to open its socket, short
/// enough that a leaked ticket is useless almost immediately.
pub const DEFAULT_TICKET_TTL_MS: i64 = 30_000;
/// Upper bound on live tickets held at once (per daemon).
pub const MAX_LIVE_TICKETS: usize = 1024;
/// Upper bound on live tickets one pairing may hold. A page needs one ticket
/// per socket it opens, so a handful covers any real client; the cap stops a
/// single token minting in a loop from flushing everyone else's tickets out
/// of the shared table.
pub const MAX_TICKETS_PER_PAIRING: usize = 16;

const TICKET_ID_BYTES: usize = 8;
const TICKET_SECRET_BYTES: usize = 32;

/// Who a ticket speaks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketGrant {
    /// The minting caller's identity and scopes, unchanged.
    pub ctx: AuthCtx,
    /// The grant came from a stored bearer token (as opposed to transport
    /// local-admin), so redemption re-checks that the token is still live —
    /// revoking a token also kills the tickets it minted.
    pub token_backed: bool,
}

/// A freshly minted ticket. `ticket` is shown once and never stored in clear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintedTicket {
    pub ticket: String,
    /// Unix ms after which the ticket is refused.
    pub expires_at_ms: i64,
}

/// Why a presented ticket was refused. Every variant maps to the same
/// `unauthorized` response; the distinction exists for tests only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketRejection {
    Malformed,
    /// Unknown id — never minted, already used, or evicted.
    Unknown,
    SecretMismatch,
    Expired,
}

struct Entry {
    secret_hash: String,
    grant: TicketGrant,
    expires_at_ms: i64,
}

/// The pure ticket table: no clock, no randomness, no locking.
pub struct TicketBook {
    entries: HashMap<String, Entry>,
    ttl_ms: i64,
    cap: usize,
    per_pairing_cap: usize,
}

impl TicketBook {
    pub fn new(ttl_ms: i64, cap: usize) -> Self {
        TicketBook {
            entries: HashMap::new(),
            ttl_ms: ttl_ms.max(0),
            cap: cap.max(1),
            per_pairing_cap: MAX_TICKETS_PER_PAIRING,
        }
    }

    /// Override the per-pairing live-ticket bound (at least 1).
    #[must_use]
    pub fn with_per_pairing_cap(mut self, cap: usize) -> Self {
        self.per_pairing_cap = cap.max(1);
        self
    }

    fn live_for(&self, pairing_id: &str) -> usize {
        self.entries
            .values()
            .filter(|e| e.grant.ctx.pairing_id == pairing_id)
            .count()
    }

    /// Drop the ticket of `pairing_id` closest to expiry.
    fn evict_oldest_of(&mut self, pairing_id: &str) {
        let oldest = self
            .entries
            .iter()
            .filter(|(_, e)| e.grant.ctx.pairing_id == pairing_id)
            .min_by_key(|(_, e)| e.expires_at_ms)
            .map(|(id, _)| id.clone());
        if let Some(id) = oldest {
            self.entries.remove(&id);
        }
    }

    /// The pairing holding the most live tickets (ties: the lexically
    /// smallest id, so eviction is deterministic).
    fn heaviest_pairing(&self) -> Option<String> {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for e in self.entries.values() {
            *counts.entry(e.grant.ctx.pairing_id.as_str()).or_default() += 1;
        }
        counts
            .into_iter()
            .max_by(|(ia, ca), (ib, cb)| ca.cmp(cb).then(ib.cmp(ia)))
            .map(|(id, _)| id.to_string())
    }

    /// Live (not yet consumed or pruned) entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Mint a ticket for `grant` from caller-supplied random bytes. Expired
    /// entries are pruned first. A pairing already at its own cap loses its own
    /// oldest ticket (never another pairing's). If the table is still full,
    /// the heaviest pairing loses its oldest ticket, so a burst can never grow
    /// memory without bound and a flooder pays for its own flood.
    pub fn mint(
        &mut self,
        grant: TicketGrant,
        now_ms: i64,
        id_bytes: [u8; TICKET_ID_BYTES],
        secret_bytes: [u8; TICKET_SECRET_BYTES],
    ) -> MintedTicket {
        self.entries.retain(|_, e| now_ms < e.expires_at_ms);
        while self.live_for(&grant.ctx.pairing_id) >= self.per_pairing_cap {
            self.evict_oldest_of(&grant.ctx.pairing_id);
        }
        while self.entries.len() >= self.cap {
            let Some(heaviest) = self.heaviest_pairing() else {
                break;
            };
            self.evict_oldest_of(&heaviest);
        }
        let id = auth::hex(&id_bytes);
        let secret = auth::hex(&secret_bytes);
        let expires_at_ms = now_ms.saturating_add(self.ttl_ms);
        self.entries.insert(
            id.clone(),
            Entry {
                secret_hash: auth::hash_secret(&secret),
                grant,
                expires_at_ms,
            },
        );
        MintedTicket {
            ticket: format!("{TICKET_PREFIX}{id}_{secret}"),
            expires_at_ms,
        }
    }

    /// Redeem a presented ticket. The entry is removed on the first
    /// presentation of its id — before the secret or expiry is checked — so a
    /// ticket can never be tried twice, whatever the outcome.
    pub fn redeem(&mut self, ticket: &str, now_ms: i64) -> Result<TicketGrant, TicketRejection> {
        let (id, secret) = parse_ticket(ticket).ok_or(TicketRejection::Malformed)?;
        let entry = self.entries.remove(id).ok_or(TicketRejection::Unknown)?;
        if !auth::ct_eq(&entry.secret_hash, &auth::hash_secret(secret)) {
            return Err(TicketRejection::SecretMismatch);
        }
        if now_ms >= entry.expires_at_ms {
            return Err(TicketRejection::Expired);
        }
        Ok(entry.grant)
    }
}

/// `tgw1_<id>_<secret>` → `(id, secret)`, both lowercase hex of fixed length.
fn parse_ticket(ticket: &str) -> Option<(&str, &str)> {
    let rest = ticket.strip_prefix(TICKET_PREFIX)?;
    let (id, secret) = rest.split_once('_')?;
    let is_hex = |s: &str, n: usize| {
        s.len() == n && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    (is_hex(id, TICKET_ID_BYTES * 2) && is_hex(secret, TICKET_SECRET_BYTES * 2))
        .then_some((id, secret))
}

/// The ticket offered in a `Sec-WebSocket-Protocol` header list, if any. Each
/// header value is a comma-separated list of subprotocol tokens; the first
/// `thegn.ticket.<ticket>` entry wins.
pub fn ticket_from_subprotocols<'a>(values: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    values
        .into_iter()
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .find_map(|p| p.strip_prefix(TICKET_SUBPROTOCOL_PREFIX))
        .filter(|t| !t.is_empty())
}

/// The subprotocol list a browser passes to `new WebSocket(url, protocols)`.
pub fn subprotocols_for(ticket: &str) -> [String; 2] {
    [
        WS_SUBPROTOCOL.to_string(),
        format!("{TICKET_SUBPROTOCOL_PREFIX}{ticket}"),
    ]
}

/// The daemon's ticket table: [`TicketBook`] plus the CSPRNG and a mutex.
pub struct WsTicketStore(Mutex<TicketBook>);

/// Tickets may cross from HTTP to a WebSocket listener, so only a stored
/// pairing identity can be carried; local transport authority must stay local.
/// A paired device never mints one: a ticket carries no peer, so redeeming it
/// would skip the THE-3149 Iroh peer binding and the device hard cap.
pub fn may_mint_ticket(ctx: &AuthCtx) -> bool {
    !ctx.is_local() && ctx.device.is_none()
}

impl Default for WsTicketStore {
    fn default() -> Self {
        Self::new(DEFAULT_TICKET_TTL_MS, MAX_LIVE_TICKETS)
    }
}

impl WsTicketStore {
    pub fn new(ttl_ms: i64, cap: usize) -> Self {
        WsTicketStore(Mutex::new(TicketBook::new(ttl_ms, cap)))
    }

    pub fn mint(&self, grant: TicketGrant, now_ms: i64) -> MintedTicket {
        let mut id = [0u8; TICKET_ID_BYTES];
        let mut secret = [0u8; TICKET_SECRET_BYTES];
        getrandom::fill(&mut id).expect("csprng for ws ticket id");
        getrandom::fill(&mut secret).expect("csprng for ws ticket secret");
        self.lock().mint(grant, now_ms, id, secret)
    }

    pub fn redeem(&self, ticket: &str, now_ms: i64) -> Result<TicketGrant, TicketRejection> {
        self.lock().redeem(ticket, now_ms)
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TicketBook> {
        // A panic while holding this lock cannot leave the map half-updated in
        // a way that grants access, so recover rather than poison the daemon.
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::control::{Scope, ScopeSet};

    fn grant(scopes: &str) -> TicketGrant {
        TicketGrant {
            ctx: AuthCtx {
                pairing_id: "abcd0123".into(),
                label: "browser".into(),
                scopes: ScopeSet::parse(scopes),
                device: None,
                lead_confined: false,
                allow_topics: Vec::new(),
                admitted: None,
                same_user_peer: false,
            },
            token_backed: true,
        }
    }

    #[test]
    fn local_unix_principal_cannot_mint_a_cross_listener_ticket() {
        let mut local = grant("admin");
        local.ctx = AuthCtx::local_admin();
        assert!(!may_mint_ticket(&local.ctx));
        assert!(may_mint_ticket(&grant("read").ctx));
    }

    #[test]
    fn a_paired_device_cannot_mint_a_ticket() {
        let mut device = grant("read");
        device.ctx.device = Some(crate::control::auth::DeviceCtx {
            policy: thegn_core::device_policy::DevicePolicy::phone_default(["/work"]),
            bound_peer: Some("peer".into()),
        });
        assert!(!may_mint_ticket(&device.ctx));
    }

    fn mint_at(book: &mut TicketBook, scopes: &str, now: i64, seed: u8) -> MintedTicket {
        book.mint(grant(scopes), now, [seed; 8], [seed.wrapping_add(1); 32])
    }

    #[test]
    fn a_ticket_carries_the_minting_grant_exactly_once() {
        let mut book = TicketBook::new(30_000, 8);
        let t = mint_at(&mut book, "read,write", 1_000, 1);
        assert_eq!(t.expires_at_ms, 31_000);
        assert!(t.ticket.starts_with(TICKET_PREFIX));
        let g = book.redeem(&t.ticket, 2_000).unwrap();
        assert_eq!(g, grant("read,write"));
        assert_eq!(
            book.redeem(&t.ticket, 2_001),
            Err(TicketRejection::Unknown),
            "second use is refused"
        );
    }

    #[test]
    fn an_expired_ticket_is_refused_and_still_consumed() {
        let mut book = TicketBook::new(30_000, 8);
        let t = mint_at(&mut book, "read", 0, 2);
        assert_eq!(
            book.redeem(&t.ticket, 30_000),
            Err(TicketRejection::Expired)
        );
        assert!(book.is_empty());
        let t = mint_at(&mut book, "read", 0, 3);
        assert!(book.redeem(&t.ticket, 29_999).is_ok(), "valid until expiry");
    }

    #[test]
    fn a_wrong_secret_burns_the_ticket() {
        let mut book = TicketBook::new(30_000, 8);
        let t = mint_at(&mut book, "read", 0, 4);
        let (id, _) = parse_ticket(&t.ticket).unwrap();
        let forged = format!("{TICKET_PREFIX}{id}_{}", "0".repeat(64));
        assert_eq!(
            book.redeem(&forged, 1),
            Err(TicketRejection::SecretMismatch)
        );
        assert_eq!(
            book.redeem(&t.ticket, 1),
            Err(TicketRejection::Unknown),
            "the real ticket cannot be used after any presentation of its id"
        );
    }

    #[test]
    fn a_read_ticket_carries_only_read() {
        let mut book = TicketBook::new(30_000, 8);
        let t = mint_at(&mut book, "read", 0, 5);
        let g = book.redeem(&t.ticket, 1).unwrap();
        assert!(g.ctx.require(Scope::Read).is_ok());
        assert!(g.ctx.require(Scope::Write).is_err());
    }

    #[test]
    fn malformed_and_control_token_shapes_are_refused() {
        let mut book = TicketBook::new(30_000, 8);
        for bad in [
            "",
            "tgw1_",
            "tgw1_zz_zz",
            &format!("tgc1_{}_{}", "a".repeat(8), "b".repeat(64)),
            &format!("tgw1_{}_{}", "A".repeat(16), "b".repeat(64)),
            &format!("tgw1_{}_{}", "a".repeat(16), "b".repeat(63)),
        ] {
            assert_eq!(
                book.redeem(bad, 0),
                Err(TicketRejection::Malformed),
                "{bad}"
            );
        }
    }

    #[test]
    fn mint_prunes_expired_entries_and_stays_bounded() {
        let mut book = TicketBook::new(10, 3);
        for seed in 0..3 {
            mint_at(&mut book, "read", 0, seed);
        }
        assert_eq!(book.len(), 3);
        // All three expired at t=10: the next mint prunes them.
        mint_at(&mut book, "read", 10, 9);
        assert_eq!(book.len(), 1);
        // Live overflow evicts the entry closest to expiry, never grows.
        let first = mint_at(&mut book, "read", 11, 20);
        mint_at(&mut book, "read", 12, 21);
        let last = mint_at(&mut book, "read", 13, 22);
        assert_eq!(book.len(), 3);
        assert!(book.redeem(&last.ticket, 14).is_ok());
        assert!(
            book.redeem(&first.ticket, 14).is_ok(),
            "the t=10 ticket was evicted, not `first`"
        );
    }

    fn grant_for(pairing: &str) -> TicketGrant {
        let mut g = grant("read");
        g.ctx.pairing_id = pairing.into();
        g
    }

    /// L3: one token minting in a loop evicts only its own tickets, so another
    /// pairing's ticket survives the flood.
    #[test]
    fn a_flooding_pairing_cannot_evict_another_pairings_ticket() {
        let mut book = TicketBook::new(30_000, 32).with_per_pairing_cap(4);
        let victim = book.mint(grant_for("victim"), 0, [200; 8], [201; 32]);
        for seed in 0..100u8 {
            book.mint(
                grant_for("flooder"),
                1 + i64::from(seed),
                [seed; 8],
                [seed; 32],
            );
        }
        assert_eq!(
            book.live_for("flooder"),
            4,
            "the flooder is held to its cap"
        );
        assert!(
            book.redeem(&victim.ticket, 200).is_ok(),
            "the victim's ticket survived the flood"
        );
    }

    /// L3: even with the shared table full, the pairing holding the most
    /// tickets pays, not the newcomer's neighbours.
    #[test]
    fn a_full_table_evicts_from_the_heaviest_pairing() {
        let mut book = TicketBook::new(30_000, 4).with_per_pairing_cap(8);
        let small = book.mint(grant_for("small"), 0, [1; 8], [1; 32]);
        for seed in 10..13u8 {
            book.mint(grant_for("heavy"), i64::from(seed), [seed; 8], [seed; 32]);
        }
        book.mint(grant_for("other"), 50, [60; 8], [60; 32]);
        assert!(
            book.redeem(&small.ticket, 51).is_ok(),
            "the oldest ticket overall was NOT evicted; the heavy pairing's was"
        );
        assert_eq!(book.live_for("heavy"), 2);
    }

    #[test]
    fn eviction_drops_the_soonest_expiring_ticket() {
        let mut book = TicketBook::new(100, 2);
        let a = mint_at(&mut book, "read", 0, 1);
        let b = mint_at(&mut book, "read", 1, 2);
        let c = mint_at(&mut book, "read", 2, 3);
        assert_eq!(book.redeem(&a.ticket, 3), Err(TicketRejection::Unknown));
        assert!(book.redeem(&b.ticket, 3).is_ok());
        assert!(book.redeem(&c.ticket, 3).is_ok());
    }

    #[test]
    fn subprotocol_parsing_finds_the_ticket_only() {
        assert_eq!(
            ticket_from_subprotocols(["thegn.v1, thegn.ticket.tgw1_x"]),
            Some("tgw1_x")
        );
        assert_eq!(
            ticket_from_subprotocols(["thegn.v1", "thegn.ticket.t2"]),
            Some("t2")
        );
        assert_eq!(ticket_from_subprotocols(["thegn.v1"]), None);
        assert_eq!(ticket_from_subprotocols(["thegn.ticket."]), None);
        assert_eq!(ticket_from_subprotocols(std::iter::empty()), None);
        let [plain, secret] = subprotocols_for("tgw1_q");
        assert_eq!(plain, WS_SUBPROTOCOL);
        assert_eq!(secret, "thegn.ticket.tgw1_q");
    }

    #[test]
    fn store_mints_distinct_random_tickets() {
        let store = WsTicketStore::default();
        let a = store.mint(grant("read"), 0);
        let b = store.mint(grant("read"), 0);
        assert_ne!(a.ticket, b.ticket);
        assert_eq!(a.expires_at_ms, DEFAULT_TICKET_TTL_MS);
        assert_eq!(store.len(), 2);
        assert!(store.redeem(&a.ticket, 1).is_ok());
        assert!(store.redeem(&a.ticket, 1).is_err());
    }
}
