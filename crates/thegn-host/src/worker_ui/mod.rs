//! Cloud worker UI (THE-2880): the host-side presentation of agent-only
//! workers driven by `thegn_svc::worker`.
//!
//! A cloud worker has no PTY. Everything shown here is derived from the
//! worker ledger row (`thegn_core::db_workers::CloudWorkerRow`) and its
//! retained, deduplicated event log:
//!
//! * `chip` — the state chip every row shows (`running`, `idle`, `waiting
//!   for approval`, `paused: budget`, `retrying`, `result waiting`, `done`,
//!   `failed`, `unknown`).
//! * `row` — sidebar and fleet row renderers (provider, model, chip, spend,
//!   result badge).
//! * `transcript` — the bounded, virtualized, secret-redacted transcript
//!   model fed by worker events, with compact tool-call lines.
//! * `verbs` — which verbs a worker accepts (send, interrupt, approve,
//!   collect, cancel, raise budget, open on provider) and, when disabled, why.
//! * `approvals` — inbox items for open approval requests; Allow and Deny map
//!   to `workers.approve`.
//! * `notify` — transition-based notifications (result ready, budget pause,
//!   approval needed, failure).
//! * `source` — the event-backed pane source: a tokio task that reads the
//!   event log after a durable sequence cursor, so a reconnect never
//!   duplicates a line and no ledger I/O runs on the event loop.
//! * `pane` — the worker pane render (header, transcript, status, input).
//!
//! Everything except `source` is pure and renders to plain text lines, so
//! the snapshot tests drive it from a scripted fake timeline.

pub(crate) mod approvals;
pub(crate) mod chip;
pub(crate) mod notify;
pub(crate) mod pane;
pub(crate) mod row;
pub(crate) mod source;
pub(crate) mod text;
pub(crate) mod transcript;
pub(crate) mod verbs;

#[cfg(test)]
mod tests;
