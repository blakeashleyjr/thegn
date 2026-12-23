//! Pure selection and typed refusal for merge-queue pipeline admission.

use crate::issue::{AgentDispatch, AgentDispatchStatus};
use std::fmt;

/// The newest pipeline row that controls admission for a worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatingRow<'a> {
    /// No pipeline row exists; legacy worktrees retain their existing behavior.
    None,
    /// The newest applicable row reached a terminal successful status.
    Finished(&'a AgentDispatch),
    /// The newest applicable row has not reached a terminal status.
    Unfinished(&'a AgentDispatch),
    /// The newest applicable row has a status this build cannot interpret.
    Unrecognized(&'a AgentDispatch),
    /// Pipeline rows exist, but every one ended failed, abandoned or
    /// superseded. Carries the newest such row. This is not a legacy worktree:
    /// no stage ever finished, so there is nothing a trusted gate could cover.
    NoFinishedRow(&'a AgentDispatch),
}

/// Select the newest pipeline row, skipping failed, abandoned and superseded
/// history when an applicable row exists.
///
/// Failed, abandoned and superseded rows do not control admission while any
/// other row does. When every pipeline row ended unsuccessfully, the result is
/// [`GatingRow::NoFinishedRow`], never [`GatingRow::None`], so failing a stage
/// cannot turn a gated worktree back into an ungated legacy one.
pub fn gating_row(rows_newest_first: &[AgentDispatch]) -> GatingRow<'_> {
    for row in rows_newest_first {
        match row.status {
            AgentDispatchStatus::Failed
            | AgentDispatchStatus::Abandoned
            | AgentDispatchStatus::Superseded => continue,
            AgentDispatchStatus::Done
            | AgentDispatchStatus::Merged
            | AgentDispatchStatus::Landed
            | AgentDispatchStatus::Keep => {
                return GatingRow::Finished(row);
            }
            AgentDispatchStatus::Queued
            | AgentDispatchStatus::Spawning
            | AgentDispatchStatus::Running
            | AgentDispatchStatus::WaitingHuman
            | AgentDispatchStatus::PrOpen => return GatingRow::Unfinished(row),
            AgentDispatchStatus::Unknown => return GatingRow::Unrecognized(row),
        }
    }
    rows_newest_first
        .first()
        .map_or(GatingRow::None, GatingRow::NoFinishedRow)
}

/// Typed refusal to enqueue a worktree whose newest pipeline row is not trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineMergeRefused {
    /// Worktree supplied to merge admission.
    pub worktree: String,
    /// Pipeline dispatch row that controls admission.
    pub row: i64,
    /// Specific gate or status reason.
    pub reason: String,
    /// Whether rerunning the trusted gate can resolve this refusal.
    pub gate_hint: bool,
}

impl fmt::Display for PipelineMergeRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.gate_hint && self.reason.contains("thegn dispatch gate") {
            write!(
                f,
                "merge admission refused for {}: pipeline row {} {}; or override with `thegn merge add <worktree> --admin --why '<reason>'`",
                self.worktree, self.row, self.reason
            )
        } else if self.gate_hint {
            write!(
                f,
                "merge admission refused for {}: pipeline row {} {}; run `thegn dispatch gate {}` on the committed HEAD, or `thegn merge add <worktree> --admin --why '<reason>'`",
                self.worktree, self.row, self.reason, self.row
            )
        } else {
            write!(
                f,
                "merge admission refused for {}: pipeline row {} {}; finish or reconcile the row, then run `thegn dispatch verify {}` and an allowed `thegn dispatch set-status {} <status>` transition, or override with `thegn merge add <worktree> --admin --why '<reason>'`",
                self.worktree, self.row, self.reason, self.row, self.row
            )
        }
    }
}

impl std::error::Error for PipelineMergeRefused {}

#[cfg(test)]
mod tests {
    use super::{GatingRow, gating_row};
    use crate::db::Db;
    use crate::issue::{AgentDispatchStatus, NewDispatch};
    use crate::store::NotificationStore;

