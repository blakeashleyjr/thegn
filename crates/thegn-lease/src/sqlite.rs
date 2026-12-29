//! Durable SQLite authority for logical commands and fenced physical attempts.
//! Callers must run this blocking store on a bounded worker, never a UI loop.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{path::Path, sync::Arc, time::SystemTime};

const MAX_CLAIMS: usize = 64;

const SWEEP_EXPIRED_OUTBOX_SQL: &str = "INSERT INTO command_outbox(run_id,kind,payload)
             SELECT run_id,'expired','{}' FROM command_attempt
             WHERE state='leased' AND expires_ms<=?1";
const SWEEP_EXPIRED_ATTEMPTS_SQL: &str =
    "UPDATE command_attempt SET state='expired', failure='lease expired'
             WHERE state='leased' AND expires_ms<=?1";
const SWEEP_TIMED_OUT_OUTBOX_SQL: &str = "INSERT INTO command_outbox(run_id,kind,payload)
             SELECT run_id,'timed_out','{}' FROM command_queue INDEXED BY command_queue_queued_deadline
             WHERE state='queued' AND deadline_ms<=?1";
const SWEEP_TIMED_OUT_QUEUE_SQL: &str =
    "UPDATE command_queue INDEXED BY command_queue_queued_deadline SET state='timed_out'
             WHERE state='queued' AND deadline_ms<=?1";
const CLAIM_CANDIDATES_SQL: &str = "SELECT run_id,epoch,deadline_ms FROM command_queue WHERE state='queued' AND deadline_ms>?1 ORDER BY run_id LIMIT ?2";

#[derive(Debug)]
pub enum QueueError {
    Sql(rusqlite::Error),
    Conflict,
    Fenced,
    Expired,
    Invalid,
}
impl From<rusqlite::Error> for QueueError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedAttempt {
    pub run_id: String,
    pub worker_id: String,
    pub epoch: u64,
    pub expires_at_ms: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboxEvent {
    pub id: i64,
    pub run_id: String,
    pub kind: String,
    pub payload: String,
}

/// The clock belongs to the authority. `open_with_clock` permits deterministic
/// contract tests; production uses the host clock at the store boundary.
pub struct CommandQueue {
    conn: Connection,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

fn system_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

fn sqlite_integer(value: u64) -> Result<i64, QueueError> {
    i64::try_from(value).map_err(|_| QueueError::Invalid)
}

impl CommandQueue {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, QueueError> {
        Self::open_with_clock(path, system_now_ms)
    }

    pub fn open_with_clock(
        path: impl AsRef<Path>,
        clock: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Result<Self, QueueError> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
            PRAGMA foreign_keys=ON;
            CREATE TABLE IF NOT EXISTS command_queue (
              run_id TEXT PRIMARY KEY, submit_key TEXT NOT NULL UNIQUE,
              request_digest TEXT NOT NULL, state TEXT NOT NULL,
              epoch INTEGER NOT NULL DEFAULT 0, deadline_ms INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS command_attempt (
              run_id TEXT NOT NULL REFERENCES command_queue(run_id), epoch INTEGER NOT NULL,
              worker_id TEXT NOT NULL, state TEXT NOT NULL, expires_ms INTEGER NOT NULL,
              fingerprint TEXT, receipt TEXT, failure TEXT,
              PRIMARY KEY(run_id, epoch));
            CREATE TABLE IF NOT EXISTS command_outbox (
              id INTEGER PRIMARY KEY, run_id TEXT NOT NULL, kind TEXT NOT NULL,
              payload TEXT NOT NULL, delivered INTEGER NOT NULL DEFAULT 0);
            CREATE INDEX IF NOT EXISTS command_ready ON command_queue(state, run_id);
            CREATE INDEX IF NOT EXISTS command_outbox_ready ON command_outbox(delivered, id);
            CREATE INDEX IF NOT EXISTS command_attempt_expired ON command_attempt(expires_ms) WHERE state='leased';
            CREATE INDEX IF NOT EXISTS command_queue_queued_deadline ON command_queue(deadline_ms) WHERE state='queued';",
        )?;
        Ok(Self {
            conn,
            clock: Arc::new(clock),
        })
    }

    /// Admit one logical invocation, or return its existing identity on an
    /// identical retry. A changed body under the same submit key conflicts.
    pub fn admit(
        &mut self,
        run_id: &str,
        submit_key: &str,
        request_digest: &str,
        deadline_ms: u64,
    ) -> Result<String, QueueError> {
        if [run_id, submit_key, request_digest]
            .iter()
            .any(|s| s.is_empty())
        {
            return Err(QueueError::Invalid);
        }
        // An identical retry only needs a snapshot of the immutable
        // submit-key mapping; avoid taking the writer lock that claims and
        // transitions wait behind.
        let existing: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT run_id, request_digest FROM command_queue WHERE submit_key=?1",
                [submit_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, digest)) = existing {
            return if digest == request_digest {
                Ok(id)
            } else {
                Err(QueueError::Conflict)
            };
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let found: Option<(String, String)> = tx
            .query_row(
                "SELECT run_id, request_digest FROM command_queue WHERE submit_key=?1",
                [submit_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, digest)) = found {
            if digest != request_digest {
                return Err(QueueError::Conflict);
            }
            tx.commit()?;
            return Ok(id);
        }
        if deadline_ms <= (self.clock)() {
            return Err(QueueError::Invalid);
        }
        let taken: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM command_queue WHERE run_id=?1)",
            [run_id],
            |r| r.get(0),
        )?;
        if taken {
            return Err(QueueError::Conflict);
        }
        tx.execute("INSERT INTO command_queue(run_id,submit_key,request_digest,state,deadline_ms) VALUES(?1,?2,?3,'queued',?4)", params![run_id, submit_key, request_digest, sqlite_integer(deadline_ms)?])?;
        tx.commit()?;
        Ok(run_id.to_owned())
    }

