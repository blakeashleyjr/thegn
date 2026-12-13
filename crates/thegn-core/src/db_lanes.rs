//! Durable lane queue rows and their event log.

use crate::db::Db;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};

/// One durable lane attempt.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LaneRow {
    pub id: i64,
    pub queue: String,
    pub issue: String,
    pub model: Option<String>,
    pub reviewer: Option<String>,
    pub base: Option<String>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub state: String,
    pub dispatch_id: Option<i64>,
    pub pgid: Option<i64>,
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
    pub attempt: u32,
    pub brief_path: Option<String>,
    pub priority: i64,
    pub created_ms: i64,
}

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LaneRow> {
    Ok(LaneRow {
        id: row.get(0)?,
        queue: row.get(1)?,
        issue: row.get(2)?,
        model: row.get(3)?,
        reviewer: row.get(4)?,
        base: row.get(5)?,
        worktree: row.get(6)?,
        branch: row.get(7)?,
        state: row.get(8)?,
        dispatch_id: row.get(9)?,
        pgid: row.get(10)?,
        started_ms: row.get(11)?,
        ended_ms: row.get(12)?,
        attempt: row.get::<_, i64>(13)?.max(0) as u32,
        brief_path: row.get(14)?,
        priority: row.get(15)?,
        created_ms: row.get(16)?,
    })
}

const LANE_COLUMNS: &str = "id, queue, issue, model, reviewer, base, worktree, branch,
    state, dispatch_id, pgid, started_ms, ended_ms, attempt, brief_path, priority, created_ms";

/// Fields for one queued lane attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLane<'a> {
    pub queue: &'a str,
    pub issue: &'a str,
    pub model: Option<&'a str>,
    pub reviewer: Option<&'a str>,
    pub base: Option<&'a str>,
    pub brief_path: Option<&'a str>,
    pub priority: i64,
}

impl Db {
    /// Insert a queued lane attempt or return the existing (queue, issue, attempt) row.
    /// The boolean is true only when this call created the row.
    pub fn add_lane(&self, input: NewLane<'_>) -> Result<(LaneRow, bool)> {
        let issue = normalized_issue(input.issue)?;
        self.transaction_immediate(|db| db.add_lane_inner(&input, &issue))
    }

    fn add_lane_inner(&self, input: &NewLane<'_>, issue: &str) -> Result<(LaneRow, bool)> {
        if let Some(existing) = self.first_attempt(input.queue, issue)? {
            return Ok((existing, false));
        }
        let now = crate::util::now_ms();
        let inserted = self.conn().execute(
            "INSERT INTO lanes (queue, issue, model, reviewer, base, state, attempt,
                               brief_path, priority, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, 'queued', 0, ?6, ?7, ?8)
             ON CONFLICT(queue, issue, attempt) DO NOTHING",
            params![
                input.queue,
                issue,
                input.model,
                input.reviewer,
                input.base,
                input.brief_path,
                input.priority,
                now
            ],
        )? == 1;
        if inserted {
            let lane_id = self.conn().last_insert_rowid();
            self.conn().execute(
                "INSERT INTO lane_events (lane_id, at_ms, kind) VALUES (?1, ?2, 'queued')",
                params![lane_id, now],
            )?;
        }
        let lane = self
            .first_attempt(input.queue, issue)?
            .ok_or_else(|| anyhow::anyhow!("lane row for {issue:?} vanished after insert"))?;
        Ok((lane, inserted))
    }

    /// The first attempt for a canonical issue id. Issue keys compare
    /// using Unicode lowercase conversion, so `ÉQUIPE-1` and `équipe-1` share
    /// one lane while the stored spelling stays the canonical id every other
    /// roster table persists.
    fn first_attempt(&self, queue: &str, issue: &str) -> Result<Option<LaneRow>> {
        let sql = format!(
            "SELECT {LANE_COLUMNS} FROM lanes
             WHERE queue=?1 AND attempt=0
             ORDER BY id"
        );
        let mut statement = self.conn().prepare(&sql)?;
        let rows = statement.query_map([queue], read_row)?;
        let candidates = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let wanted = issue.to_lowercase();
        Ok(candidates
            .into_iter()
            .find(|row| row.issue.to_lowercase() == wanted))
    }

    /// Look up the first attempt for one normalized issue in a queue.
    pub fn lane_for_issue(&self, queue: &str, issue: &str) -> Result<Option<LaneRow>> {
        let issue = normalized_issue(issue)?;
        self.first_attempt(queue, &issue)
    }

    /// List every lane attempt, optionally restricted to one queue.
    pub fn lanes(&self, queue: Option<&str>) -> Result<Vec<LaneRow>> {
        let sql = if queue.is_some() {
            format!("SELECT {LANE_COLUMNS} FROM lanes WHERE queue=?1 ORDER BY id")
        } else {
            format!("SELECT {LANE_COLUMNS} FROM lanes ORDER BY id")
        };
        let mut statement = self.conn().prepare(&sql)?;
        let rows = if let Some(queue) = queue {
            statement.query_map([queue], read_row)?
        } else {
            statement.query_map([], read_row)?
        };
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Look up one lane attempt by its durable id.
    pub fn lane(&self, id: i64) -> Result<Option<LaneRow>> {
        let sql = format!("SELECT {LANE_COLUMNS} FROM lanes WHERE id=?1");
        Ok(self.conn().query_row(&sql, [id], read_row).optional()?)
    }
}

