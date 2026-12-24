//! IntentStore state — the embedded-SQLite implementation of the
//! [`IntentStore`] seam. Sibling `impl` block (via the `conn()` accessor) so
//! the pinned `db.rs` only carries the schema DDL, not these bodies.

use crate::db::Db;
use crate::store::{IntentRow, IntentStore};
use crate::util;
use anyhow::Result;
use rusqlite::params;

impl IntentStore for Db {
    fn put_intent(&self, kind: &str, payload: &str) -> Result<i64> {
        self.conn().execute(
            "INSERT INTO intents(kind, payload, created_at) VALUES(?1, ?2, ?3)",
            params![kind, payload, util::now()],
        )?;
        Ok(self.conn().last_insert_rowid())
    }

    fn take_intents(&self, kind: &str) -> Result<Vec<IntentRow>> {
        take_intents_after_read(self, kind, || {})
    }
}

fn take_intents_after_read(
    db: &Db,
    kind: &str,
    after_read: impl FnOnce(),
) -> Result<Vec<IntentRow>> {
    // Claim-and-delete in one write transaction so two consumers can't both
    // apply the same intent. Undecodable rows (e.g. written by a different
    // binary) are isolated with a payload-free diagnostic and left in place;
    // SQL and transaction failures still reach the caller.
    db.transaction_immediate(|db| {
        let conn = db.conn();
        let ids: Vec<i64> = {
            let mut stmt = conn.prepare(
                "SELECT id FROM intents
                 WHERE kind = ?1 ORDER BY id ASC",
            )?;
            let mapped = stmt.query_map(params![kind], |r| r.get::<_, i64>(0))?;
            mapped.collect::<rusqlite::Result<_>>()?
        };
        after_read();

        let mut rows = Vec::with_capacity(ids.len());
        let mut delete = conn.prepare("DELETE FROM intents WHERE id = ?1")?;
        for id in ids {
            let row = conn.query_row(
                "SELECT id, kind, payload, created_at FROM intents WHERE id = ?1",
                params![id],
                |r| {
                    Ok(IntentRow {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        payload: r.get(2)?,
                        created_at: r.get(3)?,
                    })
                },
            );
            match row {
                Ok(row) => {
                    delete.execute(params![id])?;
                    rows.push(row);
                }
                Err(error) if is_row_decode_error(&error) => {
                    tracing::warn!(target: "thegn::db", intent_id = id, kind,
                        "stored intent row is unreadable; leaving it in place");
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(rows)
    })
}

fn is_row_decode_error(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::IntegralValueOutOfRange(..)
            | rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::Utf8Error(..)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_take_roundtrip_fifo_and_empties() {
        let db = Db::open_memory().unwrap();
        db.put_intent("focus_workspace", r#"{"repo":"/a"}"#)
            .unwrap();
        db.put_intent("focus_workspace", r#"{"repo":"/b"}"#)
            .unwrap();
        let rows = db.take_intents("focus_workspace").unwrap();
        assert_eq!(rows.len(), 2);
        // FIFO by insertion order.
        assert_eq!(rows[0].payload, r#"{"repo":"/a"}"#);
        assert_eq!(rows[1].payload, r#"{"repo":"/b"}"#);
        assert!(rows[0].id < rows[1].id);
        assert!(rows.iter().all(|r| r.kind == "focus_workspace"));
        assert!(rows.iter().all(|r| r.created_at > 0));
        // Taking consumed everything.
        assert!(db.take_intents("focus_workspace").unwrap().is_empty());
    }

    #[test]
    fn take_delivers_healthy_rows_around_and_keeps_an_undecodable_intent() {
        let db = Db::open_memory().unwrap();
        db.put_intent("focus_workspace", r#"{"repo":"/a"}"#)
            .unwrap();
        // A BLOB payload cannot decode as text. The bad row is reported by id
        // only, while valid rows on both sides are still delivered in FIFO order.
        db.conn()
            .execute(
                "INSERT INTO intents(kind, payload, created_at) VALUES('focus_workspace', x'ff00', 1)",
                [],
            )
            .unwrap();
        db.put_intent("focus_workspace", r#"{"repo":"/c"}"#)
            .unwrap();
        let delivered = db.take_intents("focus_workspace").unwrap();
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered[0].payload, r#"{"repo":"/a"}"#);
        assert_eq!(delivered[1].payload, r#"{"repo":"/c"}"#);
        assert!(delivered[0].id < delivered[1].id);
        let left: i64 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM intents WHERE kind='focus_workspace'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 1, "the undecodable intent is isolated, not deleted");
        assert!(db.conn().is_autocommit());
        assert!(db.take_intents("focus_workspace").unwrap().is_empty());
    }

    #[test]
    fn take_avoids_wal_read_to_write_upgrade_under_contention() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("intents.db");
        let db = Db::open_at(&path).unwrap();
        let writer = Db::open_at(&path).unwrap();
        db.put_intent("focus_workspace", "first").unwrap();
        writer.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
        writer.put_intent("focus_workspace", "committed").unwrap();

        let (read_tx, read_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let take = std::thread::spawn(move || {
            let result = take_intents_after_read(&db, "focus_workspace", || {
                read_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            });
            (result, db)
        });
        // Commit soon, whether the transaction begins before or after this
        // release. The bounded wait turns a stuck test into a clear failure.
        let (commit_now_tx, commit_now_rx) = mpsc::channel();
        let (commit_tx, commit_rx) = mpsc::channel();
        let commit = std::thread::spawn(move || {
            // Much longer than the coordinator waits below: with equal waits
            // the writer could stop listening before the coordinator sends.
            match commit_now_rx.recv_timeout(Duration::from_secs(30)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("take contention coordinator stopped before commit")
                }
            }
            writer.conn().execute_batch("COMMIT").unwrap();
            commit_tx.send(()).unwrap();
        });
        match read_rx.recv_timeout(Duration::from_secs(1)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {
                commit_now_tx.send(()).unwrap();
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("take exited before the contention writer committed")
            }
        }
        commit_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        release_tx.send(()).unwrap();
        commit.join().unwrap();
        let (result, db) = take.join().unwrap();
        let rows = result.unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.payload.as_str())
                .collect::<Vec<_>>(),
            ["first", "committed"]
        );
        assert!(db.take_intents("focus_workspace").unwrap().is_empty());
    }

    #[test]
    fn take_is_kind_isolated() {
        let db = Db::open_memory().unwrap();
        db.put_intent("focus_workspace", r#"{"repo":"/a"}"#)
            .unwrap();
        db.put_intent("other_kind", "{}").unwrap();
        assert_eq!(db.take_intents("focus_workspace").unwrap().len(), 1);
        // The other kind is untouched by the take above.
        assert_eq!(db.take_intents("other_kind").unwrap().len(), 1);
    }

    /// Regression (THE-3482): an undecodable row was dropped from the result
    /// and then deleted by the kind-wide DELETE, so the intent was lost
    /// silently. Only the rows that were returned are deleted now.
    #[test]
    fn take_keeps_an_undecodable_row_instead_of_deleting_it() {
        let db = Db::open_memory().unwrap();
        db.put_intent("focus_workspace", r#"{"repo":"/a"}"#)
            .unwrap();
        let bad = db.put_intent("focus_workspace", "{}").unwrap();
        db.put_intent("focus_workspace", r#"{"repo":"/c"}"#)
            .unwrap();
        // A payload stored as a BLOB (e.g. by another binary) does not decode
        // as text.
        db.conn()
            .execute("UPDATE intents SET payload=X'FF00' WHERE id=?1", [bad])
            .unwrap();

        let rows = db.take_intents("focus_workspace").unwrap();
        let payloads: Vec<&str> = rows.iter().map(|r| r.payload.as_str()).collect();
        assert_eq!(payloads, [r#"{"repo":"/a"}"#, r#"{"repo":"/c"}"#]);

        let left: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM intents WHERE id=?1", [bad], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(left, 1, "the unreadable intent must not be deleted");
        assert!(db.take_intents("focus_workspace").unwrap().is_empty());
    }
}