    /// Bounded transactional claim. Expired physical attempts are retained and
    /// closed before a new monotonically increasing epoch is issued.
    pub fn claim(
        &mut self,
        worker_id: &str,
        limit: usize,
        ttl_ms: u64,
    ) -> Result<Vec<QueuedAttempt>, QueueError> {
        if worker_id.is_empty() || limit == 0 || ttl_ms == 0 {
            return Err(QueueError::Invalid);
        }
        let limit = limit.min(MAX_CLAIMS);
        let ttl_ms = sqlite_integer(ttl_ms)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = (self.clock)();
        let now_sql = sqlite_integer(now)?;
        Self::sweep_expired(&tx, now_sql)?;
        let ids = {
            let mut stmt = tx.prepare(CLAIM_CANDIDATES_SQL)?;
            stmt.query_map(params![now_sql, limit as i64], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
        };
        let mut claimed = Vec::with_capacity(ids.len());
        {
            let mut update = tx.prepare(
                "UPDATE command_queue SET state='leased',epoch=?2 WHERE run_id=?1 AND state='queued'",
            )?;
            let mut insert = tx.prepare(
                "INSERT INTO command_attempt(run_id,epoch,worker_id,state,expires_ms) VALUES(?1,?2,?3,'leased',?4)",
            )?;
            for (run, prior, deadline) in ids {
                let epoch = prior.checked_add(1).ok_or(QueueError::Invalid)?;
                let expiry = now.saturating_add(ttl_ms as u64).min(deadline as u64);
                let expiry_sql = sqlite_integer(expiry)?;
                update.execute(params![run, epoch])?;
                insert.execute(params![run, epoch, worker_id, expiry_sql])?;
                claimed.push(QueuedAttempt {
                    run_id: run,
                    worker_id: worker_id.to_owned(),
                    epoch: epoch as u64,
                    expires_at_ms: expiry,
                });
            }
        }
        tx.commit()?;
        Ok(claimed)
    }

    fn sweep_expired(tx: &rusqlite::Transaction<'_>, now_ms: i64) -> Result<usize, QueueError> {
        tx.execute(SWEEP_EXPIRED_OUTBOX_SQL, [now_ms])?;
        let expired = tx.execute(SWEEP_EXPIRED_ATTEMPTS_SQL, [now_ms])?;
        tx.execute(
            "UPDATE command_queue SET state='queued' WHERE state='leased'
             AND NOT EXISTS (SELECT 1 FROM command_attempt a
               WHERE a.run_id=command_queue.run_id AND a.state='leased')",
            [],
        )?;
        // A queued command past its deadline can never be claimed again, so
        // close it here; otherwise it would sit in 'queued' with no event.
        tx.execute(SWEEP_TIMED_OUT_OUTBOX_SQL, [now_ms])?;
        tx.execute(SWEEP_TIMED_OUT_QUEUE_SQL, [now_ms])?;
        Ok(expired)
    }

    /// Close expired physical attempts, time out queued commands past their
    /// deadline, and make eligible commands visible to the scheduler. Claim
    /// also runs this sweep transactionally. Returns the expired-attempt count.
    pub fn reap_expired(&mut self) -> Result<usize, QueueError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = sqlite_integer((self.clock)())?;
        let expired = Self::sweep_expired(&tx, now)?;
        tx.commit()?;
        Ok(expired)
    }