    fn dispatch(
        status: AgentDispatchStatus,
        path: &str,
        stage: Option<&str>,
        artifact: Option<&str>,
    ) -> crate::issue::AgentDispatch {
        let db = Db::open_memory().unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch {
                stage,
                artifact_path: artifact,
                ..NewDispatch::new("linear:THE-1155", path, "fixture")
            })
            .unwrap();
        let mut row = db.get_dispatch(id).unwrap().unwrap();
        row.status = status;
        row
    }

    #[test]
    fn gating_row_skips_failed_and_abandoned_and_classifies_every_status() {
        let statuses = [
            (AgentDispatchStatus::Queued, 0),
            (AgentDispatchStatus::Spawning, 0),
            (AgentDispatchStatus::Running, 0),
            (AgentDispatchStatus::WaitingHuman, 0),
            (AgentDispatchStatus::PrOpen, 0),
            (AgentDispatchStatus::Merged, 1),
            (AgentDispatchStatus::Landed, 1),
            (AgentDispatchStatus::Superseded, 2),
            (AgentDispatchStatus::Abandoned, 2),
            (AgentDispatchStatus::Keep, 1),
            (AgentDispatchStatus::Done, 1),
            (AgentDispatchStatus::Failed, 2),
            (AgentDispatchStatus::Unknown, 3),
        ];
        for (status, expected) in statuses {
            let row = dispatch(status, "/wt", Some("code"), Some("artifact"));
            let rows = [
                dispatch(AgentDispatchStatus::Failed, "/wt", Some("old"), Some("old")),
                dispatch(
                    AgentDispatchStatus::Abandoned,
                    "/wt",
                    Some("old"),
                    Some("old"),
                ),
                row,
            ];
            match (expected, gating_row(&rows)) {
                (0, GatingRow::Unfinished(found)) => assert_eq!(found.status, status),
                (1, GatingRow::Finished(found)) => assert_eq!(found.status, status),
                (3, GatingRow::Unrecognized(found)) => assert_eq!(found.status, status),
                (2, GatingRow::NoFinishedRow(found)) => {
                    // The newest row (index 0) is reported, not the probe.
                    assert_eq!(found.status, AgentDispatchStatus::Failed);
                }
                (expected, actual) => panic!("unexpected classification {expected}: {actual:?}"),
            }
        }
    }

    #[test]
    fn only_failed_or_abandoned_rows_never_read_as_an_ungated_worktree() {
        // Regression: a worktree whose every pipeline row failed (the reaper
        // marks uncommitted work failed on its own) used to select
        // `GatingRow::None`, the legacy no-pipeline answer, so merge admission
        // skipped the trusted gate entirely. The old land path still refused
        // attestation reuse and fell back to the normal gate.
        assert_eq!(gating_row(&[]), GatingRow::None);
        let rows = [
            dispatch(AgentDispatchStatus::Failed, "/wt", Some("code"), Some("a")),
            dispatch(AgentDispatchStatus::Abandoned, "/wt", Some("code"), None),
            dispatch(AgentDispatchStatus::Superseded, "/wt", Some("plan"), None),
        ];
        match gating_row(&rows) {
            GatingRow::NoFinishedRow(found) => {
                assert_eq!(found.status, AgentDispatchStatus::Failed);
            }
            other => panic!("all-unsuccessful history must stay gated: {other:?}"),
        }
    }

    #[test]
    fn pipeline_rows_for_worktree_matches_raw_or_canonical_and_ignores_plain_rows() {
        let db = Db::open_memory().unwrap();
        for (path, stage, artifact) in [
            ("/wt/a", Some("code"), Some("code.md")),
            ("/wt/a", None, None),
            ("/wt/b", Some("code"), None),
            ("/canonical/a", Some("review"), Some("review.md")),
        ] {
            db.put_agent_dispatch(NewDispatch {
                stage,
                artifact_path: artifact,
                ..NewDispatch::new("linear:THE-1155", path, "fixture")
            })
            .unwrap();
        }
        let rows = db
            .pipeline_rows_for_worktree("/wt/a", "/canonical/a")
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].stage.as_deref(), Some("review"));
        assert_eq!(rows[1].stage.as_deref(), Some("code"));
    }

    #[test]
    fn pipeline_rows_for_worktree_paths_unions_every_spelling_newest_first() {
        let db = Db::open_memory().unwrap();
        for (path, stage, artifact) in [
            ("/wt/a", Some("code"), Some("code.md")),
            ("/wt/./a", Some("review"), Some("review.md")),
            ("/wt/b", Some("code"), Some("other.md")),
            ("/wt/a", None, None),
        ] {
            db.put_agent_dispatch(NewDispatch {
                stage,
                artifact_path: artifact,
                ..NewDispatch::new("linear:THE-1204", path, "fixture")
            })
            .unwrap();
        }
        let rows = db
            .pipeline_rows_for_worktree_paths(&["/wt/a", "/wt/./a", "/wt/a"])
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].stage.as_deref(), Some("review"));
        assert_eq!(rows[1].stage.as_deref(), Some("code"));
    }

    #[test]
    fn pipeline_worktree_paths_lists_distinct_pipeline_paths_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v109.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "ALTER TABLE agent_dispatches DROP COLUMN dispatch_kind;
                     PRAGMA user_version=109;
                     INSERT INTO agent_dispatches (issue_id,worktree_path,agent_name,dispatched_at_ms,status,stage,artifact_path)
                       VALUES ('linear:THE-1204-legacy','/wt/legacy','fixture',1,'running','review',NULL);",
                )
                .unwrap();
        }
        // This row predates dispatch_kind and becomes legacy_held through the
        // production v110 migration, rather than through current write rules.
        let db = Db::open_at(&path).unwrap();
        for (path, stage, artifact) in [
            ("/wt/a", Some("code"), Some("code.md")),
            ("/wt/./a", Some("review"), Some("review.md")),
            ("/wt/b", Some("code"), Some("other.md")),
            ("/wt/a", None, None),
            // A plain dispatch has a path, but it does not establish pipeline
            // worktree ownership and must stay out of this list.
            ("/wt/plain", None, None),
        ] {
            let id = db
                .put_agent_dispatch(NewDispatch {
                    stage,
                    artifact_path: artifact,
                    ..NewDispatch::new("linear:THE-1204", path, "fixture")
                })
                .unwrap();
            if path == "/wt/plain" {
                assert_eq!(db.dispatch_kind(id).unwrap().as_deref(), Some("plain"));
            }
        }
        let legacy_id: i64 = db
            .conn()
            .query_row(
                "SELECT id FROM agent_dispatches WHERE worktree_path='/wt/legacy'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            db.dispatch_kind(legacy_id).unwrap().as_deref(),
            Some("legacy_held")
        );
        assert_eq!(
            db.pipeline_worktree_paths().unwrap(),
            ["/wt/./a", "/wt/a", "/wt/b", "/wt/legacy"]
        );
        let legacy_rows = db
            .pipeline_rows_for_worktree_paths(&["/wt/legacy"])
            .unwrap();
        assert_eq!(legacy_rows.len(), 1);
        assert_eq!(legacy_rows[0].id, legacy_id);
    }

    #[test]
    fn pipeline_rows_for_worktree_paths_keep_incomplete_typed_stage_identity() {
        let db = Db::open_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO agent_dispatches \
                   (issue_id,worktree_path,agent_name,dispatched_at_ms,status,stage,artifact_path,dispatch_kind) \
                 VALUES ('linear:THE-1204-typed','/wt/typed','fixture',1,'running',NULL,NULL,'stage')",
                [],
            )
            .unwrap();
        let rows = db
            .pipeline_rows_for_worktree_paths(&["/wt/typed"])
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, AgentDispatchStatus::Running);
        assert!(matches!(
            gating_row(&rows),
            GatingRow::Unfinished(found) if found.id == rows[0].id
        ));
    }

    #[test]
    fn pipeline_merge_refusal_names_gate_and_override_commands() {
        let refusal = super::PipelineMergeRefused {
            worktree: "/wt/a".to_string(),
            row: 42,
            reason: "has no trusted gate".to_string(),
            gate_hint: true,
        };
        let text = refusal.to_string();
        assert!(text.contains("thegn dispatch gate 42"));
        assert!(text.contains("--admin --why"));
    }

    #[test]
    fn pipeline_merge_refusal_prints_gate_hint_once() {
        let refusal = super::PipelineMergeRefused {
            worktree: "/wt/a".to_string(),
            row: 42,
            reason: "latest gate attestation did not pass (failed); run `thegn dispatch gate 42` on the committed HEAD".to_string(),
            gate_hint: true,
        };
        let text = refusal.to_string();
        assert_eq!(text.matches("thegn dispatch gate 42").count(), 1);
        assert!(text.contains("--admin --why"));
    }

    #[test]
    fn pipeline_merge_refusal_for_unfinished_row_suggests_finishing_it() {
        let refusal = super::PipelineMergeRefused {
            worktree: "/wt/a".to_string(),
            row: 42,
            reason: "is still running".to_string(),
            gate_hint: false,
        };
        let text = refusal.to_string();
        assert!(text.contains("finish or reconcile the row"));
        assert!(text.contains("thegn dispatch verify 42"));
        assert!(text.contains("thegn dispatch set-status 42 <status>"));
        assert!(!text.contains("thegn dispatch gate"));
    }
}
