//! Durable local authority for shard attempts. All methods perform blocking I/O;
//! callers must run them on a bounded worker, not an event loop.
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};
use thegn_lease::{AttemptLease, Error as LeaseError};

// SQLite's journal-mode switch is outside a transaction. Serialize local
// openers so they cannot race while enabling WAL and initializing the schema.
static SCHEMA_INIT_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug)]
pub enum QueueError {
    Sql(rusqlite::Error),
    Io(std::io::Error),
    Conflict,
    Fenced,
    Invalid,
    Lease(LeaseError),
}
impl From<rusqlite::Error> for QueueError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    pub run_id: String,
    pub worker_id: String,
    pub pool_id: String,
    pub epoch: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptUsage {
    pub run_id: String,
    pub epoch: u64,
    pub usage_json: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptRecord {
    pub run_id: String,
    pub epoch: u64,
    pub worker_id: String,
    pub pool_id: String,
    pub state: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitOutcome {
    Published(String),
    Replay(String),
}

pub struct Queue {
    conn: Connection,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as u64
}
fn sql_int(value: u64) -> Result<i64, QueueError> {
    i64::try_from(value).map_err(|_| QueueError::Invalid)
}

#[cfg(unix)]
fn sqlite_open_path(path: &Path) -> Result<PathBuf, QueueError> {
    if path == Path::new(":memory:")
        || path
            .to_str()
            .is_some_and(|value| value.starts_with("file:"))
    {
        return Ok(path.to_path_buf());
    }
    // SQLite's NOFOLLOW also rejects symlinked ancestors such as /var on
    // macOS. Canonicalize only the parent so a symlink at the database path
    // itself is still refused while system path aliases remain usable.
    let Some(name) = path.file_name() else {
        return Ok(path.to_path_buf());
    };
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = std::fs::canonicalize(parent).map_err(QueueError::Io)?;
    Ok(parent.join(name))
}

#[cfg(not(unix))]
fn sqlite_open_path(path: &Path) -> Result<PathBuf, QueueError> {
    Ok(path.to_path_buf())
}

#[cfg(unix)]
fn restrict_database_to_owner(path: &Path) -> Result<(), QueueError> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(path)
        .map_err(QueueError::Io)?
        .permissions();
    permissions.set_mode(0o600);
    std::fs::set_permissions(path, permissions).map_err(QueueError::Io)
}

#[cfg(not(unix))]
fn restrict_database_to_owner(_path: &Path) -> Result<(), QueueError> {
    Ok(())
}

// Mirrors the confined guest path rule used by job submissions and results
// (`thegn_job_spec::validation::check_path`, private to a crate this one does
// not depend on): the same characters, control-character, whole-path and
// per-component byte limits. Keep the two in step.
const MAX_ARTIFACT_PATH_BYTES: usize = 1024;
const MAX_ARTIFACT_COMPONENT_BYTES: usize = 255;

fn valid_artifact_name(name: &str) -> bool {
    if name.len() > MAX_ARTIFACT_PATH_BYTES {
        return false;
    }
    let name = name.strip_suffix('/').unwrap_or(name);
    !name.is_empty()
        && !name.starts_with(['/', '~'])
        && !name.contains(['\0', '\\', ':'])
        && !name.chars().any(char::is_control)
        && name.trim() == name
        && name.split('/').all(|part| {
            !part.trim().is_empty()
                && part.len() <= MAX_ARTIFACT_COMPONENT_BYTES
                && part != "."
                && part != ".."
        })
}

impl Queue {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, QueueError> {
        Self::open_with_clock(path, now_ms)
    }
    pub fn open_with_clock(
        path: impl AsRef<Path>,
        clock: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Result<Self, QueueError> {
        let _schema_init_guard = SCHEMA_INIT_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let open_path = sqlite_open_path(path.as_ref())?;
        #[cfg(unix)]
        let flags = OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        #[cfg(not(unix))]
        let flags = OpenFlags::default();
        let mut conn = Connection::open_with_flags(&open_path, flags)?;
        restrict_database_to_owner(&open_path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS job_run(run_id TEXT PRIMARY KEY, submit_key TEXT NOT NULL UNIQUE,
                  request_digest TEXT NOT NULL, state TEXT NOT NULL, epoch INTEGER NOT NULL DEFAULT 0,
                  deadline_ms INTEGER NOT NULL, available_ms INTEGER NOT NULL DEFAULT 0);
                CREATE TABLE IF NOT EXISTS job_attempt(run_id TEXT NOT NULL REFERENCES job_run(run_id),
                  epoch INTEGER NOT NULL, worker_id TEXT NOT NULL, pool_id TEXT NOT NULL, state TEXT NOT NULL,
                  expires_ms INTEGER NOT NULL, usage_json TEXT, fingerprint TEXT, receipt TEXT,
                  PRIMARY KEY(run_id,epoch));
                CREATE TABLE IF NOT EXISTS job_artifact(run_id TEXT NOT NULL, epoch INTEGER NOT NULL,
                  name TEXT NOT NULL, digest TEXT NOT NULL, PRIMARY KEY(run_id,name),
                  FOREIGN KEY(run_id,epoch) REFERENCES job_attempt(run_id,epoch));
                CREATE TABLE IF NOT EXISTS job_usage(run_id TEXT NOT NULL, epoch INTEGER NOT NULL,
                  usage_json TEXT NOT NULL, PRIMARY KEY(run_id,epoch),
                  FOREIGN KEY(run_id,epoch) REFERENCES job_attempt(run_id,epoch));",
            )?;
            let columns = {
                let mut table_info = tx.prepare("PRAGMA table_info(job_run)")?;
                table_info
                    .query_map([], |row| row.get::<_, String>(1))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            if !columns.iter().any(|column| column == "available_ms") {
                tx.execute(
                    "ALTER TABLE job_run ADD COLUMN available_ms INTEGER NOT NULL DEFAULT 0",
                    [],
                )?;
            }
            tx.commit()?;
        }
        Ok(Self {
            conn,
            clock: Arc::new(clock),
        })
    }

    pub fn admit(
        &mut self,
        run: &str,
        key: &str,
        digest: &str,
        deadline_ms: u64,
    ) -> Result<(), QueueError> {
        if [run, key, digest].iter().any(|s| s.is_empty()) {
            return Err(QueueError::Invalid);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old: Option<(String, String)> = tx
            .query_row(
                "SELECT run_id,request_digest FROM job_run WHERE submit_key=?1",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((old_run, old_digest)) = old {
            if old_run != run || old_digest != digest {
                return Err(QueueError::Conflict);
            }
        } else {
            // Only a new admission must still be in the future; an identical
            // replay of an existing row stays idempotent after its deadline.
            if deadline_ms <= (self.clock)() {
                return Err(QueueError::Invalid);
            }
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM job_run WHERE run_id=?1)",
                [run],
                |r| r.get(0),
            )?;
            if exists {
                // Same run id under a different submit key is a conflict, not a SQL fault.
                return Err(QueueError::Conflict);
            }
            tx.execute("INSERT INTO job_run(run_id,submit_key,request_digest,state,deadline_ms) VALUES(?1,?2,?3,'queued',?4)", params![run,key,digest,sql_int(deadline_ms)?])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Expire the prior physical attempt and allocate the next epoch atomically.
    pub fn claim(
        &mut self,
        run: &str,
        pool: &str,
        worker: &str,
        ttl_ms: u64,
    ) -> Result<Attempt, QueueError> {
        if [run, pool, worker].iter().any(|s| s.is_empty()) || ttl_ms == 0 {
            return Err(QueueError::Invalid);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Read the clock only once the write lock is held; waiting for the lock
        // must not leave a stale timestamp in the expiry decision.
        let now = (self.clock)();
        let row: Option<(i64, i64, String, i64)> = tx
            .query_row(
                "SELECT epoch,deadline_ms,state,available_ms FROM job_run WHERE run_id=?1",
                [run],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((prior, deadline, state, available)) = row else {
            return Err(QueueError::Conflict);
        };
        let prior_epoch = u64::try_from(prior).map_err(|_| QueueError::Invalid)?;
        let deadline_ms = u64::try_from(deadline).map_err(|_| QueueError::Invalid)?;
        let available_ms = u64::try_from(available).map_err(|_| QueueError::Invalid)?;
        if now < available_ms {
            return Err(QueueError::Conflict);
        }
        if state == "complete" || state == "cancelled" {
            return Err(QueueError::Conflict);
        }
        if state == "leased" {
            let expired = tx.execute("UPDATE job_attempt SET state='expired' WHERE run_id=?1 AND epoch=?2 AND state='leased' AND expires_ms<=?3", params![run,prior,sql_int(now)?])?;
            if expired != 1 {
                return Err(QueueError::Conflict);
            }
        } else if state != "queued" {
            return Err(QueueError::Conflict);
        }
        let lease = AttemptLease::claim(
            prior_epoch,
            run.into(),
            worker.into(),
            now,
            NonZeroU64::new(ttl_ms).ok_or(QueueError::Invalid)?,
            deadline_ms,
        )
        .map_err(QueueError::Lease)?;
        let epoch = i64::try_from(lease.token().epoch.get()).map_err(|_| QueueError::Invalid)?;
        let expires = sql_int(lease.expires_at_ms())?;
        tx.execute(
            "UPDATE job_run SET state='leased',epoch=?2 WHERE run_id=?1",
            params![run, epoch],
        )?;
        tx.execute("INSERT INTO job_attempt(run_id,epoch,worker_id,pool_id,state,expires_ms) VALUES(?1,?2,?3,?4,'leased',?5)", params![run,epoch,worker,pool,expires])?;
        tx.commit()?;
        Ok(Attempt {
            run_id: run.into(),
            worker_id: worker.into(),
            pool_id: pool.into(),
            epoch: lease.token().epoch.get(),
        })
    }

    /// Fail the current execution and make the run claimable after the caller-supplied delay.
    /// The next successful claim advances the epoch.
    pub fn retry(&mut self, attempt: &Attempt, backoff_ms: u64) -> Result<(), QueueError> {
        let epoch = sql_int(attempt.epoch)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = (self.clock)();
        let available = sql_int(now.saturating_add(backoff_ms))?;
        let changed = tx.execute(
            "UPDATE job_attempt SET state='failed' WHERE run_id=?1 AND epoch=?2
              AND worker_id=?3 AND pool_id=?4 AND state='leased'
              AND expires_ms>?5
              AND EXISTS(SELECT 1 FROM job_run WHERE run_id=?1 AND epoch=?2
                AND state='leased' AND deadline_ms>?5)",
            params![
                attempt.run_id,
                epoch,
                attempt.worker_id,
                attempt.pool_id,
                sql_int(now)?
            ],
        )?;
        if changed != 1 {
            return Err(QueueError::Fenced);
        }
        tx.execute(
            "UPDATE job_run SET state='queued',available_ms=?2 WHERE run_id=?1",
            params![attempt.run_id, available],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Cancel a queued or leased run and close its current physical attempt.
    pub fn cancel(&mut self, run: &str) -> Result<(), QueueError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE job_run SET state='cancelled' WHERE run_id=?1 AND state IN ('queued','leased')",
            [run],
        )?;
        if changed != 1 {
            return Err(QueueError::Conflict);
        }
        tx.execute(
            "UPDATE job_attempt SET state='cancelled' WHERE run_id=?1 AND state='leased'",
            [run],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Record measured usage for this physical execution, including a late report
    /// from an expired attempt. The attempt identity is immutable and unique.
    pub fn record_usage(&mut self, attempt: &Attempt, usage_json: &str) -> Result<(), QueueError> {
        if usage_json.is_empty() {
            return Err(QueueError::Invalid);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owner: Option<(String, String)> = tx
            .query_row(
                "SELECT worker_id,pool_id FROM job_attempt WHERE run_id=?1 AND epoch=?2",
                params![attempt.run_id, sql_int(attempt.epoch)?],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if owner != Some((attempt.worker_id.clone(), attempt.pool_id.clone())) {
            return Err(QueueError::Fenced);
        }
        tx.execute("INSERT INTO job_usage(run_id,epoch,usage_json) VALUES(?1,?2,?3) ON CONFLICT(run_id,epoch) DO UPDATE SET usage_json=excluded.usage_json", params![attempt.run_id,sql_int(attempt.epoch)?,usage_json])?;
        tx.execute(
            "UPDATE job_attempt SET usage_json=?3 WHERE run_id=?1 AND epoch=?2",
            params![attempt.run_id, sql_int(attempt.epoch)?, usage_json],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Atomically publish artifacts and receipt once. An identical retry returns
    /// the acknowledged receipt after expiry or process restart.
    pub fn publish(
        &mut self,
        attempt: &Attempt,
        fingerprint: &str,
        receipt: &str,
        artifacts: &[(String, String)],
    ) -> Result<CommitOutcome, QueueError> {
        if fingerprint.is_empty() || receipt.is_empty() {
            return Err(QueueError::Invalid);
        }
        let mut artifact_names = HashSet::with_capacity(artifacts.len());
        if artifacts.iter().any(|(name, digest)| {
            digest.is_empty() || !valid_artifact_name(name) || !artifact_names.insert(name.as_str())
        }) {
            return Err(QueueError::Invalid);
        }
        let epoch = sql_int(attempt.epoch)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Read the clock after the write lock is acquired so a lease that
        // expired while we waited cannot still be treated as live.
        let now = sql_int((self.clock)())?;
        let accepted: Option<(String,String)> = tx.query_row("SELECT fingerprint,receipt FROM job_attempt WHERE run_id=?1 AND epoch=?2 AND worker_id=?3 AND pool_id=?4 AND state='committed'", params![attempt.run_id,epoch,attempt.worker_id,attempt.pool_id], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        if let Some((old_fp, old_receipt)) = accepted {
            if old_fp != fingerprint || old_receipt != receipt {
                return Err(QueueError::Conflict);
            }
            // Names are unique per run (primary key), so a name→digest map
            // compares the sets without cloning every requested pair.
            let stored_artifacts: HashMap<String, String> = {
                let mut stmt =
                    tx.prepare("SELECT name,digest FROM job_artifact WHERE run_id=?1")?;
                stmt.query_map([attempt.run_id.as_str()], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<HashMap<_, _>, _>>()?
            };
            let same_artifacts = stored_artifacts.len() == artifacts.len()
                && artifacts
                    .iter()
                    .all(|(name, digest)| stored_artifacts.get(name) == Some(digest));
            if !same_artifacts {
                return Err(QueueError::Conflict);
            }
            tx.commit()?;
            return Ok(CommitOutcome::Replay(old_receipt));
        }
        let live: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM job_run r JOIN job_attempt a USING(run_id) WHERE r.run_id=?1 AND r.epoch=?2 AND r.state='leased' AND r.deadline_ms>?3 AND a.epoch=?2 AND a.worker_id=?4 AND a.pool_id=?5 AND a.state='leased' AND a.expires_ms>?3)", params![attempt.run_id,epoch,now,attempt.worker_id,attempt.pool_id], |r| r.get(0))?;
        if !live {
            return Err(QueueError::Fenced);
        }
        {
            // Compile the insert once for the whole manifest rather than once
            // per artifact.
            let mut insert = tx.prepare(
                "INSERT INTO job_artifact(run_id,epoch,name,digest) VALUES(?1,?2,?3,?4) \
                 ON CONFLICT(run_id,name) DO NOTHING",
            )?;
            for (name, digest) in artifacts {
                let inserted = insert.execute(params![attempt.run_id, epoch, name, digest])?;
                if inserted == 0 {
                    return Err(QueueError::Conflict);
                }
            }
        }
        tx.execute("UPDATE job_attempt SET state='committed',fingerprint=?3,receipt=?4 WHERE run_id=?1 AND epoch=?2", params![attempt.run_id,epoch,fingerprint,receipt])?;
        tx.execute(
            "UPDATE job_run SET state='complete' WHERE run_id=?1",
            [&attempt.run_id],
        )?;
        tx.commit()?;
        Ok(CommitOutcome::Published(receipt.into()))
    }

    pub fn usage(&self, run: &str) -> Result<Vec<AttemptUsage>, QueueError> {
        let mut stmt = self
            .conn
            .prepare("SELECT epoch,usage_json FROM job_usage WHERE run_id=?1 ORDER BY epoch")?;
        Ok(stmt
            .query_map([run], |r| {
                Ok(AttemptUsage {
                    run_id: run.into(),
                    epoch: r.get::<_, i64>(0)? as u64,
                    usage_json: r.get(1)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub fn history(&self, run: &str) -> Result<Vec<AttemptRecord>, QueueError> {
        let mut stmt = self.conn.prepare(
            "SELECT epoch,worker_id,pool_id,state FROM job_attempt WHERE run_id=?1 ORDER BY epoch",
        )?;
        Ok(stmt
            .query_map([run], |r| {
                Ok(AttemptRecord {
                    run_id: run.into(),
                    epoch: r.get::<_, i64>(0)? as u64,
                    worker_id: r.get(1)?,
                    pool_id: r.get(2)?,
                    state: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }
    pub fn artifacts(&self, run: &str) -> Result<Vec<(String, String)>, QueueError> {
        let mut stmt = self
            .conn
            .prepare("SELECT name,digest FROM job_artifact WHERE run_id=?1 ORDER BY name")?;
        Ok(stmt
            .query_map([run], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?)
    }
}

#[cfg(test)]
mod publish_tests {
    use super::*;

    #[test]
    fn publish_maps_name_already_stored_for_run_to_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let mut queue = Queue::open_with_clock(dir.path().join("queue.db"), || 10).unwrap();
        queue.admit("run", "submit", "digest", 1_000).unwrap();
        let attempt = queue.claim("run", "pool", "worker", 100).unwrap();
        // The public API completes the run on publish, so seed a row that a
        // previous publication for this run would have left behind.
        queue
            .conn
            .execute(
                "INSERT INTO job_artifact(run_id,epoch,name,digest) VALUES('run',?1,'out.tar','sha256:old')",
                [sql_int(attempt.epoch).unwrap()],
            )
            .unwrap();

        let artifacts = [("out.tar".to_string(), "sha256:new".to_string())];
        assert!(matches!(
            queue.publish(&attempt, "fingerprint", "receipt", &artifacts),
            Err(QueueError::Conflict)
        ));
        assert_eq!(queue.history("run").unwrap()[0].state, "leased");
    }

    /// The manifest insert reuses one prepared statement; a collision on a
    /// later artifact must still roll back the earlier ones.
    #[test]
    fn publish_rolls_back_whole_manifest_on_late_name_collision() {
        let dir = tempfile::tempdir().unwrap();
        let mut queue = Queue::open_with_clock(dir.path().join("queue.db"), || 10).unwrap();
        queue.admit("run", "submit", "digest", 1_000).unwrap();
        let attempt = queue.claim("run", "pool", "worker", 100).unwrap();
        queue
            .conn
            .execute(
                "INSERT INTO job_artifact(run_id,epoch,name,digest) VALUES('run',?1,'c','sha256:old')",
                [sql_int(attempt.epoch).unwrap()],
            )
            .unwrap();
        let artifacts: Vec<(String, String)> = ["a", "b", "c", "d"]
            .iter()
            .map(|name| (name.to_string(), format!("sha256:{name}")))
            .collect();

        assert!(matches!(
            queue.publish(&attempt, "fingerprint", "receipt", &artifacts),
            Err(QueueError::Conflict)
        ));
        assert_eq!(
            queue.artifacts("run").unwrap(),
            vec![("c".to_string(), "sha256:old".to_string())]
        );
        assert_eq!(queue.history("run").unwrap()[0].state, "leased");
    }

    /// Replay compares the manifest as a name→digest set: order is ignored,
    /// while a changed digest, a missing or an extra name is a conflict.
    #[test]
    fn publish_replay_compares_manifest_as_name_digest_set() {
        let dir = tempfile::tempdir().unwrap();
        let mut queue = Queue::open_with_clock(dir.path().join("queue.db"), || 10).unwrap();
        queue.admit("run", "submit", "digest", 1_000).unwrap();
        let attempt = queue.claim("run", "pool", "worker", 100).unwrap();
        let artifacts: Vec<(String, String)> = (0..64)
            .map(|i| (format!("out/{i}.bin"), format!("sha256:{i}")))
            .collect();
        assert!(matches!(
            queue.publish(&attempt, "fp", "receipt", &artifacts),
            Ok(CommitOutcome::Published(_))
        ));

        let mut reversed = artifacts.clone();
        reversed.reverse();
        assert!(matches!(
            queue.publish(&attempt, "fp", "receipt", &reversed),
            Ok(CommitOutcome::Replay(receipt)) if receipt == "receipt"
        ));

        let mut changed = artifacts.clone();
        changed[40].1 = "sha256:other".into();
        let missing = artifacts[1..].to_vec();
        let mut extra = artifacts.clone();
        extra.push(("out/extra.bin".into(), "sha256:extra".into()));
        for manifest in [&changed, &missing, &extra] {
            assert!(matches!(
                queue.publish(&attempt, "fp", "receipt", manifest),
                Err(QueueError::Conflict)
            ));
        }
        assert!(matches!(
            queue.publish(&attempt, "other-fp", "receipt", &artifacts),
            Err(QueueError::Conflict)
        ));
        assert_eq!(queue.artifacts("run").unwrap().len(), 64);
    }

    #[test]
    fn publish_requires_matching_attempt_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let mut queue = Queue::open_with_clock(dir.path().join("queue.db"), || 10).unwrap();
        queue.admit("run", "submit", "digest", 1_000).unwrap();
        let attempt = queue.claim("run", "pool", "worker", 100).unwrap();
        queue
            .conn
            .execute("UPDATE job_run SET epoch=epoch+1 WHERE run_id='run'", [])
            .unwrap();
        let mismatched = Attempt {
            run_id: attempt.run_id.clone(),
            worker_id: attempt.worker_id.clone(),
            pool_id: attempt.pool_id.clone(),
            epoch: attempt.epoch + 1,
        };

        assert!(matches!(
            queue.publish(&mismatched, "fingerprint", "receipt", &[]),
            Err(QueueError::Fenced)
        ));
        assert_eq!(queue.history("run").unwrap()[0].state, "leased");
    }
}

#[cfg(test)]
mod tests {
    use super::{Queue, QueueError};

    /// The artifact-name rule mirrors `thegn_job_spec`'s `check_path`,
    /// including its control-character and byte limits.
    #[test]
    fn artifact_names_follow_the_guest_path_limits() {
        use super::valid_artifact_name;
        assert!(valid_artifact_name("out/report.txt"));
        assert!(valid_artifact_name("out/"));
        assert!(!valid_artifact_name("out/\u{7}bell"));
        assert!(!valid_artifact_name("out\nreport"));
        assert!(!valid_artifact_name("out/\u{9b}csi"));
        let component = "a".repeat(255);
        assert!(valid_artifact_name(&component));
        assert!(!valid_artifact_name(&"a".repeat(256)));
        assert!(!valid_artifact_name(&format!("dir/{}", "b".repeat(256))));
        let long = vec!["c".repeat(200); 6].join("/");
        assert!(long.len() > 1024);
        assert!(!valid_artifact_name(&long));
        let fits = vec!["c".repeat(200); 5].join("/");
        assert!(fits.len() <= 1024);
        assert!(valid_artifact_name(&fits));
    }
    use std::{
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
            mpsc,
        },
        time::Duration,
    };

    fn pause_on_sqlite_contention(queue: &mut Queue) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (contention_tx, contention_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        queue
            .conn
            .busy_handler(Some(move |attempt| {
                if attempt == 0 {
                    contention_tx.send(()).unwrap();
                    resume_rx.recv().unwrap();
                }
                true
            }))
            .unwrap();
        (contention_rx, resume_tx)
    }

    #[test]
    fn claim_reads_clock_after_sqlite_write_contention() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(10));
        let clock = now.clone();
        let mut setup =
            Queue::open_with_clock(&path, move || clock.load(Ordering::SeqCst)).unwrap();
        setup.admit("run", "submit", "digest", 30).unwrap();
        drop(setup);

        let clock = now.clone();
        let mut queue =
            Queue::open_with_clock(&path, move || clock.load(Ordering::SeqCst)).unwrap();
        let (contention_rx, resume_tx) = pause_on_sqlite_contention(&mut queue);
        let mut lock_connection = rusqlite::Connection::open(&path).unwrap();
        let lock = lock_connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let claim = std::thread::spawn(move || {
            let result = queue.claim("run", "pool", "worker", 100);
            (result, queue)
        });

        contention_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        now.store(30, Ordering::SeqCst);
        lock.commit().unwrap();
        resume_tx.send(()).unwrap();
        let (result, queue) = claim.join().unwrap();

        assert!(matches!(
            result,
            Err(QueueError::Lease(thegn_lease::Error::InvalidClaim))
        ));
        assert!(queue.history("run").unwrap().is_empty());
    }

    #[test]
    fn publish_reads_clock_after_sqlite_write_contention() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.db");
        let now = Arc::new(AtomicU64::new(10));
        let clock = now.clone();
        let mut setup =
            Queue::open_with_clock(&path, move || clock.load(Ordering::SeqCst)).unwrap();
        setup.admit("run", "submit", "digest", 1_000).unwrap();
        let attempt = setup.claim("run", "pool", "worker", 20).unwrap();
        drop(setup);

        let clock = now.clone();
        let mut queue =
            Queue::open_with_clock(&path, move || clock.load(Ordering::SeqCst)).unwrap();
        let (contention_rx, resume_tx) = pause_on_sqlite_contention(&mut queue);
        let mut lock_connection = rusqlite::Connection::open(&path).unwrap();
        let lock = lock_connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let publish = std::thread::spawn(move || {
            let result = queue.publish(&attempt, "fp", "receipt", &[]);
            (result, queue)
        });

        contention_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        now.store(31, Ordering::SeqCst);
        lock.commit().unwrap();
        resume_tx.send(()).unwrap();
        let (result, queue) = publish.join().unwrap();

        assert!(matches!(result, Err(QueueError::Fenced)));
        assert_eq!(queue.history("run").unwrap()[0].state, "leased");
    }
}