    pub fn heartbeat(&mut self, attempt: &QueuedAttempt, ttl_ms: u64) -> Result<u64, QueueError> {
        if ttl_ms == 0 {
            return Err(QueueError::Invalid);
        }
        let epoch = sqlite_integer(attempt.epoch)?;
        let ttl = sqlite_integer(ttl_ms)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = (self.clock)();
        let now_sql = sqlite_integer(now)?;
        let lease: Option<(i64, i64)> = tx.query_row("SELECT q.deadline_ms, a.expires_ms FROM command_queue q JOIN command_attempt a USING(run_id) WHERE q.run_id=?1 AND q.epoch=?2 AND q.state='leased' AND q.deadline_ms>?4 AND a.worker_id=?3 AND a.state='leased' AND a.expires_ms>?4", params![attempt.run_id, epoch, attempt.worker_id, now_sql], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let Some((deadline, current_expiry)) = lease else {
            return Err(QueueError::Fenced);
        };
        let expires =
            (now.saturating_add(ttl as u64).min(deadline as u64)).max(current_expiry as u64);
        tx.execute(
            "UPDATE command_attempt SET expires_ms=?3 WHERE run_id=?1 AND epoch=?2",
            params![attempt.run_id, epoch, sqlite_integer(expires)?],
        )?;
        tx.commit()?;
        Ok(expires)
    }

    /// Return a live attempt to the queue. Only its current worker and epoch
    /// may release it; an expired or superseded attempt is fenced.
    pub fn release(&mut self, attempt: &QueuedAttempt) -> Result<(), QueueError> {
        let epoch = sqlite_integer(attempt.epoch)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now_sql = sqlite_integer((self.clock)())?;
        let changed = tx.execute(
            "UPDATE command_attempt SET state='released',failure='released'
             WHERE run_id=?1 AND epoch=?2 AND worker_id=?3 AND state='leased'
               AND expires_ms>?4
               AND EXISTS (SELECT 1 FROM command_queue q
                 WHERE q.run_id=command_attempt.run_id
                   AND q.epoch=command_attempt.epoch AND q.state='leased'
                   AND q.deadline_ms>?4)",
            params![attempt.run_id, epoch, attempt.worker_id, now_sql],
        )?;
        if changed != 1 {
            return Err(QueueError::Fenced);
        }
        tx.execute(
            "UPDATE command_queue SET state='queued'
             WHERE run_id=?1 AND epoch=?2 AND state='leased'",
            params![attempt.run_id, epoch],
        )?;
        tx.execute(
            "INSERT INTO command_outbox(run_id,kind,payload) VALUES(?1,'released','{}')",
            [&attempt.run_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Publish atomically with its event. Receipt lookup precedes current-lease
    /// checks so an accepted identical commit survives expiry and lost replies.
    pub fn commit(
        &mut self,
        attempt: &QueuedAttempt,
        fingerprint: &str,
        receipt: &str,
    ) -> Result<bool, QueueError> {
        if fingerprint.is_empty() || receipt.is_empty() {
            return Err(QueueError::Invalid);
        }
        let epoch = sqlite_integer(attempt.epoch)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Authority time is read after the writer lock is held, not before.
        let now_sql = sqlite_integer((self.clock)())?;
        let old: Option<(String, String)> = tx.query_row("SELECT fingerprint,receipt FROM command_attempt WHERE run_id=?1 AND epoch=?2 AND worker_id=?3 AND state='committed'", params![attempt.run_id, epoch, attempt.worker_id], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        if let Some((accepted, prior_receipt)) = old {
            if accepted != fingerprint || prior_receipt != receipt {
                return Err(QueueError::Conflict);
            }
            tx.commit()?;
            return Ok(false);
        }
        let live: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM command_queue q JOIN command_attempt a USING(run_id) WHERE q.run_id=?1 AND q.epoch=?2 AND q.state='leased' AND q.deadline_ms>?3 AND a.worker_id=?4 AND a.state='leased' AND a.expires_ms>?3)", params![attempt.run_id,epoch,now_sql,attempt.worker_id], |r| r.get(0))?;
        if !live {
            return Err(QueueError::Fenced);
        }
        tx.execute("UPDATE command_attempt SET state='committed',fingerprint=?3,receipt=?4 WHERE run_id=?1 AND epoch=?2", params![attempt.run_id,epoch,fingerprint,receipt])?;
        tx.execute(
            "UPDATE command_queue SET state='complete' WHERE run_id=?1",
            [&attempt.run_id],
        )?;
        tx.execute(
            "INSERT INTO command_outbox(run_id,kind,payload) VALUES(?1,'completed',?2)",
            params![attempt.run_id, receipt],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn cancel(&mut self, run_id: &str) -> Result<(), QueueError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute("UPDATE command_queue SET state='cancelled' WHERE run_id=?1 AND state IN ('queued','leased')", [run_id])?;
        if changed == 0 {
            return Err(QueueError::Conflict);
        }
        tx.execute("UPDATE command_attempt SET state='cancelled',failure='cancelled' WHERE run_id=?1 AND state='leased'", [run_id])?;
        tx.execute(
            "INSERT INTO command_outbox(run_id,kind,payload) VALUES(?1,'cancelled','{}')",
            [run_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Retain failed executions. Ambiguous external effects become a visible
    /// hold and are never silently made eligible for a duplicate execution.
    pub fn fail(
        &mut self,
        attempt: &QueuedAttempt,
        reason: &str,
        outcome_unknown: bool,
    ) -> Result<(), QueueError> {
        if reason.is_empty() {
            return Err(QueueError::Invalid);
        }
        let epoch = sqlite_integer(attempt.epoch)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now_sql = sqlite_integer((self.clock)())?;
        let state = if outcome_unknown { "hold" } else { "failed" };
        let changed = tx.execute("UPDATE command_attempt SET state=?4,failure=?5 WHERE run_id=?1 AND epoch=?2 AND worker_id=?3 AND state='leased' AND expires_ms>?6 AND EXISTS (SELECT 1 FROM command_queue q WHERE q.run_id=command_attempt.run_id AND q.epoch=command_attempt.epoch AND q.state='leased' AND q.deadline_ms>?6)", params![attempt.run_id,epoch,attempt.worker_id,state,reason,now_sql])?;
        if changed != 1 {
            return Err(QueueError::Fenced);
        }
        tx.execute(
            "UPDATE command_queue SET state=?2 WHERE run_id=?1 AND state='leased'",
            params![
                attempt.run_id,
                if outcome_unknown { "hold" } else { "queued" }
            ],
        )?;
        tx.execute(
            "INSERT INTO command_outbox(run_id,kind,payload) VALUES(?1,?2,?3)",
            params![attempt.run_id, state, reason],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn wake_scan(&mut self, limit: usize) -> Result<Vec<String>, QueueError> {
        self.reap_expired()?;
        let now = sqlite_integer((self.clock)())?;
        let mut stmt = self.conn.prepare("SELECT run_id FROM command_queue WHERE state='queued' AND deadline_ms>?1 ORDER BY run_id LIMIT ?2")?;
        Ok(stmt
            .query_map(params![now, limit.min(MAX_CLAIMS) as i64], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?)
    }

    /// Read the durable logical command state, including an ambiguous-effect hold.
    pub fn state(&self, run_id: &str) -> Result<Option<String>, QueueError> {
        Ok(self
            .conn
            .query_row(
                "SELECT state FROM command_queue WHERE run_id=?1",
                [run_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn pending_outbox(&self, limit: usize) -> Result<Vec<OutboxEvent>, QueueError> {
        let mut stmt = self.conn.prepare("SELECT id,run_id,kind,payload FROM command_outbox WHERE delivered=0 ORDER BY id LIMIT ?1")?;
        Ok(stmt
            .query_map([limit.min(MAX_CLAIMS) as i64], |r| {
                Ok(OutboxEvent {
                    id: r.get(0)?,
                    run_id: r.get(1)?,
                    kind: r.get(2)?,
                    payload: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }

    /// Mark one outbox event delivered. Re-acknowledging a delivered event is
    /// harmless; an id the outbox never issued is `Invalid`.
    pub fn acknowledge_outbox(&mut self, id: i64) -> Result<(), QueueError> {
        let changed = self
            .conn
            .execute("UPDATE command_outbox SET delivered=1 WHERE id=?1", [id])?;
        if changed == 0 {
            return Err(QueueError::Invalid);
        }
        Ok(())
    }

    pub fn receipt(
        &self,
        attempt: &QueuedAttempt,
        fingerprint: &str,
    ) -> Result<Option<String>, QueueError> {
        let receipt = self.conn.query_row(
            "SELECT receipt FROM command_attempt WHERE run_id=?1 AND epoch=?2 AND worker_id=?3 AND state='committed' AND fingerprint=?4",
            params![attempt.run_id, sqlite_integer(attempt.epoch)?, attempt.worker_id, fingerprint],
            |row| row.get(0),
        ).optional()?;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::{
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
            mpsc,
        },
        thread,
    };

    fn queue(path: &Path, now: Arc<AtomicU64>) -> CommandQueue {
        CommandQueue::open_with_clock(path, move || now.load(Ordering::SeqCst)).unwrap()
    }

    #[test]
    fn sqlite_claim_fences_expiry_and_replays_accepted_receipt_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(10));
        let mut store = queue(&path, now.clone());
        assert_eq!(store.admit("run", "submit", "digest", 100).unwrap(), "run");
        assert_eq!(
            store.admit("different", "submit", "digest", 100).unwrap(),
            "run"
        );
        assert!(matches!(
            store.admit("run2", "submit", "other", 100),
            Err(QueueError::Conflict)
        ));
        let a = store.claim("worker-a", 1, 10).unwrap().pop().unwrap();
        assert!(store.commit(&a, "fp", "receipt").unwrap());
        now.store(20, Ordering::SeqCst);
        drop(store);
        let mut restarted = queue(&path, now.clone());
        assert!(!restarted.commit(&a, "fp", "receipt").unwrap());
        assert_eq!(
            restarted.receipt(&a, "fp").unwrap().as_deref(),
            Some("receipt")
        );
        assert!(matches!(
            restarted.commit(&a, "other", "receipt"),
            Err(QueueError::Conflict)
        ));
        assert_eq!(restarted.pending_outbox(10).unwrap().len(), 1);
    }

    #[test]
    fn sqlite_serializes_competing_claims_and_holds_unknown_effects() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut seed = queue(&path, now.clone());
        seed.admit("run", "key", "body", 100).unwrap();
        drop(seed);
        let mut workers: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|name| {
                let path = path.clone();
                let now = now.clone();
                let name = name.to_owned();
                thread::spawn(move || queue(&path, now).claim(&name, 8, 10).unwrap())
            })
            .collect();
        let claims: Vec<_> = workers.drain(..).flat_map(|w| w.join().unwrap()).collect();
        assert_eq!(claims.len(), 1);
        let mut store = queue(&path, now.clone());
        store
            .fail(&claims[0], "remote response lost", true)
            .unwrap();
        assert!(store.claim("c", 1, 10).unwrap().is_empty());
        assert_eq!(store.state("run").unwrap().as_deref(), Some("hold"));
        assert_eq!(store.pending_outbox(10).unwrap()[0].kind, "hold");
    }

    #[test]
    fn sqlite_serializes_duplicate_publications_to_one_receipt_and_event() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut seed = queue(&path, now.clone());
        seed.admit("run", "key", "body", 100).unwrap();
        let attempt = seed.claim("worker", 1, 10).unwrap().remove(0);
        drop(seed);

        let queues = [queue(&path, now.clone()), queue(&path, now.clone())];
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let publishers: Vec<_> = queues
            .into_iter()
            .map(|mut queue| {
                let attempt = attempt.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    queue.commit(&attempt, "fingerprint", "receipt")
                })
            })
            .collect();
        barrier.wait();

        let outcomes: Vec<_> = publishers
            .into_iter()
            .map(|publisher| publisher.join().unwrap().unwrap())
            .collect();
        assert_eq!(outcomes.iter().filter(|published| **published).count(), 1);
        assert_eq!(outcomes.iter().filter(|published| !**published).count(), 1);

        let store = queue(&path, now);
        assert_eq!(
            store.receipt(&attempt, "fingerprint").unwrap().as_deref(),
            Some("receipt")
        );
        let events = store.pending_outbox(10).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "completed");
    }

    #[test]
    fn sqlite_publication_rechecks_expiry_after_waiting_for_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(10));
        let mut setup = queue(&path, now.clone());
        setup.admit("run", "key", "body", 100).unwrap();
        let attempt = setup.claim("worker", 1, 20).unwrap().remove(0);
        drop(setup);

        let (clock_tx, clock_rx) = mpsc::channel();
        let clock = now.clone();
        let publisher = CommandQueue::open_with_clock(&path, move || {
            clock_tx.send(()).unwrap();
            clock.load(Ordering::SeqCst)
        })
        .unwrap();
        let mut lock_connection = Connection::open(&path).unwrap();
        let lock = lock_connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let publish_attempt = attempt.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let publish = thread::spawn(move || {
            let mut queue = publisher;
            started_tx.send(()).unwrap();
            let result = queue.commit(&publish_attempt, "fingerprint", "receipt");
            (result, queue)
        });
        started_rx.recv().unwrap();
        let clock_called_while_locked = clock_rx
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_ok();
        now.store(31, Ordering::SeqCst);
        lock.commit().unwrap();
        let (result, queue) = publish.join().unwrap();

        assert!(!clock_called_while_locked);
        assert!(matches!(result, Err(QueueError::Fenced)));
        assert_eq!(queue.state("run").unwrap().as_deref(), Some("leased"));
        assert!(queue.receipt(&attempt, "fingerprint").unwrap().is_none());
        assert!(queue.pending_outbox(10).unwrap().is_empty());
    }

    #[test]
    fn sqlite_publication_storage_failure_rolls_back_for_safe_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now);
        store.admit("run", "key", "body", 100).unwrap();
        let attempt = store.claim("worker", 1, 10).unwrap().remove(0);
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_completed_outbox
                 BEFORE INSERT ON command_outbox
                 WHEN NEW.kind = 'completed'
                 BEGIN SELECT RAISE(ABORT, 'injected storage failure'); END;",
            )
            .unwrap();

        assert!(matches!(
            store.commit(&attempt, "fingerprint", "receipt"),
            Err(QueueError::Sql(_))
        ));
        assert_eq!(store.state("run").unwrap().as_deref(), Some("leased"));
        assert!(store.receipt(&attempt, "fingerprint").unwrap().is_none());
        assert!(store.pending_outbox(10).unwrap().is_empty());

        store
            .conn
            .execute_batch("DROP TRIGGER reject_completed_outbox;")
            .unwrap();
        assert!(store.commit(&attempt, "fingerprint", "receipt").unwrap());
        assert_eq!(store.pending_outbox(10).unwrap().len(), 1);
    }

    #[test]
    fn sqlite_rejects_expired_heartbeat_and_failure_and_invalid_times() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now.clone());
        store.admit("run", "key", "body", 100).unwrap();
        let attempt = store.claim("worker", 1, 10).unwrap().remove(0);
        assert!(matches!(
            store.heartbeat(&attempt, 0),
            Err(QueueError::Invalid)
        ));
        now.store(11, Ordering::SeqCst);
        assert!(matches!(
            store.heartbeat(&attempt, 10),
            Err(QueueError::Fenced)
        ));
        assert!(matches!(
            store.fail(&attempt, "late failure", true),
            Err(QueueError::Fenced)
        ));
        assert!(matches!(
            store.admit("too-late", "late", "body", u64::MAX),
            Err(QueueError::Invalid)
        ));
    }

    #[test]
    fn lease_expires() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now.clone());
        store.admit("run", "key", "body", 100).unwrap();
        let attempt = store.claim("worker", 1, 10).unwrap().remove(0);

        now.store(11, Ordering::SeqCst);
        assert_eq!(store.reap_expired().unwrap(), 1);
        assert_eq!(store.state("run").unwrap().as_deref(), Some("queued"));
        assert!(matches!(
            store.heartbeat(&attempt, 10),
            Err(QueueError::Fenced)
        ));
    }

    #[test]
    fn lease_renew_extends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now.clone());
        store.admit("run", "key", "body", 100).unwrap();
        let attempt = store.claim("worker", 1, 10).unwrap().remove(0);

        now.store(5, Ordering::SeqCst);
        assert_eq!(store.heartbeat(&attempt, 20).unwrap(), 25);
        assert_eq!(store.heartbeat(&attempt, 1).unwrap(), 25);
        now.store(11, Ordering::SeqCst);
        assert_eq!(store.reap_expired().unwrap(), 0);
        assert_eq!(store.heartbeat(&attempt, 20).unwrap(), 31);
    }

    #[test]
    fn fencing_token_monotonic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now.clone());
        store.admit("run", "key", "body", 100).unwrap();
        let first = store.claim("worker-a", 1, 10).unwrap().remove(0);
        assert_eq!(first.epoch, 1);

