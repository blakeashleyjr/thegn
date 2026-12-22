//! Durable control API idempotency rows.

use anyhow::Result;

use crate::idempotency::{IdempotencyKey, IdempotencyRecord};

/// Persistence seam for the pure control API idempotency state machine.
/// Implementations must make `insert_idempotency_if_absent` atomic across
/// concurrent requests and must never evict an `InFlight` record. Callers use
/// [`crate::idempotency::begin_in`] / [`crate::idempotency::complete_in`], which
/// compose these operations; they do not reimplement the decision.
pub trait IdempotencyStore {
    fn idempotency_record(&self, identity: &IdempotencyKey) -> Result<Option<IdempotencyRecord>>;

    /// Insert a new `InFlight` row iff `(principal, key)` is not already
    /// present. Call `evict_idempotency` before a new claim so retention
    /// bounds are enforced. Returns true only to the caller that claimed it.
    fn insert_idempotency_if_absent(&self, row: &IdempotencyRecord) -> Result<bool>;

    /// Change an in-flight row to its completed response. Returns false when
    /// no in-flight row exists for this identity.
    fn complete_idempotency(&self, row: &IdempotencyRecord, completed_ms: i64) -> Result<bool>;

    /// Delete a claim that is still in flight and still ours (same
    /// fingerprint and epoch): the handler refused before doing anything, so
    /// the key must be reusable. Returns false when the row is no longer an
    /// in-flight claim of this request.
    fn release_idempotency(&self, row: &IdempotencyRecord) -> Result<bool>;

    /// Mark an in-flight record uncertain after detecting that its epoch is
    /// no longer current. Returns false if the row is no longer in flight.
    fn mark_idempotency_unknown(&self, identity: &IdempotencyKey) -> Result<bool>;

    /// Remove expired completed and unknown rows, then the oldest completed
    /// rows above the per-principal retention limit. In-flight rows are
    /// retained.
    fn evict_idempotency(&self, now_ms: i64) -> Result<Vec<IdempotencyKey>>;

    /// Throttled form used on request admission. In-memory test stores retain
    /// the simple default; durable stores should persist the throttle so each
    /// begin does not scan the retention set.
    fn evict_idempotency_if_due(&self, now_ms: i64) -> Result<Vec<IdempotencyKey>> {
        self.evict_idempotency(now_ms)
    }

    /// Remove every record belonging to a principal when its pairing is
    /// physically deleted. Revocation alone does not delete records.
    fn delete_idempotency_principal(&self, principal: &str) -> Result<usize>;
}
