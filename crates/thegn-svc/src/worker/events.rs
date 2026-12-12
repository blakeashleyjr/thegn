//! Provider events and their log encoding. The log is append-only, deduped by
//! the provider's event id, bounded per worker (`thegn_core::db_workers`) and
//! survives restart; approval requests are folded back out of it, so a
//! reconnect (stream + list + dedupe) can neither duplicate nor lose one.

use std::collections::BTreeSet;

use thegn_core::db_workers::{NewWorkerEvent, WorkerEventRow};
use thegn_core::worker::{ResultArtifact, WorkerState};

use super::ProviderEvent;

#[derive(Debug, Clone, PartialEq)]
pub enum EventKind {
    State(WorkerState),
    Output(String),
    ApprovalRequested { request_id: String, summary: String },
    ApprovalResolved { request_id: String },
    Artifact(ResultArtifact),
    Cost(f64),
}

pub fn encode(event: &ProviderEvent) -> NewWorkerEvent {
    let (kind, detail) = match &event.kind {
        EventKind::State(state) => ("state", state.as_str().to_string()),
        EventKind::Output(text) => ("output", text.clone()),
        EventKind::ApprovalRequested {
            request_id,
            summary,
        } => ("approval_requested", format!("{request_id}\n{summary}")),
        EventKind::ApprovalResolved { request_id } => ("approval_resolved", request_id.clone()),
        EventKind::Artifact(a) => (
            "artifact",
            format!("{}\n{}\n{}", a.name, a.media_type, a.uri),
        ),
        EventKind::Cost(usd) => ("cost", usd.to_string()),
    };
    NewWorkerEvent {
        provider_event_id: event.id.clone(),
        at_ms: event.at_ms,
        kind: kind.to_string(),
        detail,
    }
}

/// Open approval request ids in log order, from the retained log.
pub fn open_approvals(rows: &[WorkerEventRow]) -> Vec<String> {
    let mut open: Vec<String> = Vec::new();
    for row in rows {
        match row.kind.as_str() {
            "approval_requested" => {
                let id = row
                    .detail
                    .split('\n')
                    .next()
                    .unwrap_or_default()
                    .to_string();
                if !open.contains(&id) {
                    open.push(id);
                }
            }
            "approval_resolved" => open.retain(|id| id != &row.detail),
            _ => {}
        }
    }
    open
}

/// Every approval request id ever logged (for duplicate checks).
pub fn requested_approvals(rows: &[WorkerEventRow]) -> BTreeSet<String> {
    rows.iter()
        .filter(|row| row.kind == "approval_requested")
        .map(|row| {
            row.detail
                .split('\n')
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}
