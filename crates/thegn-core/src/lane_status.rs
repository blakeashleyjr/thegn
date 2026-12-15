//! Read-only aggregation for the durable lane queue.
//!
//! The report is a versioned JSON contract. Fields that depend on optional
//! runner, verdict, verification, or builder data are omitted until those
//! projections are available.

use crate::db::LaneRow;
use serde::Serialize;

/// Current lane status JSON schema version.
pub const LANE_STATUS_SCHEMA: u32 = 1;

/// Counts and lane rows for one status snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusReport {
    /// Version of this additive JSON shape.
    pub schema: u32,
    /// Snapshot time in Unix milliseconds.
    pub generated_ms: i64,
    /// Counts for lifecycle states represented by the current lane table.
    pub counts: StatusCounts,
    /// Rows in the selected queue scope.
    pub lanes: Vec<StatusLane>,
}

/// Counts for known durable lane states.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StatusCounts {
    /// Attempts waiting to start.
    pub queued: usize,
    /// Attempts currently running.
    pub running: usize,
    /// Attempts completed successfully.
    pub done: usize,
    /// Attempts that failed.
    pub failed: usize,
    /// Attempts rejected before running.
    pub rejected: usize,
    /// Attempts interrupted while running.
    pub interrupted: usize,
    /// Verification failures, when a verifier projection is available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify_failed: Option<usize>,
    /// Landed attempts, when a landing projection is available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub landed: Option<usize>,
}

/// One lane in a status snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusLane {
    /// Durable lane attempt identifier.
    pub id: i64,
    /// Owning lane queue.
    pub queue: String,
    /// Canonical issue identifier.
    pub issue: String,
    /// Durable lane lifecycle state.
    pub state: String,
    /// Selected worker model, when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Selected reviewer model, when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    /// Commits ahead of the configured base, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commits_ahead: Option<u32>,
    /// Typed review verdict, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    /// Verification result, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<String>,
    /// Whether this lane was landed, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub landed: Option<bool>,
    /// Sanitized last report or dispatch note, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_line: Option<String>,
}

/// Build a stable status snapshot from durable lane rows and an injected clock.
pub fn lane_status(rows: &[LaneRow], now_ms: i64) -> StatusReport {
    let mut counts = StatusCounts::default();
    let lanes = rows
        .iter()
        .map(|row| {
            if let Some(state) = crate::lanes::LaneState::parse(&row.state) {
                match state {
                    crate::lanes::LaneState::Queued => counts.queued += 1,
                    crate::lanes::LaneState::Running => counts.running += 1,
                    crate::lanes::LaneState::Done => counts.done += 1,
                    crate::lanes::LaneState::Failed => counts.failed += 1,
                    crate::lanes::LaneState::Rejected => counts.rejected += 1,
                    crate::lanes::LaneState::Interrupted => counts.interrupted += 1,
                }
            }
            StatusLane {
                id: row.id,
                queue: row.queue.clone(),
                issue: row.issue.clone(),
                state: row.state.clone(),
                model: row.model.clone(),
                reviewer: row.reviewer.clone(),
                commits_ahead: None,
                verdict: None,
                verify: None,
                landed: None,
                report_line: None,
            }
        })
        .collect();
    StatusReport {
        schema: LANE_STATUS_SCHEMA,
        generated_ms: now_ms,
        counts,
        lanes,
    }
}

#[cfg(test)]
mod tests {
    use super::lane_status;
    use crate::db::LaneRow;

    fn lane(id: i64, state: &str) -> LaneRow {
        LaneRow {
            id,
            queue: "default".into(),
            issue: format!("THE-{id}"),
            model: Some("coder".into()),
            reviewer: None,
            base: None,
            worktree: None,
            branch: None,
            state: state.into(),
            dispatch_id: None,
            pgid: None,
            started_ms: None,
            ended_ms: None,
            attempt: 0,
            brief_path: None,
            priority: 0,
            created_ms: 1,
        }
    }

    #[test]
    fn lane_status_counts_states_and_omits_unconfigured_projections() {
        let report = lane_status(
            &[
                lane(1, "queued"),
                lane(2, "running"),
                lane(3, "done"),
                lane(4, "failed"),
                lane(5, "rejected"),
                lane(6, "interrupted"),
            ],
            42,
        );
        assert_eq!(report.schema, 1);
        assert_eq!(report.generated_ms, 42);
        assert_eq!(report.counts.queued, 1);
        assert_eq!(report.counts.running, 1);
        assert_eq!(report.counts.done, 1);
        assert_eq!(report.counts.failed, 1);
        assert_eq!(report.counts.rejected, 1);
        assert_eq!(report.counts.interrupted, 1);
        let json = serde_json::to_value(report).unwrap();
        assert!(json["lanes"][0].get("verify").is_none());
        assert!(json["lanes"][0].get("verdict").is_none());
        assert!(json["lanes"][0].get("commits_ahead").is_none());
    }

    #[test]
    fn lane_status_json_shape_is_versioned_and_stable() {
        let report = lane_status(&[lane(7, "queued")], 123);
        assert_eq!(
            serde_json::to_string(&report).unwrap(),
            r#"{"schema":1,"generated_ms":123,"counts":{"queued":1,"running":0,"done":0,"failed":0,"rejected":0,"interrupted":0},"lanes":[{"id":7,"queue":"default","issue":"THE-7","state":"queued","model":"coder"}]}"#
        );
    }
}
