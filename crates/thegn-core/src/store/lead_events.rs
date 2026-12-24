//! The Lead control-call log (`lead_events`): what the Lead asked the daemon
//! to do, refusals included.

use anyhow::Result;

/// One call to record. Texts are already bounded and redacted by the caller
/// (see [`crate::lead_events`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLeadEvent {
    pub at_ms: i64,
    pub pairing_id: String,
    /// The Lead tab's pairing label, e.g. `lead:g/0`.
    pub label: String,
    pub capability: String,
    pub resource: String,
    /// [`crate::control_audit::AuditOutcome::as_str`].
    pub outcome: String,
    /// What the Lead was told when the call was refused or failed.
    pub refusal: Option<String>,
    /// Redacted JSON arguments, when known and small enough.
    pub args: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LeadEventRow {
    pub id: i64,
    pub at_ms: i64,
    pub pairing_id: String,
    pub label: String,
    pub capability: String,
    pub resource: String,
    pub outcome: String,
    pub refusal: Option<String>,
    pub args: Option<String>,
}

pub trait LeadEventStore {
    /// Append one row and trim the table to its cap. Returns the row id.
    fn insert_lead_event(&self, event: &NewLeadEvent) -> Result<i64>;

    /// Newest first, at most `limit` rows with an id above `after_id` (0 = all).
    fn lead_events(&self, after_id: i64, limit: usize) -> Result<Vec<LeadEventRow>>;
}