/// The stored spelling is exactly `canonical_issue_id`, matching every other
/// roster table so exact-match joins against dispatch/pipeline rows hit.
fn normalized_issue(issue: &str) -> Result<String> {
    Ok(crate::pipeline_identity::canonical_issue_id(issue)?)
}

#[cfg(test)]
mod tests {
    use crate::db::{Db, NewLane};

    #[test]
    fn adding_same_queue_issue_attempt_returns_existing_row_once() {
        let db = Db::open_memory().unwrap();
        let (first, inserted) = db
            .add_lane(NewLane {
                queue: "default",
                issue: "THE-2963",
                model: Some("coder"),
                reviewer: None,
                base: None,
                brief_path: None,
                priority: 5,
            })
            .unwrap();
        assert!(inserted);
        let (again, inserted) = db
            .add_lane(NewLane {
                queue: "default",
                issue: "THE-2963",
                model: Some("different"),
                reviewer: None,
                base: None,
                brief_path: None,
                priority: 9,
            })
            .unwrap();
        assert!(!inserted);
        assert_eq!(again.id, first.id);
        assert_eq!(again.model.as_deref(), Some("coder"));
        assert_eq!(db.lane(first.id).unwrap(), Some(first.clone()));
        assert_eq!(db.lanes(Some("default")).unwrap(), vec![first]);
        assert!(db.lane(i64::MAX).unwrap().is_none());
        let event_count: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM lane_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(event_count, 1);
    }

    #[test]
    fn equivalent_issue_spellings_share_one_attempt_and_event() {
        let db = Db::open_memory().unwrap();
        let (first, inserted) = db
            .add_lane(NewLane {
                queue: "default",
                issue: "THE-2963",
                model: None,
                reviewer: None,
                base: None,
                brief_path: None,
                priority: 0,
            })
            .unwrap();
        assert!(inserted);
        for alias in ["the-2963", "THE-2963 "] {
            let (row, inserted) = db
                .add_lane(NewLane {
                    queue: "default",
                    issue: alias,
                    model: None,
                    reviewer: None,
                    base: None,
                    brief_path: None,
                    priority: 0,
                })
                .unwrap();
            assert!(!inserted);
            assert_eq!(row.id, first.id);
        }
        assert_eq!(db.lanes(Some("default")).unwrap().len(), 1);
        let events: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM lane_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(events, 1);
    }

