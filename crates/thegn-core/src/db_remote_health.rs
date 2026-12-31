//! Remote sandbox health state (schema v118): the sampler's latest and
//! previous probe reading per sandbox, and the bounded event journal
//! (OpenSpec `remote-sandbox-visibility`). Sibling `impl` block (via the
//! `conn()` accessor) so `db.rs` only carries the schema bump. The DB is a
//! cache: a lost row only costs one sample of restart-detection context.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use crate::db::Db;
use crate::remote_health::{HealthSample, HostLiveness};
use crate::store::WorkspaceStore;

/// `ui_state` scope of the per-host [`HostLiveness`] records.
const LIVENESS_SCOPE: &str = "ssh_host_liveness";

/// Journal rows kept per sandbox.
pub const EVENTS_PER_SANDBOX: i64 = 500;

/// Journal rows older than this are dropped (30 days).
pub const EVENT_MAX_AGE_MS: i64 = 30 * 24 * 3_600 * 1_000;

/// The stored reading of one sandbox: the latest sample and the one before.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteHealthRow {
    pub sampled_at_ms: i64,
    pub sample: Option<HealthSample>,
    pub prev_sample: Option<HealthSample>,
    /// The provider's state word at the time of the sample.
    pub provider_state: Option<String>,
}

/// One journal row (`kind` is `restart`, `oom_kill`, `lifetime`, …).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEventRow {
    pub id: i64,
    pub at_ms: i64,
    pub kind: String,
    /// Compact JSON detail.
    pub detail: String,
}

fn parse_sample(text: Option<String>) -> Option<HealthSample> {
    text.and_then(|t| serde_json::from_str(&t).ok())
}

