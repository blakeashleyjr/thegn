//! UsageStore state — the embedded-SQLite implementation of the [`UsageStore`]
//! seam. Sibling `impl` block (via the `conn()` accessor) so the pinned `db.rs`
//! only carries the schema DDL, not these bodies.
//!
//! Every row here is regenerable: the provider is the source of truth and the
//! next poll refills it, so this table is always safe to drop.

use crate::db::Db;
use crate::store::{UsageSample, UsageStore};
use anyhow::Result;
use rusqlite::params;

impl UsageStore for Db {
    fn put_usage_samples(&self, samples: &[UsageSample]) -> Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        // One transaction per poll: eight accounts × four windows is 32 inserts,
        // and 32 separate WAL commits on the poll path is 32 fsyncs for data
        // that is a cache. Immediate so the first read-then-write cannot lose
        // the upgrade race, and composable inside an outer transaction.
        self.transaction_immediate(|db| {
            let conn = db.conn();
            // A steady run keeps its first AND last sample: the forecast's
            // burn-rate slope must see when the plateau ended, not spread the
            // next change over the whole steady period. So when the two newest
            // rows already equal the new value, slide the newest row's
            // `sampled_at` forward instead of inserting a third copy.
            let mut newest = conn.prepare(
                "SELECT rowid, used_percent, resets_at, sampled_at FROM usage_samples \
                 WHERE account_key=?1 AND window=?2 \
                 ORDER BY sampled_at DESC, rowid DESC LIMIT 2",
            )?;
            let mut insert = conn.prepare(
                "INSERT INTO usage_samples \
                 (account_key, window, used_percent, resets_at, sampled_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            let mut slide =
                conn.prepare("UPDATE usage_samples SET sampled_at=?1 WHERE rowid=?2")?;
            for s in samples {
                let used = f64::from(s.used_percent);
                let latest: Vec<(i64, f64, Option<i64>, i64)> = newest
                    .query_map(params![s.account_key, s.window], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                let same =
                    |row: &(i64, f64, Option<i64>, i64)| row.1 == used && row.2 == s.resets_at;
                match latest.as_slice() {
                    [last, prev] if same(last) && same(prev) => {
                        if s.sampled_at > last.3 {
                            slide.execute(params![s.sampled_at, last.0])?;
                        }
                    }
                    // A replayed sample (same value, not newer) adds nothing.
                    [last, ..] if same(last) && s.sampled_at <= last.3 => {}
                    _ => {
                        insert.execute(params![
                            s.account_key,
                            s.window,
                            used,
                            s.resets_at,
                            s.sampled_at,
                        ])?;
                    }
                }
            }
            Ok(())
        })
    }

    fn usage_history(
        &self,
        account_key: &str,
        window: &str,
        since: i64,
    ) -> Result<Vec<UsageSample>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT used_percent, resets_at, sampled_at FROM usage_samples \
             WHERE account_key=?1 AND window=?2 AND sampled_at>=?3 \
             ORDER BY sampled_at",
        )?;
        let rows = stmt.query_map(params![account_key, window, since], |r| {
            Ok(UsageSample {
                account_key: account_key.to_string(),
                window: window.to_string(),
                used_percent: r.get::<_, f64>(0)? as f32,
                resets_at: r.get::<_, Option<i64>>(1)?,
                sampled_at: r.get::<_, i64>(2)?,
            })
        })?;
        // A pure cache: a corrupt sample is logged and skipped so the rest of
        // the history still draws.
        let mut samples = Vec::new();
        for row in rows {
            match row {
                Ok(sample) => samples.push(sample),
                Err(error) => tracing::warn!(
                    target: "thegn::db",
                    account_key = account_key,
                    window = window,
                    error = %error,
                    "stored usage sample is unreadable; skipping it"
                ),
            }
        }
        Ok(samples)
    }

    fn prune_usage_samples(&self, before: i64) -> Result<usize> {
        let n = self.conn().execute(
            "DELETE FROM usage_samples WHERE sampled_at < ?1",
            params![before],
        )?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::UsageSample;

    fn sample(key: &str, window: &str, pct: f32, at: i64) -> UsageSample {
        UsageSample {
            account_key: key.into(),
            window: window.into(),
            used_percent: pct,
            resets_at: Some(at + 3600),
            sampled_at: at,
        }
    }

    #[test]
    fn samples_round_trip_scoped_and_ordered() {
        let db = Db::open_memory().unwrap();
        db.put_usage_samples(&[
            sample("a", "5h", 30.0, 300),
            sample("a", "5h", 10.0, 100),
            sample("a", "7d", 90.0, 200),
            sample("b", "5h", 50.0, 200),
        ])
        .unwrap();

        let hist = db.usage_history("a", "5h", 0).unwrap();
        // Scoped to the account AND the window, oldest first — the sparkline
        // draws left-to-right in time.
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0].used_percent, 10.0);
        assert_eq!(hist[1].used_percent, 30.0);
        assert_eq!(hist[0].resets_at, Some(100 + 3600));

        // `since` clips the window.
        assert_eq!(db.usage_history("a", "5h", 200).unwrap().len(), 1);
        // An unknown account/window is empty, not an error.
        assert!(db.usage_history("nope", "5h", 0).unwrap().is_empty());
        assert!(db.usage_history("a", "nope", 0).unwrap().is_empty());
    }

    #[test]
    fn empty_batch_is_a_no_op() {
        let db = Db::open_memory().unwrap();
        db.put_usage_samples(&[]).unwrap();
        assert!(db.usage_history("a", "5h", 0).unwrap().is_empty());
    }

    #[test]
    fn prune_drops_only_what_is_older_than_the_cutoff() {
        let db = Db::open_memory().unwrap();
        db.put_usage_samples(&[
            sample("a", "5h", 1.0, 100),
            sample("a", "5h", 2.0, 200),
            sample("a", "5h", 3.0, 300),
        ])
        .unwrap();
        assert_eq!(db.prune_usage_samples(250).unwrap(), 2);
        let left = db.usage_history("a", "5h", 0).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].used_percent, 3.0);
        // Pruning again removes nothing rather than erroring.
        assert_eq!(db.prune_usage_samples(250).unwrap(), 0);
    }

    fn rows(db: &Db) -> Vec<(f64, i64)> {
        let conn = db.conn();
        let mut stmt = conn
            .prepare("SELECT used_percent, sampled_at FROM usage_samples ORDER BY sampled_at")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn steady(pct: f32, at: i64) -> UsageSample {
        UsageSample {
            resets_at: Some(10_000),
            ..sample("account-a", "5h", pct, at)
        }
    }

    // Behaviour deliberately changed by THE-3359: a repeated identical sample
    // now records the run's end (second row) instead of being dropped, and a
    // third identical sample slides that end row forward rather than adding one.
    #[test]
    fn repeated_identical_sample_keeps_first_and_last_of_the_run() {
        let db = Db::open_memory().unwrap();
        for at in [300, 600, 900, 1200] {
            db.put_usage_samples(&[steady(30.0, at)]).unwrap();
        }
        assert_eq!(rows(&db), vec![(30.0, 300), (30.0, 1200)]);

        // Replaying an older identical sample adds nothing.
        db.put_usage_samples(&[steady(30.0, 900)]).unwrap();
        assert_eq!(rows(&db), vec![(30.0, 300), (30.0, 1200)]);

        // A changed reset time is a new observation, not part of the run.
        let changed_reset = UsageSample {
            resets_at: Some(10_001),
            ..steady(30.0, 1500)
        };
        db.put_usage_samples(std::slice::from_ref(&changed_reset))
            .unwrap();
        assert_eq!(rows(&db).len(), 3);
    }

    /// THE-3359: after a steady run and a change, the history must show when
    /// the plateau ended so the burn-rate slope covers only the real climb.
    #[test]
    fn steady_run_then_change_keeps_the_plateau_end_for_the_slope() {
        let db = Db::open_memory().unwrap();
        for at in (0..=10).map(|h| h * 3600) {
            db.put_usage_samples(&[steady(40.0, at)]).unwrap();
        }
        db.put_usage_samples(&[steady(60.0, 11 * 3600)]).unwrap();
        let hist = db.usage_history("account-a", "5h", 0).unwrap();
        let points: Vec<(i64, f32)> = hist
            .iter()
            .map(|h| (h.sampled_at, h.used_percent))
            .collect();
        assert_eq!(
            points,
            vec![(0, 40.0), (10 * 3600, 40.0), (11 * 3600, 60.0)],
            "the last steady sample bounds the climb to the final hour"
        );
    }

    /// Regression (THE-3482): an undecodable sample was dropped with no log.
    #[test]
    fn usage_history_logs_and_skips_an_undecodable_sample() {
        #[derive(Clone)]
        struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let db = Db::open_memory().unwrap();
        db.put_usage_samples(&[sample("a", "5h", 10.0, 100), sample("a", "5h", 30.0, 300)])
            .unwrap();
        db.conn()
            .execute(
                "UPDATE usage_samples SET used_percent=X'FF00' WHERE sampled_at=300",
                [],
            )
            .unwrap();

        let capture = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .without_time()
            .with_ansi(false)
            .with_writer(move || Capture(writer.clone()))
            .finish();
        let hist = tracing::subscriber::with_default(subscriber, || {
            db.usage_history("a", "5h", 0).unwrap()
        });
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].sampled_at, 100);
        let log = String::from_utf8(capture.lock().unwrap().clone()).unwrap();
        assert!(log.contains("usage sample is unreadable"), "{log}");
    }

    #[test]
    fn put_usage_samples_joins_an_open_transaction() {
        let db = Db::open_memory().unwrap();
        db.transaction_immediate(|db| {
            db.put_usage_samples(&[sample("a", "5h", 10.0, 100)])?;
            db.put_usage_samples(&[sample("a", "5h", 20.0, 200)])?;
            Ok(())
        })
        .unwrap();
        let hist = db.usage_history("a", "5h", 0).unwrap();
        assert_eq!(hist.len(), 2);
        assert!(db.conn().is_autocommit());
    }

    #[test]
    fn put_usage_samples_waits_for_the_write_lock() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.sqlite");
        let lock_owner = Db::open_at(&path).unwrap();
        let mut waiter = Db::open_at(&path).unwrap();
        lock_owner.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
        lock_owner
            .conn()
            .execute(
                "INSERT INTO ui_state(scope,key,value) VALUES('panel','unrelated','1')",
                [],
            )
            .unwrap();
        static BUSY_SEEN: AtomicBool = AtomicBool::new(false);
        BUSY_SEEN.store(false, Ordering::Release);
        fn note_busy(_: i32) -> bool {
            BUSY_SEEN.store(true, Ordering::Release);
            true
        }
        waiter.conn_mut().busy_handler(Some(note_busy)).unwrap();
        let written =
            std::thread::spawn(move || waiter.put_usage_samples(&[sample("a", "5h", 10.0, 100)]));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !BUSY_SEEN.load(Ordering::Acquire)
            && !written.is_finished()
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        lock_owner.conn().execute_batch("COMMIT").unwrap();
        written.join().unwrap().unwrap();
        assert!(BUSY_SEEN.load(Ordering::Acquire));
        assert_eq!(rows(&lock_owner), vec![(10.0, 100)]);
    }
}
