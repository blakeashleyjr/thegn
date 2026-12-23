//! Store surface for the model proxy's accounting tables (`model_proxy_requests`
//! + `model_proxy_budget_state`).
//!
//! These are the resurrected proxy's *fresh* tables — the orphaned pre-alpha
//! `proxy_*` tables are never reused, migrated, read, or dropped (the
//! multi-branch shared-DB contract). Rows are **metadata only**: no prompt,
//! message, tool-call, or response content is ever stored.

use anyhow::Result;

/// One audited proxy request. Identifiers, counts, and timings only — never
/// message content. `Default` is used by the stats tests and by the failure
/// audit path (which fills only the fields it knows).
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize)]
pub struct ModelProxyRequestRow {
    /// Canonical SQLite usage row ID. Set when loaded from the store; absent
    /// for a row that has not yet been persisted.
    #[serde(skip)]
    pub id: Option<i64>,
    /// Wall-clock timestamp (epoch millis).
    pub ts_ms: i64,
    /// Client-facing wire surface: `openai` | `anthropic`.
    pub protocol: String,
    /// Route/tier the request resolved to.
    pub route: String,
    /// Caller scope, most specific available (from the attribution key).
    pub agent: Option<String>,
    pub worktree: Option<String>,
    pub workspace: Option<String>,
    /// The client's requested model id (e.g. `model-proxy/standard`).
    pub client_model: String,
    /// Provider/lane identity that served it (`none` on total failure).
    pub backend: String,
    /// The upstream model id actually dispatched.
    pub backend_model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    /// Tokens served from / written to an upstream prompt cache (0 when absent).
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cost_usd: f64,
    /// Where the cost came from: `subscription` | `header` | `estimate` | `unknown`.
    pub cost_source: String,
    /// Outcome classification: `ok` | `ok_stream` | `stream_truncated` | `all_failed`.
    pub outcome: String,
    /// Optional error/status code on failure.
    pub error_code: Option<String>,
    pub duration_ms: i64,
    /// Time-to-first-byte for streamed responses (None otherwise).
    pub ttfb_ms: Option<i64>,
}

/// Per-scope rolling-window budget accumulator. Limits themselves come from
/// `[model_proxy.budget]` config; this table holds only the moving spend and the
/// window anchor, so state survives restarts and windows roll over cleanly.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize)]
pub struct ModelProxyBudgetStateRow {
    /// Budget scope (`global`, `agent:<name>`, `worktree:<path>`,
    /// `workspace:<repo>`, `zone:<name>`).
    pub scope: String,
    /// Start of the current rolling window (epoch millis).
    pub window_start_ms: i64,
    pub spent_tokens: i64,
    pub spent_cost: f64,
    /// Manual kill-switch: refuse the scope regardless of caps.
    pub killed: bool,
}

/// Idempotent, metadata-only identity for one client submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProxyLedgerRequest {
    /// Stable principal/operation namespace for the caller supplied key.
    pub idempotency_namespace: String,
    pub idempotency_key: String,
    /// SHA-256 digest of the canonical request body; raw body content is never stored.
    pub body_sha256: String,
    pub created_at_ms: i64,
    pub tenant_scope: String,
    pub worktree: Option<String>,
    pub protocol: String,
    pub route: String,
    pub client_model: String,
}

/// Result of submitting a request under an idempotency key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelProxySubmission {
    Inserted(i64),
    Replayed(i64),
}

/// One provider attempt and its immutable accounting receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProxyAttemptReceipt {
    pub request_id: i64,
    pub attempt_no: i64,
    pub backend: String,
    pub backend_model: String,
    pub outcome: String,
    pub started_at_ms: i64,
    pub finished_at_ms: i64,
    /// Canonical serialization of normalized provider counters only; never the request body.
    pub usage_counters_json: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub tariff_revision: String,
    pub tariff_effective_at_ms: i64,
    pub tariff_source: String,
    pub cost_source: String,
    pub list_micro_usd: Option<String>,
    /// Integer micro-USD, decimal encoded to preserve the full u128 range.
    pub provider_actual_micro_usd: Option<String>,
    pub estimate_micro_usd: Option<String>,
    /// `Some("0")` is known free local billing; `None` means unknown.
    pub local_billed_micro_usd: Option<String>,
}

/// One scope's projection of a canonical attempt receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProxyScopeAllocation {
    pub request_id: i64,
    pub attempt_no: i64,
    /// Tenant attribution is part of the allocation identity and balance key.
    pub tenant_scope: String,
    pub scope_kind: String,
    pub scope_key: String,
}