        now.store(11, Ordering::SeqCst);
        let second = store.claim("worker-b", 1, 10).unwrap().remove(0);
        assert_eq!(second.epoch, 2);
        assert!(matches!(
            store.heartbeat(&first, 10),
            Err(QueueError::Fenced)
        ));
        now.store(21, Ordering::SeqCst);
        let third = store.claim("worker-c", 1, 10).unwrap().remove(0);
        assert_eq!(third.epoch, 3);
        assert!(matches!(
            store.heartbeat(&second, 10),
            Err(QueueError::Fenced)
        ));
    }

    #[test]
    fn steal_only_after_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now.clone());
        store.admit("run", "key", "body", 100).unwrap();
        let first = store.claim("worker-a", 1, 10).unwrap().remove(0);
        drop(store);

        let mut live_observer = queue(&path, now.clone());
        assert!(live_observer.claim("worker-b", 1, 10).unwrap().is_empty());
        drop(live_observer);

        now.store(first.expires_at_ms, Ordering::SeqCst);
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let contenders: Vec<_> = ["worker-b", "worker-c"]
            .into_iter()
            .map(|worker| {
                let path = path.clone();
                let now = now.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    let mut store = queue(&path, now);
                    barrier.wait();
                    store.claim(worker, 1, 10).unwrap()
                })
            })
            .collect();
        barrier.wait();
        let claims: Vec<_> = contenders
            .into_iter()
            .flat_map(|contender| contender.join().unwrap())
            .collect();
        assert_eq!(claims.len(), 1);
        let second = claims.into_iter().next().unwrap();
        assert_eq!(second.epoch, first.epoch + 1);
        let mut stale_releaser = queue(&path, now.clone());
        assert!(matches!(
            stale_releaser.release(&first),
            Err(QueueError::Fenced)
        ));

        let same_worker_path = dir.path().join("same-worker.db");
        let mut same_worker_store = queue(&same_worker_path, now.clone());
        same_worker_store
            .admit("same-run", "same-key", "body", 100)
            .unwrap();
        let old_same_worker = same_worker_store
            .claim("worker-same", 1, 10)
            .unwrap()
            .remove(0);
        now.store(old_same_worker.expires_at_ms, Ordering::SeqCst);
        let new_same_worker = same_worker_store
            .claim("worker-same", 1, 10)
            .unwrap()
            .remove(0);
        assert_eq!(new_same_worker.epoch, old_same_worker.epoch + 1);
        assert!(matches!(
            same_worker_store.release(&old_same_worker),
            Err(QueueError::Fenced)
        ));
        assert_eq!(
            same_worker_store.state("same-run").unwrap().as_deref(),
            Some("leased")
        );
    }

    #[test]
    fn blocked_writer_lock_uses_authority_time_for_release_and_heartbeat() {
        for heartbeat in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("queue.db");
            let now = Arc::new(AtomicU64::new(1));
            let mut seeded = queue(&path, now.clone());
            seeded.admit("run", "key", "body", 100).unwrap();
            let attempt = seeded.claim("worker", 1, 10).unwrap().remove(0);
            drop(seeded);

            let blocker = Connection::open(&path).unwrap();
            blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();
            let (clock_tx, clock_rx) = mpsc::channel();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let worker = {
                let path = path.clone();
                let now = now.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    let mut store = CommandQueue::open_with_clock(&path, move || {
                        let value = now.load(Ordering::SeqCst);
                        clock_tx.send(()).unwrap();
                        value
                    })
                    .unwrap();
                    barrier.wait();
                    if heartbeat {
                        store.heartbeat(&attempt, 10).map(|_| ())
                    } else {
                        store.release(&attempt)
                    }
                })
            };
            barrier.wait();
            assert!(
                clock_rx
                    .recv_timeout(std::time::Duration::from_millis(50))
                    .is_err()
            );
            now.store(11, Ordering::SeqCst);
            blocker.execute_batch("COMMIT;").unwrap();
            assert!(matches!(worker.join().unwrap(), Err(QueueError::Fenced)));
            assert!(clock_rx.try_recv().is_ok());
        }
    }

    #[test]
    fn claim_expiry_starts_after_writer_lock_is_acquired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut seeded = queue(&path, now.clone());
        seeded.admit("run", "key", "body", 100).unwrap();
        drop(seeded);

        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();
        let (clock_tx, clock_rx) = mpsc::channel();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let worker = {
            let path = path.clone();
            let now = now.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                let mut store = CommandQueue::open_with_clock(&path, move || {
                    let value = now.load(Ordering::SeqCst);
                    clock_tx.send(()).unwrap();
                    value
                })
                .unwrap();
                barrier.wait();
                store.claim("worker", 1, 10).unwrap()
            })
        };
        barrier.wait();
        assert!(
            clock_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err()
        );
        now.store(11, Ordering::SeqCst);
        blocker.execute_batch("COMMIT;").unwrap();
        let claimed = worker.join().unwrap().remove(0);
        assert!(clock_rx.try_recv().is_ok());
        assert_eq!(claimed.expires_at_ms, 21);
    }

    #[test]
    fn release_by_non_owner_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now);
        store.admit("run", "key", "body", 100).unwrap();
        let attempt = store.claim("worker-a", 1, 10).unwrap().remove(0);
        let mut other_worker = attempt.clone();
        other_worker.worker_id = "worker-b".to_owned();

        assert!(matches!(
            store.release(&other_worker),
            Err(QueueError::Fenced)
        ));
        assert_eq!(store.state("run").unwrap().as_deref(), Some("leased"));
        assert!(store.claim("worker-b", 1, 10).unwrap().is_empty());
        store.release(&attempt).unwrap();
        assert_eq!(store.state("run").unwrap().as_deref(), Some("queued"));
    }

    #[test]
    fn sqlite_store_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now.clone());
        store.admit("run", "key", "body", 100).unwrap();
        let first = store.claim("worker-a", 1, 10).unwrap().remove(0);
        drop(store);

        let mut reopened = queue(&path, now.clone());
        assert_eq!(reopened.state("run").unwrap().as_deref(), Some("leased"));
        assert!(reopened.claim("worker-b", 1, 10).unwrap().is_empty());
        now.store(11, Ordering::SeqCst);
        let second = reopened.claim("worker-b", 1, 10).unwrap().remove(0);
        assert_eq!(second.epoch, first.epoch + 1);
    }

    #[test]
    fn sqlite_cancel_and_commit_have_one_serialized_winner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now.clone());
        store.admit("run", "key", "body", 100).unwrap();
        let attempt = store.claim("worker", 1, 10).unwrap().remove(0);
        drop(store);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let cancel = {
            let path = path.clone();
            let now = now.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                let mut queue = queue(&path, now);
                barrier.wait();
                queue.cancel("run")
            })
        };
        let commit = {
            let barrier = barrier.clone();
            let path = path.clone();
            let now = now.clone();
            thread::spawn(move || {
                let mut queue = queue(&path, now);
                barrier.wait();
                queue.commit(&attempt, "fp", "receipt")
            })
        };
        let cancelled = cancel.join().unwrap().is_ok();
        let committed = matches!(commit.join().unwrap(), Ok(true));
        assert_ne!(cancelled, committed);
        let queue = queue(&path, now);
        let state = queue.state("run").unwrap().unwrap();
        assert!(matches!(state.as_str(), "cancelled" | "complete"));
        assert_eq!(queue.pending_outbox(10).unwrap().len(), 1);
    }

    #[test]
    fn wake_scan_reaps_expired_work_after_restart_and_outbox_ack_is_durable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now.clone());
        store.admit("run", "key", "body", 100).unwrap();
        let attempt = store.claim("worker", 1, 10).unwrap().remove(0);
        assert_eq!(attempt.epoch, 1);
        drop(store);

        now.store(11, Ordering::SeqCst);
        let mut restarted = queue(&path, now);
        assert_eq!(restarted.wake_scan(10).unwrap(), vec!["run".to_owned()]);
        let event = restarted.pending_outbox(10).unwrap().remove(0);
        assert_eq!(event.kind, "expired");
        assert_eq!(restarted.pending_outbox(10).unwrap()[0].id, event.id);
        restarted.acknowledge_outbox(event.id).unwrap();
        assert!(restarted.pending_outbox(10).unwrap().is_empty());
    }

    #[test]
    fn queued_command_past_deadline_times_out_with_outbox_event() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now.clone());
        store.admit("a-never-claimed", "key-a", "body", 50).unwrap();
        store.admit("b-released", "key-b", "body", 100).unwrap();
        store.admit("c-live", "key-c", "body", 1_000).unwrap();

        // `b-released` goes back to 'queued' through a live release.
        now.store(60, Ordering::SeqCst);
        let attempt = store.claim("worker", 1, 10).unwrap().remove(0);
        assert_eq!(attempt.run_id, "b-released");
        assert_eq!(
            store.state("a-never-claimed").unwrap().as_deref(),
            Some("timed_out")
        );
        store.release(&attempt).unwrap();

        now.store(100, Ordering::SeqCst);
        assert_eq!(store.wake_scan(10).unwrap(), vec!["c-live".to_owned()]);
        assert_eq!(
            store.state("b-released").unwrap().as_deref(),
            Some("timed_out")
        );
        let timed_out: Vec<_> = store
            .pending_outbox(10)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "timed_out")
            .map(|e| e.run_id)
            .collect();
        assert_eq!(timed_out, vec!["a-never-claimed", "b-released"]);

        // Terminal: a later sweep neither re-emits nor revives them.
        assert_eq!(store.reap_expired().unwrap(), 0);
        assert!(matches!(
            store.cancel("b-released"),
            Err(QueueError::Conflict)
        ));
        let claimed = store.claim("other", 8, 10).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].run_id, "c-live");
        assert_eq!(
            store
                .pending_outbox(10)
                .unwrap()
                .iter()
                .filter(|e| e.kind == "timed_out")
                .count(),
            2
        );
    }

    #[test]
    fn leased_command_past_deadline_times_out_after_lease_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now.clone());
        store.admit("run", "key", "body", 100).unwrap();
        let attempt = store.claim("worker", 1, 1_000).unwrap().remove(0);
        assert_eq!(attempt.expires_at_ms, 100);

        now.store(100, Ordering::SeqCst);
        assert_eq!(store.reap_expired().unwrap(), 1);
        assert_eq!(store.state("run").unwrap().as_deref(), Some("timed_out"));
        let kinds: Vec<_> = store
            .pending_outbox(10)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(kinds, vec!["expired".to_owned(), "timed_out".to_owned()]);
    }

    #[test]
    fn acknowledge_outbox_rejects_unknown_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now);
        assert!(matches!(
            store.acknowledge_outbox(42),
            Err(QueueError::Invalid)
        ));
        store.admit("run", "key", "body", 100).unwrap();
        store.cancel("run").unwrap();
        let event = store.pending_outbox(10).unwrap().remove(0);
        store.acknowledge_outbox(event.id).unwrap();
        // Re-acknowledging a delivered event stays idempotent.
        store.acknowledge_outbox(event.id).unwrap();
        assert!(matches!(
            store.acknowledge_outbox(event.id + 1),
            Err(QueueError::Invalid)
        ));
    }

    #[test]
    fn commit_fail_and_reap_read_clock_after_writer_lock() {
        for op in 0..3 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("queue.db");
            let now = Arc::new(AtomicU64::new(1));
            let mut seeded = queue(&path, now.clone());
            seeded.admit("run", "key", "body", 100).unwrap();
            let attempt = seeded.claim("worker", 1, 10).unwrap().remove(0);
            drop(seeded);

            let blocker = Connection::open(&path).unwrap();
            let mut worker_store = {
                let now = now.clone();
                CommandQueue::open_with_clock(&path, move || now.load(Ordering::SeqCst)).unwrap()
            };
            let (busy_tx, busy_rx) = mpsc::channel();
            worker_store
                .conn
                .busy_handler(Some(move |_| {
                    busy_tx.send(()).unwrap();
                    true
                }))
                .unwrap();
            blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();
            let worker = {
                thread::spawn(move || {
                    if op == 0 {
                        worker_store.commit(&attempt, "fp", "receipt").map(|_| 0)
                    } else if op == 1 {
                        worker_store.fail(&attempt, "boom", false).map(|_| 0)
                    } else {
                        worker_store.reap_expired()
                    }
                })
            };
            busy_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("worker must reach SQLite's busy handler before the clock advances");
            now.store(11, Ordering::SeqCst);
            blocker.execute_batch("COMMIT;").unwrap();
            let result = worker.join().unwrap();
            if op == 2 {
                assert_eq!(result.unwrap(), 1);
                let queue = queue(&path, now.clone());
                let events = queue.pending_outbox(10).unwrap();
                assert_eq!(events.len(), 1);
                let event = &events[0];
                assert_eq!(event.kind, "expired");
                assert_eq!(event.run_id, "run");
            } else {
                assert!(matches!(result, Err(QueueError::Fenced)));
            }
        }
    }

    #[test]
    fn sqlite_claim_prepares_attempt_statements_once_per_batch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(1));
        let mut store = queue(&path, now);
        for i in 0..MAX_CLAIMS {
            store
                .admit(
                    &format!("run-{i:02}"),
                    &format!("key-{i:02}"),
                    "digest",
                    1_000,
                )
                .unwrap();
        }
        let updates = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inserts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (update_count, insert_count) = (updates.clone(), inserts.clone());
        store
            .conn
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                match ctx.action {
                    AuthAction::Update {
                        table_name: "command_queue",
                        column_name: "epoch",
                    } => update_count.fetch_add(1, Ordering::SeqCst),
                    AuthAction::Insert {
                        table_name: "command_attempt",
                    } => insert_count.fetch_add(1, Ordering::SeqCst),
                    _ => 0,
                };
                Authorization::Allow
            }))
            .unwrap();

        let claimed = store.claim("worker", MAX_CLAIMS, 10).unwrap();

        assert_eq!(claimed.len(), MAX_CLAIMS);
        for (i, attempt) in claimed.iter().enumerate() {
            assert_eq!(attempt.run_id, format!("run-{i:02}"));
            assert_eq!(attempt.epoch, 1);
            assert_eq!(attempt.expires_at_ms, 11);
        }
        assert_eq!(updates.load(Ordering::SeqCst), 1);
        assert_eq!(inserts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn admit_reused_run_id_with_new_submit_key_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = queue(&dir.path().join("queue.db"), Arc::new(AtomicU64::new(1)));
        store.admit("run", "key-a", "body", 100).unwrap();
        assert!(matches!(
            store.admit("run", "key-b", "body", 100),
            Err(QueueError::Conflict)
        ));
    }

    #[test]
    fn expiry_sweeps_use_partial_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let store = queue(&dir.path().join("queue.db"), Arc::new(AtomicU64::new(1)));
        fn plan(store: &CommandQueue, sql: &str, bindings: impl rusqlite::Params) -> String {
            let mut stmt = store
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let rows: Vec<String> = stmt
                .query_map(bindings, |row| row.get(3))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            rows.join("\n")
        }

        let expired_outbox = plan(&store, SWEEP_EXPIRED_OUTBOX_SQL, [10i64]);
        assert!(
            expired_outbox.contains("command_attempt_expired"),
            "{expired_outbox}"
        );
        assert!(
            !expired_outbox.contains("SCAN command_attempt"),
            "{expired_outbox}"
        );

        let expired_attempts = plan(&store, SWEEP_EXPIRED_ATTEMPTS_SQL, [10i64]);
        assert!(
            expired_attempts.contains("command_attempt_expired"),
            "{expired_attempts}"
        );
        assert!(
            !expired_attempts.contains("SCAN command_attempt"),
            "{expired_attempts}"
        );

        let timed_out_outbox = plan(&store, SWEEP_TIMED_OUT_OUTBOX_SQL, [10i64]);
        assert!(
            timed_out_outbox.contains("command_queue_queued_deadline"),
            "{timed_out_outbox}"
        );

        let timed_out = plan(&store, SWEEP_TIMED_OUT_QUEUE_SQL, [10i64]);
        assert!(
            timed_out.contains("command_queue_queued_deadline"),
            "{timed_out}"
        );

        let claimed = plan(&store, CLAIM_CANDIDATES_SQL, [10i64, 10i64]);
        assert!(claimed.contains("USING INDEX command_ready"), "{claimed}");
        assert!(!claimed.contains("TEMP B-TREE"), "{claimed}");
    }

    #[test]
    fn idempotent_admit_retry_does_not_wait_for_writer_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(10));
        let mut seed = queue(&path, now.clone());
        seed.admit("run", "submit", "digest", 100).unwrap();
        drop(seed);

        let mut store = queue(&path, now);
        store.conn.busy_handler(Some(|_| false)).unwrap();
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

        assert_eq!(
            store.admit("other", "submit", "digest", 100).unwrap(),
            "run"
        );
        assert!(matches!(
            store.admit("other", "submit", "other-digest", 100),
            Err(QueueError::Conflict)
        ));
        blocker.execute_batch("COMMIT;").unwrap();
        assert_eq!(store.admit("new", "new-key", "body", 100).unwrap(), "new");
    }
}
