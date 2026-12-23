//! Pure idempotency state machine for control API mutations.
//!
//! Persistence is provided by [`crate::store::IdempotencyStore`]. This module
//! owns the decisions so the HTTP layer can apply them consistently without
//! bringing HTTP or async dependencies into `thegn-core`.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use sha2::{Digest, Sha256};

use crate::store::IdempotencyStore;

/// Completed rows live for one day, and so do `Unknown` ones (measured from
/// when they were claimed): after that the key is simply gone, exactly as for a
/// completed row. In-flight rows are never evicted; a restart turns them into
/// `Unknown`.
pub const IDEMPOTENCY_TTL_MS: i64 = 24 * 60 * 60 * 1_000;
/// Shortest and longest accepted `Idempotency-Key` (R8 design A: a 128-bit
/// base64url value is 22 characters; a 32-character hex UUID is the longest).
pub const KEY_MIN_LEN: usize = 22;
pub const KEY_MAX_LEN: usize = 32;
/// Maximum number of rows retained for a principal, excluding in-flight rows
/// when selecting completed rows to evict.
pub const IDEMPOTENCY_ROWS_PER_PRINCIPAL: usize = 2_000;
/// Response bodies larger than this are represented by status and `truncated`
/// metadata only.
pub const IDEMPOTENCY_BODY_MAX_BYTES: usize = 64 * 1024;

/// Whether `key` is an acceptable `Idempotency-Key`: `[A-Za-z0-9_-]` and
/// [`KEY_MIN_LEN`]..=[`KEY_MAX_LEN`] characters. A key is not a credential, but
/// it is stored and logged, so its alphabet is closed.
pub fn valid_key(key: &str) -> bool {
    (KEY_MIN_LEN..=KEY_MAX_LEN).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Capabilities whose reply carries bearer material (a pairing code, a
/// WebSocket ticket, a key, a diagnostic dump). Their replies are NEVER
/// stored: a replay answers the stored status without a body, and the caller
/// maps that to `409 already_applied`. The list only grows; a new
/// secret-bearing mutation is added here in the change that adds it.
pub const UNCACHEABLE_REPLY_CAPABILITIES: &[&str] = &[
    "pairings.issue",
    "auth.ws_ticket",
    "doctor.bundle",
    "secret.set",
    "secret.migrate",
    "secret.ssh.rotate",
];

/// Whether a reply of `capability` may be stored for replay.
pub fn reply_is_cacheable(capability: &str) -> bool {
    !UNCACHEABLE_REPLY_CAPABILITIES.contains(&capability)
}

/// A stable digest of the request fields that determine mutation behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Fingerprint(pub [u8; 32]);

/// Hash the capability, canonical JSON body, and path parameters with
/// unambiguous length boundaries. The domain tag prevents accidental reuse of
/// this digest for another purpose.
pub fn fingerprint(capability: &str, canonical_body: &[u8], path_params: &[&str]) -> Fingerprint {
    let mut hasher = Sha256::new();
    hasher.update(b"thegn-control-idempotency-fingerprint-v1\0");
    hash_field(&mut hasher, capability.as_bytes());
    hash_field(&mut hasher, canonical_body);
    hasher.update((path_params.len() as u64).to_be_bytes());
    for param in path_params {
        hash_field(&mut hasher, param.as_bytes());
    }
    Fingerprint(hasher.finalize().into())
}

fn hash_field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

/// The durable identity is scoped to the authenticated principal.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct IdempotencyKey {
    pub principal: String,
    pub key: String,
}

/// A cached response. Large bodies are intentionally omitted while preserving
/// status and code so callers can report that an exact body replay is absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredResponse {
    pub status: u16,
    pub code: Option<String>,
    /// The reply body, when one was stored.
    pub body: Option<Vec<u8>>,
    /// The reply had a body that was deliberately not kept (over the size cap,
    /// or a secret-bearing capability). A replay of such a row has a status
    /// but no body to return.
    pub truncated: bool,
}

