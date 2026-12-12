//! Cloud worker ledger rows and the bounded, deduplicated provider event log
//! (schema v125, THE-2877).
//!
//! The ledger row is written **before** the provider create call (intent: no
//! `provider_ref`), together with the worker's `agent_dispatches` roster row
//! (`agent_name` = provider, `task_kind` = [`ROSTER_TASK_KIND`]). Worker state
//! maps onto roster status through [`roster_status`].

use crate::db::Db;
use crate::issue::AgentDispatchStatus;
use crate::worker::WorkerState;
use anyhow::{Result, bail};
use rusqlite::{OptionalExtension, params};

/// `agent_dispatches.task_kind` of a cloud worker's roster row.
pub const ROSTER_TASK_KIND: &str = "cloud_worker";

/// Retained events per worker; older rows are pruned on append.
pub const EVENT_RETENTION: usize = 1000;

/// Roster status for a worker state. A running worker with an open approval
/// request reads as `waiting_human`.
pub fn roster_status(state: WorkerState, waiting_approval: bool) -> AgentDispatchStatus {
    match state {
        WorkerState::Queued => AgentDispatchStatus::Queued,
        WorkerState::Starting => AgentDispatchStatus::Spawning,
        WorkerState::Running if waiting_approval => AgentDispatchStatus::WaitingHuman,
        WorkerState::Running => AgentDispatchStatus::Running,
        WorkerState::Completed => AgentDispatchStatus::Done,
        WorkerState::Failed => AgentDispatchStatus::Failed,
        WorkerState::Cancelled => AgentDispatchStatus::Abandoned,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CloudWorkerRow {
    pub id: String,
    pub env: String,
    pub provider: String,
    /// `None` while only the intent is recorded (the create has not returned).
    pub provider_ref: Option<String>,
    pub worktree: String,
    pub base_sha: String,
    pub state: WorkerState,
    pub waiting_approval: bool,
    pub roster_id: Option<i64>,
    pub cost_usd: f64,
    pub events_cursor: Option<String>,
    pub collected: bool,
    pub archived: bool,
    pub note: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone)]
pub struct NewCloudWorker<'a> {
    pub id: &'a str,
    pub env: &'a str,
    pub provider: &'a str,
    pub worktree: &'a str,
    pub base_sha: &'a str,
    /// Roster issue identity.
    pub issue_id: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWorkerEvent {
    pub provider_event_id: String,
    pub at_ms: i64,
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerEventRow {
    pub seq: i64,
    pub provider_event_id: String,
    pub at_ms: i64,
    pub kind: String,
    pub detail: String,
}

const COLS: &str = "id, env, provider, provider_ref, worktree, base_sha, state, \
    waiting_approval, roster_id, cost_usd, events_cursor, collected, archived, note, \
    created_ms, updated_ms";

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CloudWorkerRow> {
    let state: String = row.get(6)?;
    Ok(CloudWorkerRow {
        id: row.get(0)?,
        env: row.get(1)?,
        provider: row.get(2)?,
        provider_ref: row.get(3)?,
        worktree: row.get(4)?,
        base_sha: row.get(5)?,
        state: WorkerState::parse(&state).unwrap_or(WorkerState::Failed),
        waiting_approval: row.get::<_, i64>(7)? != 0,
        roster_id: row.get(8)?,
        cost_usd: row.get(9)?,
        events_cursor: row.get(10)?,
        collected: row.get::<_, i64>(11)? != 0,
        archived: row.get::<_, i64>(12)? != 0,
        note: row.get(13)?,
        created_ms: row.get(14)?,
        updated_ms: row.get(15)?,
    })
}

impl Db {
    /// Record the intent for a worker (ledger row + roster row, one
    /// transaction). Idempotent on `id`; the boolean is true when this call
    /// created the row.
    pub fn cloud_worker_begin(&self, new: NewCloudWorker<'_>) -> Result<(CloudWorkerRow, bool)> {
        if new.id.trim().is_empty() || new.provider.trim().is_empty() {
            bail!("cloud worker id and provider are required");
        }
        self.transaction_immediate(|db| {
            if let Some(existing) = db.cloud_worker(new.id)? {
                return Ok((existing, false));
            }
            let now = crate::util::now_ms();
            db.conn().execute(
                "INSERT INTO agent_dispatches
                   (issue_id, worktree_path, agent_name, dispatched_at_ms, status,
                    task_kind, source_key)
                 VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?6)",
                params![
                    new.issue_id,
                    new.worktree,
                    new.provider,
                    now,
                    ROSTER_TASK_KIND,
                    new.id
                ],
            )?;
            let roster_id = db.conn().last_insert_rowid();
            db.conn().execute(
                "INSERT INTO cloud_workers
                   (id, env, provider, worktree, base_sha, state, roster_id,
                    created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'queued', ?6, ?7, ?7)",
                params![
                    new.id,
                    new.env,
                    new.provider,
                    new.worktree,
                    new.base_sha,
                    roster_id,
                    now
                ],
            )?;
            let row = db.cloud_worker(new.id)?.expect("row just inserted");
            Ok((row, true))
        })
    }

    pub fn cloud_worker(&self, id: &str) -> Result<Option<CloudWorkerRow>> {
        let sql = format!("SELECT {COLS} FROM cloud_workers WHERE id=?1");
        Ok(self.conn().query_row(&sql, [id], read_row).optional()?)
    }

    /// Look a worker up by the provider's reference.
    pub fn cloud_worker_by_ref(
        &self,
        provider: &str,
        provider_ref: &str,
    ) -> Result<Option<CloudWorkerRow>> {
        let sql = format!("SELECT {COLS} FROM cloud_workers WHERE provider=?1 AND provider_ref=?2");
        Ok(self
            .conn()
            .query_row(&sql, params![provider, provider_ref], read_row)
            .optional()?)
    }

    /// All workers (optionally one provider's), oldest first.
    pub fn cloud_workers(&self, provider: Option<&str>) -> Result<Vec<CloudWorkerRow>> {
        let sql = format!(
            "SELECT {COLS} FROM cloud_workers WHERE (?1 IS NULL OR provider=?1) \
             ORDER BY created_ms, id"
        );
        let mut statement = self.conn().prepare(&sql)?;
        let rows = statement.query_map([provider], read_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Workers whose state is not terminal: what a restart reattaches.
    pub fn cloud_workers_live(&self) -> Result<Vec<CloudWorkerRow>> {
        Ok(self
            .cloud_workers(None)?
            .into_iter()
            .filter(|row| !row.state.is_terminal())
            .collect())
    }

    /// Record the provider's reference once the create returned (or inventory
    /// matched it). Refuses to overwrite a different reference.
    pub fn cloud_worker_set_ref(&self, id: &str, provider_ref: &str) -> Result<()> {
        let changed = self.conn().execute(
            "UPDATE cloud_workers SET provider_ref=?2, updated_ms=?3
             WHERE id=?1 AND (provider_ref IS NULL OR provider_ref=?2)",
            params![id, provider_ref, crate::util::now_ms()],
        )?;
        if changed == 0 {
            bail!("cloud worker {id} is unknown or already bound to another provider reference");
        }
        Ok(())
    }

    /// Apply an observed state. Same-state is a no-op success; an illegal
    /// transition is refused (`Ok(false)`) and nothing changes. The roster row
    /// follows in the same transaction.
    pub fn cloud_worker_apply_state(
        &self,
        id: &str,
        state: WorkerState,
        waiting_approval: bool,
        cost_usd: Option<f64>,
        note: Option<&str>,
    ) -> Result<bool> {
        self.transaction_immediate(|db| {
            let Some(row) = db.cloud_worker(id)? else {
                bail!("unknown cloud worker {id}");
            };
            if row.state != state && !row.state.can_transition_to(state) {
                return Ok(false);
            }
            let waiting = waiting_approval && state == WorkerState::Running;
            let now = crate::util::now_ms();
            db.conn().execute(
                "UPDATE cloud_workers SET state=?2, waiting_approval=?3,
                   cost_usd=COALESCE(?4, cost_usd), note=COALESCE(?5, note), updated_ms=?6
                 WHERE id=?1",
                params![id, state.as_str(), waiting as i64, cost_usd, note, now],
            )?;
            if let Some(roster) = row.roster_id {
                db.conn().execute(
                    "UPDATE agent_dispatches SET status=?2 WHERE id=?1",
                    params![roster, roster_status(state, waiting).as_str()],
                )?;
            }
            Ok(true)
        })
    }

    pub fn cloud_worker_mark_collected(&self, id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE cloud_workers SET collected=1, updated_ms=?2 WHERE id=?1",
            params![id, crate::util::now_ms()],
        )?;
        Ok(())
    }

    pub fn cloud_worker_mark_archived(&self, id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE cloud_workers SET archived=1, updated_ms=?2 WHERE id=?1",
            params![id, crate::util::now_ms()],
        )?;
        Ok(())
    }

    /// Append events, skipping any whose provider event id is already logged,
    /// advance the cursor and prune beyond [`EVENT_RETENTION`]. Returns the
    /// rows that were actually new, in order.
    pub fn cloud_worker_append_events(
        &self,
        id: &str,
        events: &[NewWorkerEvent],
        cursor: Option<&str>,
    ) -> Result<Vec<WorkerEventRow>> {
        self.transaction_immediate(|db| {
            let mut fresh = Vec::new();
            for event in events {
                let inserted = db.conn().execute(
                    "INSERT INTO cloud_worker_events
                       (worker_id, provider_event_id, at_ms, kind, detail)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(worker_id, provider_event_id) DO NOTHING",
                    params![
                        id,
                        event.provider_event_id,
                        event.at_ms,
                        event.kind,
                        event.detail
                    ],
                )?;
                if inserted == 1 {
                    fresh.push(WorkerEventRow {
                        seq: db.conn().last_insert_rowid(),
                        provider_event_id: event.provider_event_id.clone(),
                        at_ms: event.at_ms,
                        kind: event.kind.clone(),
                        detail: event.detail.clone(),
                    });
                }
            }
            if let Some(cursor) = cursor {
                db.conn().execute(
                    "UPDATE cloud_workers SET events_cursor=?2 WHERE id=?1",
                    params![id, cursor],
                )?;
            }
            db.conn().execute(
                "DELETE FROM cloud_worker_events WHERE worker_id=?1 AND seq <= (
                   SELECT seq FROM cloud_worker_events WHERE worker_id=?1
                   ORDER BY seq DESC LIMIT 1 OFFSET ?2)",
                params![id, EVENT_RETENTION as i64],
            )?;
            Ok(fresh)
        })
    }

    /// Logged events after `after_seq`, oldest first.
    pub fn cloud_worker_events(
        &self,
        id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<WorkerEventRow>> {
        let mut statement = self.conn().prepare(
            "SELECT seq, provider_event_id, at_ms, kind, detail FROM cloud_worker_events
             WHERE worker_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
        )?;
        let rows = statement.query_map(params![id, after_seq, limit as i64], |row| {
            Ok(WorkerEventRow {
                seq: row.get(0)?,
                provider_event_id: row.get(1)?,
                at_ms: row.get(2)?,
                kind: row.get(3)?,
                detail: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new<'a>(id: &'a str) -> NewCloudWorker<'a> {
        NewCloudWorker {
            id,
            env: "build-host-1",
            provider: "fake-worker",
            worktree: "wt/one",
            base_sha: "abc",
            issue_id: "worker:one",
        }
    }

    #[test]
    fn begin_writes_ledger_and_roster_rows_idempotently() {
        let db = Db::open_memory().unwrap();
        let (row, created) = db.cloud_worker_begin(new("w1")).unwrap();
        assert!(created);
        assert_eq!(row.provider_ref, None);
        let roster = row.roster_id.unwrap();
        let (again, created) = db.cloud_worker_begin(new("w1")).unwrap();
        assert!(!created);
        assert_eq!(again.roster_id, Some(roster));
        let (agent, status): (String, String) = db
            .conn()
            .query_row(
                "SELECT agent_name, status FROM agent_dispatches WHERE id=?1",
                [roster],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((agent.as_str(), status.as_str()), ("fake-worker", "queued"));
    }

    #[test]
    fn state_maps_onto_roster_and_refuses_illegal_transitions() {
        let db = Db::open_memory().unwrap();
        let (row, _) = db.cloud_worker_begin(new("w1")).unwrap();
        let roster = row.roster_id.unwrap();
        let status = |db: &Db| -> String {
            db.conn()
                .query_row(
                    "SELECT status FROM agent_dispatches WHERE id=?1",
                    [roster],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert!(
            db.cloud_worker_apply_state("w1", WorkerState::Starting, false, None, None)
                .unwrap()
        );
        assert_eq!(status(&db), "spawning");
        assert!(
            db.cloud_worker_apply_state("w1", WorkerState::Running, true, Some(0.5), None)
                .unwrap()
        );
        assert_eq!(status(&db), "waiting_human");
        assert!(
            db.cloud_worker_apply_state("w1", WorkerState::Completed, false, None, None)
                .unwrap()
        );
        assert_eq!(status(&db), "done");
        assert!(
            !db.cloud_worker_apply_state("w1", WorkerState::Running, false, None, None)
                .unwrap()
        );
        assert_eq!(
            db.cloud_worker("w1").unwrap().unwrap().state,
            WorkerState::Completed
        );
        assert!(db.cloud_workers_live().unwrap().is_empty());
    }

    #[test]
    fn events_dedupe_by_provider_id_and_prune_to_retention() {
        let db = Db::open_memory().unwrap();
        db.cloud_worker_begin(new("w1")).unwrap();
        let ev = |n: usize| NewWorkerEvent {
            provider_event_id: format!("e{n}"),
            at_ms: n as i64,
            kind: "output".into(),
            detail: String::new(),
        };
        let first = db
            .cloud_worker_append_events("w1", &[ev(1), ev(2)], Some("e2"))
            .unwrap();
        assert_eq!(first.len(), 2);
        let second = db
            .cloud_worker_append_events("w1", &[ev(2), ev(3)], Some("e3"))
            .unwrap();
        assert_eq!(
            second
                .iter()
                .map(|e| e.provider_event_id.as_str())
                .collect::<Vec<_>>(),
            ["e3"]
        );
        assert_eq!(
            db.cloud_worker("w1")
                .unwrap()
                .unwrap()
                .events_cursor
                .as_deref(),
            Some("e3")
        );
        let many: Vec<_> = (10..10 + EVENT_RETENTION + 50).map(ev).collect();
        db.cloud_worker_append_events("w1", &many, None).unwrap();
        let kept = db.cloud_worker_events("w1", 0, usize::MAX >> 1).unwrap();
        assert_eq!(kept.len(), EVENT_RETENTION);
        assert_eq!(
            kept.last().unwrap().provider_event_id,
            format!("e{}", 10 + EVENT_RETENTION + 49)
        );
    }

    #[test]
    fn set_ref_refuses_a_different_reference() {
        let db = Db::open_memory().unwrap();
        db.cloud_worker_begin(new("w1")).unwrap();
        db.cloud_worker_set_ref("w1", "r1").unwrap();
        db.cloud_worker_set_ref("w1", "r1").unwrap();
        assert!(db.cloud_worker_set_ref("w1", "r2").is_err());
    }
}