/// Rebuilt projection; unknown allocations are counted separately from known zero.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelProxyScopeBalance {
    pub tenant_scope: String,
    pub scope_kind: String,
    pub scope_key: String,
    pub known_local_billed_micro_usd: String,
    pub known_actual_micro_usd: String,
    pub unknown_actual_receipts: i64,
    pub unknown_local_billed_receipts: i64,
    pub legacy_cost_usd: f64,
}

/// Durable exposure reserved for one independently identifiable attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProxyAttemptHold {
    pub request_id: i64,
    pub attempt_no: i64,
    pub state: String,
    pub amount_micro_usd: Option<String>,
    pub updated_at_ms: i64,
}

/// Immutable signed correction to a settled receipt, deduplicated by key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProxyReceiptAdjustment {
    pub request_id: i64,
    pub attempt_no: i64,
    pub adjustment_key: String,
    pub signed_actual_micro_usd: Option<String>,
    pub signed_local_billed_micro_usd: Option<String>,
    pub reason: String,
    pub created_at_ms: i64,
}

/// Accounting persistence for the model proxy. Object-safe and synchronous
/// (thegn-core carries no tokio; the DB is hit off-loop by the caller).
pub trait ModelProxyStore {
    /// Inserts a request once. Replaying the key for the same tenant and body
    /// digest returns the existing request; reusing it for another tenant or a
    /// different body digest is a conflict.
    fn submit_model_proxy_request(
        &self,
        request: &ModelProxyLedgerRequest,
    ) -> Result<ModelProxySubmission>;

    /// Atomically records an attempt and its one canonical receipt.
    fn settle_model_proxy_attempt(&self, receipt: &ModelProxyAttemptReceipt) -> Result<bool>;

    /// Persists a dispatched, unresolved attempt before terminal receipt delivery.
    fn record_model_proxy_attempt(&self, attempt: &ModelProxyAttemptReceipt) -> Result<bool>;

    /// Adds one scope membership for a canonical receipt. Charge amounts are
    /// always read from that receipt and its immutable adjustments.
    fn allocate_model_proxy_receipt(&self, allocation: &ModelProxyScopeAllocation) -> Result<()>;

    fn put_model_proxy_attempt_hold(&self, hold: &ModelProxyAttemptHold) -> Result<()>;
    fn model_proxy_attempt_holds(&self, request_id: i64) -> Result<Vec<ModelProxyAttemptHold>>;
    fn append_model_proxy_receipt_adjustment(
        &self,
        adjustment: &ModelProxyReceiptAdjustment,
    ) -> Result<bool>;
    fn model_proxy_receipt_adjustments(
        &self,
        request_id: i64,
        attempt_no: i64,
    ) -> Result<Vec<ModelProxyReceiptAdjustment>>;

    /// Rebuilds scope balances from canonical allocations and returns the stable projection.
    fn rebuild_model_proxy_scope_balances(&self) -> Result<Vec<ModelProxyScopeBalance>>;

    /// Appends one audit row.
    fn put_model_proxy_request(&self, row: &ModelProxyRequestRow) -> Result<()>;

    /// Audit rows at or after `since_ms`, newest first, capped at `limit`.
    fn model_proxy_requests_since(
        &self,
        since_ms: i64,
        limit: i64,
    ) -> Result<Vec<ModelProxyRequestRow>>;

    /// Streams every audit row at or after `since_ms` (no cap, no order
    /// guarantee) into `visit`. Aggregations use this instead of
    /// [`Self::model_proxy_requests_since`] so a busy window is never silently
    /// truncated to the newest `limit` rows.
    fn for_each_model_proxy_request_since(
        &self,
        since_ms: i64,
        visit: &mut dyn FnMut(&ModelProxyRequestRow),
    ) -> Result<()>;

    /// The budget accumulator for `scope`, if any.
    fn model_proxy_budget_state(&self, scope: &str) -> Result<Option<ModelProxyBudgetStateRow>>;

    /// Every budget accumulator (for the stats surface).
    fn model_proxy_budget_states(&self) -> Result<Vec<ModelProxyBudgetStateRow>>;

    /// Atomically attribute spend to a scope's rolling window, advancing the
    /// anchor when `window_len_ms > 0` and the current window has lapsed.
    /// Returns the post-update row.
    fn add_model_proxy_spend(
        &self,
        scope: &str,
        tokens: i64,
        cost: f64,
        now_ms: i64,
        window_len_ms: i64,
    ) -> Result<ModelProxyBudgetStateRow>;

    /// Sets (or clears) the manual kill-switch for a scope, creating the row if
    /// it does not exist.
    fn set_model_proxy_kill_switch(&self, scope: &str, killed: bool) -> Result<()>;
}