impl StoredResponse {
    /// Store the reply of `capability`, withholding the body and envelope
    /// `code` when the capability's reply is secret-bearing (see
    /// [`UNCACHEABLE_REPLY_CAPABILITIES`]); the body is also withheld over the
    /// size cap.
    pub fn for_capability(
        capability: &str,
        status: u16,
        code: Option<String>,
        body: Option<Vec<u8>>,
    ) -> Self {
        if reply_is_cacheable(capability) {
            Self::capped(status, code, body)
        } else {
            Self {
                status,
                code: None,
                body: None,
                truncated: body.is_some(),
            }
        }
    }

    pub fn capped(status: u16, code: Option<String>, body: Option<Vec<u8>>) -> Self {
        match body {
            Some(body) if body.len() > IDEMPOTENCY_BODY_MAX_BYTES => Self {
                status,
                code,
                body: None,
                truncated: true,
            },
            body => Self {
                status,
                code,
                body,
                truncated: false,
            },
        }
    }
}

/// State persisted for one idempotency key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotencyState {
    InFlight,
    Done(StoredResponse),
    /// The original process stopped after claiming the key and before storing
    /// a response. The mutation may or may not have taken effect.
    Unknown,
}

/// Complete durable row. `epoch` identifies the daemon process that began the
/// mutation; a different current epoch converts `InFlight` to `Unknown`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdempotencyRecord {
    pub identity: IdempotencyKey,
    pub capability: String,
    pub fingerprint: Fingerprint,
    pub state: IdempotencyState,
    pub epoch: String,
    pub created_ms: i64,
    pub completed_ms: Option<i64>,
}

/// Result of beginning a request with an idempotency identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BeginOutcome {
    /// The caller owns the new record and may run the mutation.
    Started,
    /// The matching request is already executing in this daemon epoch.
    InProgress,
    /// The request completed and can be replayed without executing it again.
    /// A response with `truncated` set kept no body (over the cap, or a
    /// secret-bearing capability): the caller answers `409 already_applied`.
    Replay(StoredResponse),
    /// The same key was presented for a different request.
    FingerprintMismatch,
    /// The prior process may have applied the mutation before it stopped.
    OutcomeUnknown,
}

/// In-memory reference model for the durable store contract and focused tests.
/// It deliberately has no timers, tasks, globals, or external I/O.
#[derive(Debug, Default, Clone)]
pub struct IdempotencyStateMachine {
    rows: BTreeMap<IdempotencyKey, IdempotencyRecord>,
}

impl IdempotencyStateMachine {
    pub fn begin(&mut self, mut record: IdempotencyRecord, current_epoch: &str) -> BeginOutcome {
        self.evict(record.created_ms);
        let identity = record.identity.clone();
        if let Some(existing) = self.rows.get_mut(&identity) {
            return classify_existing(existing, record.fingerprint, current_epoch);
        }
        record.epoch = current_epoch.to_owned();
        record.state = IdempotencyState::InFlight;
        record.completed_ms = None;
        self.rows.insert(identity, record);
        BeginOutcome::Started
    }

    /// Classify an existing row without creating one. A prior-epoch in-flight
    /// row is durably represented as `Unknown` from this point onward.
    pub fn replay(
        &mut self,
        identity: &IdempotencyKey,
        fingerprint: Fingerprint,
        current_epoch: &str,
    ) -> Option<BeginOutcome> {
        self.rows
            .get_mut(identity)
            .map(|row| classify_existing(row, fingerprint, current_epoch))
    }

    /// Complete a claimed request. Returns false if the row is absent or no
    /// longer in flight.
    pub fn complete(
        &mut self,
        identity: &IdempotencyKey,
        response: StoredResponse,
        completed_ms: i64,
    ) -> bool {
        let Some(row) = self.rows.get_mut(identity) else {
            return false;
        };
        if row.state != IdempotencyState::InFlight {
            return false;
        }
        row.state = IdempotencyState::Done(response);
        row.completed_ms = Some(completed_ms);
        true
    }