impl Db {
    /// The stored reading for `key`, if any. An unparsable sample reads back
    /// as `None` (a schema drift costs one sample, never an error).
    pub fn remote_health(&self, key: &str) -> Result<Option<RemoteHealthRow>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT sampled_at_ms, sample, prev_sample, provider_state
                   FROM remote_health WHERE sandbox_key=?1",
                [key],
                |r| {
                    Ok(RemoteHealthRow {
                        sampled_at_ms: r.get(0)?,
                        sample: parse_sample(r.get(1)?),
                        prev_sample: parse_sample(r.get(2)?),
                        provider_state: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// Record a new sample for `key`; the stored latest becomes the previous.
    pub fn put_remote_health(
        &self,
        key: &str,
        now_ms: i64,
        sample: &HealthSample,
        provider_state: Option<&str>,
    ) -> Result<()> {
        let json = serde_json::to_string(sample)?;
        self.conn().execute(
            "INSERT INTO remote_health(sandbox_key, sampled_at_ms, sample, prev_sample, provider_state)
             VALUES(?1, ?2, ?3, NULL, ?4)
             ON CONFLICT(sandbox_key) DO UPDATE SET
               prev_sample=remote_health.sample,
               sample=excluded.sample,
               sampled_at_ms=excluded.sampled_at_ms,
               provider_state=excluded.provider_state",
            params![key, now_ms, json, provider_state],
        )?;
        Ok(())
    }

    /// Whether the SSH host `key` answers. Without a readable record, the time
    /// of its stored sample is when it was last seen.
    pub fn host_liveness(&self, key: &str) -> Result<HostLiveness> {
        if let Some(record) = self
            .get_ui_state(LIVENESS_SCOPE, key)?
            .and_then(|text| serde_json::from_str(&text).ok())
        {
            return Ok(record);
        }
        Ok(HostLiveness {
            last_seen_ms: self.remote_health(key)?.map(|row| row.sampled_at_ms),
            ..HostLiveness::default()
        })
    }

    /// Store the SSH host `key`'s liveness record.
    pub fn put_host_liveness(&self, key: &str, record: &HostLiveness) -> Result<()> {
        self.set_ui_state(LIVENESS_SCOPE, key, &serde_json::to_string(record)?)
    }

    /// Append a journal row, then trim `key`'s journal to
    /// [`EVENTS_PER_SANDBOX`] rows and drop every sandbox's rows older than
    /// [`EVENT_MAX_AGE_MS`]. The age trim is global so a destroyed or quiet
    /// sandbox, which never appends again, does not keep its rows forever.
    /// Joins a transaction the caller already holds.
    pub fn add_remote_event(&self, key: &str, at_ms: i64, kind: &str, detail: &str) -> Result<()> {
        let cutoff = at_ms.saturating_sub(EVENT_MAX_AGE_MS);
        self.transaction(|db| {
            db.conn().execute(
                "INSERT INTO remote_events(sandbox_key, at_ms, kind, detail) VALUES(?1,?2,?3,?4)",
                params![key, at_ms, kind, detail],
            )?;
            db.conn().execute(
                "DELETE FROM remote_events WHERE sandbox_key=?1 AND (at_ms < ?2 OR id NOT IN (
                   SELECT id FROM remote_events WHERE sandbox_key=?1 ORDER BY id DESC LIMIT ?3))",
                params![key, cutoff, EVENTS_PER_SANDBOX],
            )?;
            db.conn().execute(
                "DELETE FROM remote_events WHERE at_ms < ?1",
                params![cutoff],
            )?;
            Ok(())
        })
    }

    /// The newest `limit` journal rows for `key`, newest first, no older
    /// than [`EVENT_MAX_AGE_MS`] before `now_ms`. Trimming only runs when some
    /// sandbox appends, so stale rows are filtered here rather than relied on
    /// to be gone.
    pub fn remote_events(
        &self,
        key: &str,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<RemoteEventRow>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, at_ms, kind, detail FROM remote_events
              WHERE sandbox_key=?1 AND at_ms >= ?2 ORDER BY id DESC LIMIT ?3",
        )?;
        let cutoff = now_ms.saturating_sub(EVENT_MAX_AGE_MS);
        let rows = stmt
            .query_map(params![key, cutoff, limit as i64], |r| {
                Ok(RemoteEventRow {
                    id: r.get(0)?,
                    at_ms: r.get(1)?,
                    kind: r.get(2)?,
                    detail: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(boot: &str) -> HealthSample {
        HealthSample {
            boot_id: Some(boot.into()),
            ..HealthSample::default()
        }
    }

    #[test]
    fn a_new_sample_pushes_the_latest_to_previous() {
        let db = Db::open_memory().unwrap();
        assert_eq!(db.remote_health("e/s").unwrap(), None);
        db.put_remote_health("e/s", 10, &sample("a"), Some("running"))
            .unwrap();
        let first = db.remote_health("e/s").unwrap().unwrap();
        assert_eq!(first.sample, Some(sample("a")));
        assert_eq!(first.prev_sample, None);
        db.put_remote_health("e/s", 20, &sample("b"), None).unwrap();
        let second = db.remote_health("e/s").unwrap().unwrap();
        assert_eq!(second.sampled_at_ms, 20);
        assert_eq!(second.sample, Some(sample("b")));
        assert_eq!(second.prev_sample, Some(sample("a")));
        assert_eq!(second.provider_state, None);
        assert_eq!(db.remote_health("other").unwrap(), None);
    }

    #[test]
    fn host_liveness_round_trips_and_starts_from_the_stored_sample() {
        let db = Db::open_memory().unwrap();
        assert_eq!(db.host_liveness("h").unwrap(), HostLiveness::default());
        db.put_remote_health("h", 10, &sample("a"), None).unwrap();
        let mut host = db.host_liveness("h").unwrap();
        assert_eq!(host.last_seen_ms, Some(10));
        host.record_failure("timed out", 20);
        db.put_host_liveness("h", &host).unwrap();
        assert_eq!(db.host_liveness("h").unwrap(), host);
    }

    #[test]
    fn health_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let expected = sample("boot-a");
        let previous = sample("boot-previous");

        {
            let db = Db::open_at(&path).unwrap();
            db.put_remote_health("sx/s1", 1200, &previous, Some("running"))
                .unwrap();
            db.put_remote_health("sx/s1", 1234, &expected, Some("running"))
                .unwrap();
        }

        let db = Db::open_at(&path).unwrap();
        let row = db.remote_health("sx/s1").unwrap().unwrap();
        assert_eq!(row.sampled_at_ms, 1234);
        assert_eq!(row.sample, Some(expected));
        assert_eq!(row.prev_sample, Some(previous));
        assert_eq!(row.provider_state.as_deref(), Some("running"));
    }

    #[test]
    fn the_journal_is_bounded_per_sandbox_and_by_age() {
        let db = Db::open_memory().unwrap();
        let now = 10 * EVENT_MAX_AGE_MS;
        db.add_remote_event("e/old", now - EVENT_MAX_AGE_MS - 1, "restart", "{}")
            .unwrap();
        db.add_remote_event("e/old", now, "oom_kill", "{}").unwrap();
        let stored: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM remote_events WHERE sandbox_key=?1 AND at_ms < ?2",
                params!["e/old", now - EVENT_MAX_AGE_MS],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, 0, "append physically deletes stale rows");
        let kept = db.remote_events("e/old", now, 10).unwrap();
        assert_eq!(kept.len(), 1, "the 30-day-old row is trimmed");
        assert_eq!(kept[0].kind, "oom_kill");

        for i in 0..(EVENTS_PER_SANDBOX + 5) {
            db.add_remote_event("e/busy", now + i, "restart", &format!("{{\"n\":{i}}}"))
                .unwrap();
        }
        db.add_remote_event("e/quiet", now, "restart", "{}")
            .unwrap();
        let busy = db.remote_events("e/busy", now, 10_000).unwrap();
        assert_eq!(busy.len() as i64, EVENTS_PER_SANDBOX);
        assert_eq!(
            busy[0].detail,
            format!("{{\"n\":{}}}", EVENTS_PER_SANDBOX + 4)
        );
        assert_eq!(db.remote_events("e/quiet", now, 10).unwrap().len(), 1);
    }

    #[test]
    fn appending_an_event_prunes_stale_rows_for_quiet_sandboxes_too() {
        let db = Db::open_memory().unwrap();
        let now = 10 * EVENT_MAX_AGE_MS;
        db.add_remote_event("e/quiet", now - EVENT_MAX_AGE_MS - 1, "restart", "{}")
            .unwrap();
        db.add_remote_event("e/other", now, "oom_kill", "{}")
            .unwrap();
        let stored: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM remote_events WHERE sandbox_key=?1",
                params!["e/quiet"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, 0, "a quiet key's stale row is physically pruned");
    }

    #[test]
    fn an_append_drops_a_silent_sandboxs_expired_rows() {
        // A destroyed sandbox never appends again, so a per-key trim alone
        // would keep its rows forever; the spec bounds the journal to 30 days.
        let db = Db::open_memory().unwrap();
        let then = 10 * EVENT_MAX_AGE_MS;
        db.add_remote_event("e/gone", then, "restart", "{}")
            .unwrap();
        db.add_remote_event("e/gone", then + 1, "oom_kill", "{}")
            .unwrap();
        db.add_remote_event("e/live", then + EVENT_MAX_AGE_MS + 1, "restart", "{}")
            .unwrap();
        let raw = |key: &str| -> i64 {
            db.conn()
                .query_row(
                    "SELECT COUNT(*) FROM remote_events WHERE sandbox_key=?1",
                    [key],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(raw("e/gone"), 1, "only the row inside the window remains");
        assert_eq!(raw("e/live"), 1);
    }

    #[test]
    fn an_upgraded_database_indexes_the_global_age_trim() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v146.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "DROP INDEX idx_remote_events_at_ms;
                     INSERT INTO remote_events(sandbox_key, at_ms, kind, detail)
                       VALUES('e/gone', 1, 'restart', '{}');
                     PRAGMA user_version=146;",
                )
                .unwrap();
        }
        let upgraded = Db::open_at(&path).unwrap();
        let version: i64 = upgraded
            .conn()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        let index_exists: bool = upgraded
            .conn()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index'
                                AND name='idx_remote_events_at_ms'
                                AND tbl_name='remote_events')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(index_exists, "v147 adds the age index to a v146 database");
        let plan = {
            let mut stmt = upgraded
                .conn()
                .prepare("EXPLAIN QUERY PLAN DELETE FROM remote_events WHERE at_ms < ?1")
                .unwrap();
            stmt.query_map([100_i64], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .join("\n")
        };
        assert!(
            plan.contains("USING INDEX idx_remote_events_at_ms"),
            "{plan}"
        );
        assert!(!plan.contains("SCAN remote_events"), "{plan}");
        upgraded
            .add_remote_event("e/live", EVENT_MAX_AGE_MS + 2, "restart", "{}")
            .unwrap();
        let remaining: i64 = upgraded
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM remote_events WHERE sandbox_key='e/gone'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn a_quiet_sandboxs_stale_events_are_not_read_back() {
        let db = Db::open_memory().unwrap();
        let then = 10 * EVENT_MAX_AGE_MS;
        db.add_remote_event("e/quiet", then, "restart", "{}")
            .unwrap();
        // No further appends for this sandbox, so nothing trims its row.
        assert_eq!(db.remote_events("e/quiet", then, 10).unwrap().len(), 1);
        assert_eq!(
            db.remote_events("e/quiet", then + EVENT_MAX_AGE_MS, 10)
                .unwrap()
                .len(),
            1,
            "exactly 30 days old is still inside the window"
        );
        assert!(
            db.remote_events("e/quiet", then + EVENT_MAX_AGE_MS + 1, 10)
                .unwrap()
                .is_empty(),
            "a row older than 30 days is not returned"
        );
    }
}
