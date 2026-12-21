//! Provider events and their log encoding. The log is append-only, deduped by
//! the provider's event id, bounded per worker (`thegn_core::db_workers`) and
//! survives restart; approval requests are folded back out of it, so a
//! reconnect (durable cursor + list replay + dedupe) can neither duplicate nor
//! lose one.

use std::collections::BTreeSet;

use thegn_core::db_workers::{NewWorkerEvent, WorkerEventRow};
use thegn_core::worker::{ResultArtifact, WorkerState};

use super::ProviderEvent;

#[derive(Debug, Clone, PartialEq)]
pub enum EventKind {
    State(WorkerState),
    Output(String),
    /// Exact command requiring operator approval; providers must not replace
    /// it with a prose summary.
    ApprovalRequested {
        request_id: String,
        command: String,
    },
    ApprovalResolved {
        request_id: String,
    },
    Artifact(ResultArtifact),
    Cost(f64),
    /// The provider stopped the worker at its server-side spend cap
    /// (`WorkerCaps::HARD_BUDGET`); the ledger maps it to `paused_budget`.
    BudgetReached,
}

pub fn encode(event: &ProviderEvent) -> NewWorkerEvent {
    let (kind, detail, approval_id, approval_summary) = match &event.kind {
        EventKind::State(state) => ("state", state.as_str().to_string(), None, None),
        EventKind::Output(text) => ("output", text.clone(), None, None),
        EventKind::ApprovalRequested {
            request_id,
            command,
        } => (
            "approval_requested",
            String::new(),
            Some(request_id.clone()),
            Some(command.clone()),
        ),
        EventKind::ApprovalResolved { request_id } => (
            "approval_resolved",
            String::new(),
            Some(request_id.clone()),
            None,
        ),
        EventKind::Artifact(a) => (
            "artifact",
            format!("{}\n{}\n{}", a.name, a.media_type, a.uri),
            None,
            None,
        ),
        EventKind::Cost(usd) => ("cost", usd.to_string(), None, None),
        EventKind::BudgetReached => ("budget_reached", String::new(), None, None),
    };
    NewWorkerEvent {
        provider_event_id: event.id.clone(),
        at_ms: event.at_ms,
        kind: kind.to_string(),
        detail,
        approval_id,
        approval_summary,
    }
}

/// Open approval request ids in log order, from the retained log.
pub fn open_approvals(rows: &[WorkerEventRow]) -> Vec<String> {
    let mut open: Vec<String> = Vec::new();
    for row in rows {
        match row.kind.as_str() {
            "approval_requested" => {
                let id = row.approval_id.clone().unwrap_or_default();
                if !open.contains(&id) {
                    open.push(id);
                }
            }
            "approval_resolved" => open.retain(|id| Some(id) != row.approval_id.as_ref()),
            _ => {}
        }
    }
    open
}

/// Approval request ids present in the supplied retained event rows.
pub fn requested_approvals(rows: &[WorkerEventRow]) -> BTreeSet<String> {
    rows.iter()
        .filter(|row| row.kind == "approval_requested")
        .map(|row| row.approval_id.clone().unwrap_or_default())
        .collect()
}