    /// Drop expired completed and unknown rows, then oldest completed rows
    /// above the per-principal limit. In-flight rows are never removed.
    pub fn evict(&mut self, now_ms: i64) -> Vec<IdempotencyKey> {
        let expiry = now_ms.saturating_sub(IDEMPOTENCY_TTL_MS);
        let mut removed = Vec::new();
        self.rows.retain(|identity, row| {
            let expired = match &row.state {
                IdempotencyState::Done(_) => {
                    row.completed_ms.is_some_and(|completed| completed < expiry)
                }
                IdempotencyState::Unknown => row.created_ms < expiry,
                IdempotencyState::InFlight => false,
            };
            if expired {
                removed.push(identity.clone());
                false
            } else {
                true
            }
        });

        let principals: Vec<String> = self
            .rows
            .keys()
            .map(|identity| identity.principal.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        for principal in principals {
            let mut completed: Vec<(i64, IdempotencyKey)> = self
                .rows
                .iter()
                .filter_map(|(identity, row)| {
                    (identity.principal == principal
                        && matches!(&row.state, IdempotencyState::Done(_)))
                    .then_some((row.completed_ms.unwrap_or(row.created_ms), identity.clone()))
                })
                .collect();
            completed.sort();
            let count = self
                .rows
                .keys()
                .filter(|identity| identity.principal == principal)
                .count();
            let excess = count.saturating_sub(IDEMPOTENCY_ROWS_PER_PRINCIPAL);
            for (_, identity) in completed.into_iter().take(excess) {
                if self.rows.remove(&identity).is_some() {
                    removed.push(identity);
                }
            }
        }
        removed
    }

    pub fn get(&self, identity: &IdempotencyKey) -> Option<&IdempotencyRecord> {
        self.rows.get(identity)
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// Begin a request against a durable store: the one entry point R1b calls.
///
/// Runs throttled retention maintenance, then claims the
/// key atomically. When the key already exists the outcome is decided by
/// [`classify_existing`]; a row left `InFlight` by an earlier daemon epoch is
/// persisted as `Unknown` so no later request can mistake it for running work
/// or re-execute it. A row evicted between the failed claim and the read is
/// claimed once more.
pub fn begin_in<S: IdempotencyStore + ?Sized>(
    store: &S,
    claim: IdempotencyRecord,
    current_epoch: &str,
    now_ms: i64,
) -> Result<BeginOutcome> {
    store.evict_idempotency_if_due(now_ms)?;
    let claim = IdempotencyRecord {
        epoch: current_epoch.to_owned(),
        state: IdempotencyState::InFlight,
        completed_ms: None,
        ..claim
    };
    for _ in 0..2 {
        if store.insert_idempotency_if_absent(&claim)? {
            return Ok(BeginOutcome::Started);
        }
        let Some(mut existing) = store.idempotency_record(&claim.identity)? else {
            continue;
        };
        let was_in_flight = existing.state == IdempotencyState::InFlight;
        let outcome = classify_existing(&mut existing, claim.fingerprint, current_epoch);
        if was_in_flight && existing.state == IdempotencyState::Unknown {
            store.mark_idempotency_unknown(&claim.identity)?;
        }
        return Ok(outcome);
    }
    bail!(
        "idempotency claim for {} raced with eviction twice",
        claim.identity.key
    )
}

/// Record the reply of a claimed request. Returns false when the claim is no
/// longer ours (the row is gone, or a restart already made it `Unknown`).
pub fn complete_in<S: IdempotencyStore + ?Sized>(
    store: &S,
    claim: &IdempotencyRecord,
    response: StoredResponse,
    completed_ms: i64,
) -> Result<bool> {
    let done = IdempotencyRecord {
        state: IdempotencyState::Done(response),
        completed_ms: Some(completed_ms),
        ..claim.clone()
    };
    store.complete_idempotency(&done, completed_ms)
}

/// What to do with a claimed key once the handler has answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyDisposition {
    /// The reply is a deterministic answer to this request: store it and
    /// replay it for every duplicate.
    Record,
    /// The handler declined before doing anything (an admission refusal that
    /// says `retryable`, a 429, or an authorization failure): free the key so
    /// the retry with the SAME key is a fresh attempt. Storing such a reply
    /// would make every retry of a rate-limited call replay the refusal
    /// forever.
    Release,
    /// The handler failed in a way that may have left a side effect behind (a
    /// timeout or a 5xx that does not say `retryable`): the outcome is
    /// uncertain, so the key answers `outcome_unknown` instead of either
    /// replaying the failure or running the work a second time.
    Unknown,
}

/// Decide the fate of a claimed key from the handler's reply. Pure.
/// `envelope_retryable` is the error envelope's own `retryable` flag.
pub fn classify_reply(status: u16, envelope_retryable: bool) -> ReplyDisposition {
    match status {
        401 | 403 | 429 => ReplyDisposition::Release,
        _ if envelope_retryable => ReplyDisposition::Release,
        408 | 500..=599 => ReplyDisposition::Unknown,
        _ => ReplyDisposition::Record,
    }
}

/// Give a claimed key back: the handler did nothing, so the next request with
/// this key starts fresh. Returns false when the claim is no longer ours.
pub fn release_in<S: IdempotencyStore + ?Sized>(
    store: &S,
    claim: &IdempotencyRecord,
) -> Result<bool> {
    store.release_idempotency(claim)
}

fn classify_existing(
    row: &mut IdempotencyRecord,
    requested_fingerprint: Fingerprint,
    current_epoch: &str,
) -> BeginOutcome {
    if row.fingerprint != requested_fingerprint {
        return BeginOutcome::FingerprintMismatch;
    }
    if row.state == IdempotencyState::InFlight && row.epoch != current_epoch {
        row.state = IdempotencyState::Unknown;
    }
    match &row.state {
        IdempotencyState::InFlight => BeginOutcome::InProgress,
        IdempotencyState::Done(response) => BeginOutcome::Replay(response.clone()),
        IdempotencyState::Unknown => BeginOutcome::OutcomeUnknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(key: &str) -> IdempotencyKey {
        IdempotencyKey {
            principal: "t:pairing-1".into(),
            key: key.into(),
        }
    }

    fn record(key: &str, epoch: &str, fp: Fingerprint) -> IdempotencyRecord {
        IdempotencyRecord {
            identity: identity(key),
            capability: "worktrees.create".into(),
            fingerprint: fp,
            state: IdempotencyState::InFlight,
            epoch: epoch.into(),
            created_ms: 10,
            completed_ms: None,
        }
    }

    fn fp(seed: u8) -> Fingerprint {
        Fingerprint([seed; 32])
    }

    #[test]
    fn fingerprint_separates_fields_and_parameter_boundaries() {
        assert_ne!(fingerprint("ab", b"c", &[]), fingerprint("a", b"bc", &[]));
        assert_ne!(
            fingerprint("cap", b"{}", &["ab", "c"]),
            fingerprint("cap", b"{}", &["a", "bc"])
        );
        assert_eq!(
            fingerprint("cap", b"{}", &["x"]),
            fingerprint("cap", b"{}", &["x"])
        );
    }

    #[test]
    fn begin_claims_once_and_rejects_a_changed_fingerprint() {
        let mut state = IdempotencyStateMachine::default();
        assert_eq!(
            state.begin(record("k", "e1", fp(1)), "e1"),
            BeginOutcome::Started
        );
        assert_eq!(
            state.begin(record("k", "e1", fp(1)), "e1"),
            BeginOutcome::InProgress
        );
        assert_eq!(
            state.begin(record("k", "e1", fp(2)), "e1"),
            BeginOutcome::FingerprintMismatch
        );
        assert_eq!(state.len(), 1);
    }

    #[test]
    fn reply_disposition_separates_answers_refusals_and_uncertainty() {
        use ReplyDisposition::*;
        for (status, retryable, want) in [
            (200, false, Record),
            (201, false, Record),
            (400, false, Record),
            (404, false, Record),
            (409, false, Record),
            (413, false, Record),
            (401, false, Release),
            (403, false, Release),
            (429, false, Release),
            (409, true, Release),
            (503, true, Release),
            (500, false, Unknown),
            (503, false, Unknown),
            (504, false, Unknown),
            (408, false, Unknown),
        ] {
            assert_eq!(
                classify_reply(status, retryable),
                want,
                "{status} {retryable}"
            );
        }
    }

    #[test]
    fn missing_identities_are_noops() {
        let mut state = IdempotencyStateMachine::default();
        let key = identity("absent");
        assert_eq!(state.replay(&key, fp(1), "e1"), None);
        assert!(!state.complete(&key, StoredResponse::capped(200, None, None), 10,));
        assert_eq!(state.get(&key), None);
        assert!(state.is_empty());
        assert!(state.evict(10).is_empty());
    }

    #[test]
    fn complete_is_single_transition_and_replay_returns_the_response() {
        let mut state = IdempotencyStateMachine::default();
        let row = record("k", "e1", fp(1));
        let key = row.identity.clone();
        assert_eq!(state.begin(row, "e1"), BeginOutcome::Started);
        let response = StoredResponse::capped(201, Some("created".into()), Some(b"ok".to_vec()));
        assert!(state.complete(&key, response.clone(), 20));
        assert!(!state.complete(&key, response.clone(), 21));
        assert_eq!(
            state.replay(&key, fp(1), "e1"),
            Some(BeginOutcome::Replay(response))
        );
    }

    #[test]
    fn a_prior_epoch_in_flight_request_becomes_unknown() {
        let mut state = IdempotencyStateMachine::default();
        let row = record("k", "old", fp(1));
        let key = row.identity.clone();
        state.begin(row, "old");
        assert_eq!(
            state.replay(&key, fp(1), "new"),
            Some(BeginOutcome::OutcomeUnknown)
        );
        assert_eq!(state.get(&key).unwrap().state, IdempotencyState::Unknown);
        assert_eq!(
            state.replay(&key, fp(1), "new"),
            Some(BeginOutcome::OutcomeUnknown)
        );
    }

    #[test]
    fn mismatch_is_reported_before_epoch_uncertainty() {
        let mut state = IdempotencyStateMachine::default();
        let row = record("k", "old", fp(1));
        let key = row.identity.clone();
        state.begin(row, "old");
        assert_eq!(
            state.replay(&key, fp(2), "new"),
            Some(BeginOutcome::FingerprintMismatch)
        );
        assert_eq!(state.get(&key).unwrap().state, IdempotencyState::InFlight);
    }

    #[test]
    fn oversized_response_keeps_status_and_code_but_discards_body() {
        let response = StoredResponse::capped(
            200,
            Some("ok".into()),
            Some(vec![0; IDEMPOTENCY_BODY_MAX_BYTES + 1]),
        );
        assert_eq!(response.status, 200);
        assert_eq!(response.code.as_deref(), Some("ok"));
        assert_eq!(response.body, None);
        assert!(response.truncated);
        assert!(
            !StoredResponse::capped(200, None, Some(vec![0; IDEMPOTENCY_BODY_MAX_BYTES])).truncated
        );
    }

    #[test]
    fn eviction_removes_expired_then_oldest_done_but_never_in_flight_or_unknown() {
        let mut state = IdempotencyStateMachine::default();
        let first = record("first", "e1", fp(1));
        let first_key = first.identity.clone();
        state.begin(first, "e1");
        state.complete(&first_key, StoredResponse::capped(200, None, None), 10);

        let expired = record("expired", "e1", fp(2));
        let expired_key = expired.identity.clone();
        state.begin(expired, "e1");
        state.complete(&expired_key, StoredResponse::capped(200, None, None), 10);

        let inflight = record("inflight", "e1", fp(3));
        let inflight_key = inflight.identity.clone();
        state.begin(inflight, "e1");
        let mut unknown = record("unknown", "old", fp(4));
        unknown.created_ms = IDEMPOTENCY_TTL_MS;
        let unknown_key = unknown.identity.clone();
        state.begin(unknown, "old");
        assert_eq!(
            state.replay(&unknown_key, fp(4), "e2"),
            Some(BeginOutcome::OutcomeUnknown)
        );

        let removed = state.evict(10 + IDEMPOTENCY_TTL_MS + 1);
        assert!(removed.contains(&first_key));
        assert!(removed.contains(&expired_key));
        assert!(state.get(&inflight_key).is_some());
        assert_eq!(
            state.get(&unknown_key).unwrap().state,
            IdempotencyState::Unknown
        );
    }

    #[test]
    fn eviction_caps_completed_rows_per_principal_and_keeps_inflight() {
        let mut state = IdempotencyStateMachine::default();
        for n in 0..IDEMPOTENCY_ROWS_PER_PRINCIPAL {
            let row = record(&format!("k{n}"), "e1", fp((n % 255) as u8));
            let key = row.identity.clone();
            state.begin(row, "e1");
            state.complete(&key, StoredResponse::capped(200, None, None), n as i64);
        }
        let active = record("active", "e1", fp(99));
        let active_key = active.identity.clone();
        state.begin(active, "e1");
        let removed = state.evict(50_000);
        assert_eq!(removed.len(), 1);
        assert!(state.get(&identity("k0")).is_none());
        assert!(state.get(&active_key).is_some());
        assert_eq!(state.len(), IDEMPOTENCY_ROWS_PER_PRINCIPAL);
    }

    #[test]
    fn keys_have_a_closed_alphabet_and_length() {
        assert!(valid_key("AbCdEfGhIjKlMnOpQrStUv"));
        assert!(valid_key(&"a".repeat(KEY_MAX_LEN)));
        assert!(!valid_key(&"a".repeat(KEY_MIN_LEN - 1)));
        assert!(!valid_key(&"a".repeat(KEY_MAX_LEN + 1)));
        assert!(!valid_key("AbCdEfGhIjKlMnOpQrSt U"));
        assert!(!valid_key("AbCdEfGhIjKlMnOpQrStU\n"));
        assert!(!valid_key("AbCdEfGhIjKlMnOpQrStU\u{e9}"));
    }

    #[test]
    fn secret_bearing_replies_are_never_stored() {
        for capability in UNCACHEABLE_REPLY_CAPABILITIES {
            assert!(
                thegn_proto::capability::lookup(capability).is_some(),
                "{capability} is not a catalog capability"
            );
            let stored = StoredResponse::for_capability(
                capability,
                200,
                Some("envelope-secret".into()),
                Some(b"{\"token\":\"s3cret\"}".to_vec()),
            );
            assert_eq!(stored.body, None, "{capability}");
            assert_eq!(stored.code, None, "{capability}");
            assert!(stored.truncated, "{capability}");
            assert_eq!(stored.status, 200);
        }
        let ordinary = StoredResponse::for_capability(
            "worktrees.create",
            201,
            Some("created".into()),
            Some(b"{}".to_vec()),
        );
        assert_eq!(ordinary.body.as_deref(), Some(b"{}".as_slice()));
        assert_eq!(ordinary.code.as_deref(), Some("created"));
        assert!(!ordinary.truncated);
        let empty = StoredResponse::for_capability("pairings.issue", 204, None, None);
        assert!(!empty.truncated, "no body existed, so nothing was withheld");
    }

    #[test]
    fn an_unknown_row_expires_with_the_ttl_but_an_in_flight_row_never_does() {
        let mut state = IdempotencyStateMachine::default();
        let unknown = record("unknown", "old", fp(1));
        let unknown_key = unknown.identity.clone();
        state.begin(unknown, "old");
        state.replay(&unknown_key, fp(1), "new");
        let inflight = record("inflight", "e1", fp(2));
        let inflight_key = inflight.identity.clone();
        state.begin(inflight, "e1");
        assert!(state.evict(10 + IDEMPOTENCY_TTL_MS).is_empty());
        assert_eq!(state.evict(10 + IDEMPOTENCY_TTL_MS + 1), vec![unknown_key]);
        assert!(state.get(&inflight_key).is_some());
    }

    mod durable {
        use super::*;
        use crate::db::Db;

        fn claim(principal: &str, key: &str, fingerprint: Fingerprint) -> IdempotencyRecord {
            IdempotencyRecord {
                identity: IdempotencyKey {
                    principal: principal.into(),
                    key: key.into(),
                },
                capability: "worktrees.create".into(),
                fingerprint,
                state: IdempotencyState::InFlight,
                epoch: String::new(),
                created_ms: 1_000,
                completed_ms: None,
            }
        }

        #[test]
        fn begin_complete_and_replay_through_the_store() {
            let db = Db::open_memory().unwrap();
            let row = claim("t:a", "k", fp(1));
            assert_eq!(
                begin_in(&db, row.clone(), "e1", 1_000).unwrap(),
                BeginOutcome::Started
            );
            assert_eq!(
                begin_in(&db, row.clone(), "e1", 1_001).unwrap(),
                BeginOutcome::InProgress
            );
            assert_eq!(
                begin_in(&db, claim("t:a", "k", fp(2)), "e1", 1_002).unwrap(),
                BeginOutcome::FingerprintMismatch,
                "the same key for another request is never a replay"
            );
            let reply = StoredResponse::for_capability(
                "worktrees.create",
                201,
                None,
                Some(b"{\"id\":1}".to_vec()),
            );
            let claimed = IdempotencyRecord {
                epoch: "e1".into(),
                ..row.clone()
            };
            assert!(complete_in(&db, &claimed, reply.clone(), 1_500).unwrap());
            assert!(
                !complete_in(&db, &claimed, reply.clone(), 1_501).unwrap(),
                "completes once"
            );
            assert_eq!(
                begin_in(&db, row, "e1", 1_600).unwrap(),
                BeginOutcome::Replay(reply)
            );
        }

        #[test]
        fn keys_are_scoped_to_the_principal() {
            let db = Db::open_memory().unwrap();
            assert_eq!(
                begin_in(&db, claim("t:a", "k", fp(1)), "e1", 1_000).unwrap(),
                BeginOutcome::Started
            );
            assert_eq!(
                begin_in(&db, claim("t:b", "k", fp(9)), "e1", 1_000).unwrap(),
                BeginOutcome::Started,
                "another pairing's identical key neither collides nor reads the first reply"
            );
            let claimed = IdempotencyRecord {
                epoch: "e1".into(),
                ..claim("t:a", "k", fp(1))
            };
            complete_in(
                &db,
                &claimed,
                StoredResponse::capped(200, None, Some(b"mine".to_vec())),
                1_100,
            )
            .unwrap();
            assert_eq!(
                begin_in(&db, claim("t:b", "k", fp(9)), "e1", 1_200).unwrap(),
                BeginOutcome::InProgress,
                "b still sees only its own in-flight claim"
            );
        }

        #[test]
        fn a_claim_from_a_dead_daemon_becomes_unknown_and_stays_unknown() {
            let db = Db::open_memory().unwrap();
            let row = claim("t:a", "k", fp(1));
            begin_in(&db, row.clone(), "old", 1_000).unwrap();
            assert_eq!(
                begin_in(&db, row.clone(), "new", 2_000).unwrap(),
                BeginOutcome::OutcomeUnknown
            );
            let stored = db.idempotency_record(&row.identity).unwrap().unwrap();
            assert_eq!(
                stored.state,
                IdempotencyState::Unknown,
                "persisted, not recomputed"
            );
            assert_eq!(
                begin_in(&db, row.clone(), "new", 3_000).unwrap(),
                BeginOutcome::OutcomeUnknown
            );
            let late = IdempotencyRecord {
                epoch: "old".into(),
                ..row.clone()
            };
            assert!(
                !complete_in(&db, &late, StoredResponse::capped(200, None, None), 3_100).unwrap(),
                "the dead epoch's late reply can never turn Unknown into a success"
            );
            assert_eq!(
                begin_in(&db, row, "new", 4_000).unwrap(),
                BeginOutcome::OutcomeUnknown
            );
        }

        #[test]
        fn begin_evicts_expired_rows_so_the_key_becomes_free() {
            let db = Db::open_memory().unwrap();
            let row = claim("t:a", "k", fp(1));
            begin_in(&db, row.clone(), "e1", 1_000).unwrap();
            let claimed = IdempotencyRecord {
                epoch: "e1".into(),
                ..row.clone()
            };
            complete_in(
                &db,
                &claimed,
                StoredResponse::capped(200, None, None),
                1_000,
            )
            .unwrap();
            let later = 1_000 + IDEMPOTENCY_TTL_MS + 1;
            assert_eq!(
                begin_in(&db, row, "e1", later).unwrap(),
                BeginOutcome::Started
            );
        }

        #[test]
        fn a_released_claim_frees_the_key_for_a_fresh_attempt() {
            let db = Db::open_memory().unwrap();
            let row = claim("t:a", "k", fp(1));
            assert_eq!(
                begin_in(&db, row.clone(), "e1", 1_000).unwrap(),
                BeginOutcome::Started
            );
            let claimed = IdempotencyRecord {
                epoch: "e1".into(),
                ..row.clone()
            };
            assert!(release_in(&db, &claimed).unwrap());
            assert!(!release_in(&db, &claimed).unwrap(), "released once");
            assert_eq!(
                begin_in(&db, row.clone(), "e1", 1_100).unwrap(),
                BeginOutcome::Started,
                "the retry with the same key runs"
            );
            // A completed row is never released: its work happened.
            let claimed = IdempotencyRecord {
                epoch: "e1".into(),
                ..row
            };
            complete_in(
                &db,
                &claimed,
                StoredResponse::capped(200, None, None),
                1_200,
            )
            .unwrap();
            assert!(!release_in(&db, &claimed).unwrap());
        }

        /// A store whose claim always fails and whose read never finds the row:
        /// the "evicted between claim and read" race, forever.
        struct Vanishing(Db);
        impl IdempotencyStore for Vanishing {
            fn idempotency_record(&self, _: &IdempotencyKey) -> Result<Option<IdempotencyRecord>> {
                Ok(None)
            }
            fn insert_idempotency_if_absent(&self, _: &IdempotencyRecord) -> Result<bool> {
                Ok(false)
            }
            fn complete_idempotency(&self, r: &IdempotencyRecord, at: i64) -> Result<bool> {
                self.0.complete_idempotency(r, at)
            }
            fn mark_idempotency_unknown(&self, i: &IdempotencyKey) -> Result<bool> {
                self.0.mark_idempotency_unknown(i)
            }
            fn release_idempotency(&self, r: &IdempotencyRecord) -> Result<bool> {
                self.0.release_idempotency(r)
            }
            fn evict_idempotency(&self, now: i64) -> Result<Vec<IdempotencyKey>> {
                self.0.evict_idempotency(now)
            }
            fn delete_idempotency_principal(&self, p: &str) -> Result<usize> {
                self.0.delete_idempotency_principal(p)
            }
        }

        #[test]
        fn a_claim_that_keeps_racing_eviction_is_an_error_not_a_replay() {
            let store = Vanishing(Db::open_memory().unwrap());
            let err = begin_in(&store, claim("t:a", "k", fp(1)), "e1", 1_000).unwrap_err();
            assert!(err.to_string().contains("raced with eviction"));
            assert!(store.delete_idempotency_principal("t:a").is_ok());
        }
    }
}