    fn lane(issue: &str) -> NewLane<'_> {
        NewLane {
            queue: "default",
            issue,
            model: None,
            reviewer: None,
            base: None,
            brief_path: None,
            priority: 0,
        }
    }

    #[test]
    fn stored_issue_is_the_canonical_issue_id() {
        let db = Db::open_memory().unwrap();
        for raw in [
            "plugin:acme:K-1",
            "linear:THE-1|account=work",
            " LINEAR:the-7 ",
        ] {
            let (row, inserted) = db.add_lane(lane(raw)).unwrap();
            assert!(inserted, "{raw}");
            assert_eq!(
                row.issue,
                crate::pipeline_identity::canonical_issue_id(raw).unwrap(),
                "{raw}"
            );
        }
        assert_eq!(
            db.lane_for_issue("default", "plugin:ACME:k-1")
                .unwrap()
                .map(|row| row.issue),
            Some("plugin:acme:K-1".to_string())
        );
    }

    #[test]
    fn issue_keys_dedup_case_insensitively_against_canonical_rows() {
        let db = Db::open_memory().unwrap();
        let (first, inserted) = db.add_lane(lane("linear:the-5|account=work")).unwrap();
        assert!(inserted);
        assert_eq!(first.issue, "linear:the-5|account=work");
        let (again, inserted) = db.add_lane(lane("LINEAR:THE-5|ACCOUNT=WORK")).unwrap();
        assert!(!inserted);
        assert_eq!(again.id, first.id);
        let (other_account, inserted) = db.add_lane(lane("linear:THE-5|account=home")).unwrap();
        assert!(inserted);
        assert_ne!(other_account.id, first.id);
        assert_eq!(db.lanes(Some("default")).unwrap().len(), 2);
    }

    #[test]
    fn unicode_case_variants_share_one_fresh_lane() {
        let db = Db::open_memory().unwrap();
        db.add_lane(lane("other-1")).unwrap();
        let (first, inserted) = db.add_lane(lane("équipe-7")).unwrap();
        assert!(inserted);
        assert_eq!(first.issue, "équipe-7");

        let (again, inserted) = db.add_lane(lane("ÉQUIPE-7")).unwrap();
        assert!(!inserted);
        assert_eq!(again.id, first.id);
        assert_eq!(db.lanes(Some("default")).unwrap().len(), 2);
        let event_count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM lane_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(event_count, 2);
    }

    #[test]
    fn unicode_case_lookup_reuses_legacy_uppercase_lane() {
        let db = Db::open_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO lanes (queue, issue, state, attempt, created_ms)
                 VALUES ('default', 'ÉQUIPE-7', 'queued', 0, 1)",
                [],
            )
            .unwrap();
        let legacy_id = db.conn().last_insert_rowid();
        db.conn()
            .execute(
                "INSERT INTO lane_events (lane_id, at_ms, kind)
                 VALUES (?1, 1, 'queued')",
                [legacy_id],
            )
            .unwrap();

        let (row, inserted) = db.add_lane(lane("équipe-7")).unwrap();
        assert!(!inserted);
        assert_eq!(row.id, legacy_id);
        // The legacy spelling cannot be recovered, so preserve it on the row.
        assert_eq!(row.issue, "ÉQUIPE-7");
        assert_eq!(db.lanes(Some("default")).unwrap().len(), 1);
        let event_count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM lane_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(event_count, 1);
    }

    #[test]
    fn persisted_lane_rows_survive_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lanes.db");
        let db = Db::open_at(&path).unwrap();
        let (row, inserted) = db
            .add_lane(NewLane {
                queue: "default",
                issue: "THE-2963",
                model: Some("coder"),
                reviewer: None,
                base: None,
                brief_path: None,
                priority: 1,
            })
            .unwrap();
        assert!(inserted);
        drop(db);
        let reopened = Db::open_at(&path).unwrap();
        assert_eq!(reopened.lane(row.id).unwrap(), Some(row));
    }
}
