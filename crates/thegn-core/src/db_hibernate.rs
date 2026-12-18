//! Hibernation state (schema v39): the embedded-SQLite implementation of the
//! [`HibernationStore`] seam over `worktree_hibernations`. Sibling `impl`
//! block (via the `conn()` accessor) so `db.rs` only carries the schema DDL.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use crate::db::Db;
use crate::store::{HibernationRow, HibernationStore, PaneHibernationRow};
use crate::util;

fn row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<HibernationRow> {
    Ok(HibernationRow {
        worktree_path: r.get(0)?,
        repo_path: r.get(1)?,
        env_name: r.get(2)?,
        sandbox_name: r.get(3)?,
        snapshot_id: r.get(4)?,
        head: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        state: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

fn pane_row_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<PaneHibernationRow> {
    Ok(PaneHibernationRow {
        worktree_path: r.get(0)?,
        repo_path: r.get(1)?,
        session_id: r.get(2)?,
        daemon_id: r.get(3)?,
        generation: r.get(4)?,
        state: r.get(5)?,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
    })
}

const COLS: &str =
    "worktree_path,repo_path,env_name,sandbox_name,snapshot_id,head,state,created_at,updated_at";

impl HibernationStore for Db {
    fn put_hibernation(&self, row: &HibernationRow) -> Result<()> {
        let now = util::now();
        let changed = self.conn().execute(
            "INSERT INTO worktree_hibernations
               (worktree_path,repo_path,env_name,sandbox_name,snapshot_id,head,state,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?8)
             ON CONFLICT(worktree_path) DO UPDATE SET
               repo_path=?2, env_name=?3, sandbox_name=?4, snapshot_id=?5,
               head=?6, state=?7, updated_at=?8, record_kind='snapshot',
               session_id=NULL, daemon_id=NULL, generation=NULL
             WHERE worktree_hibernations.record_kind='snapshot'",
            params![
                row.worktree_path,
                row.repo_path,
                row.env_name,
                row.sandbox_name,
                row.snapshot_id,
                row.head,
                row.state,
                now,
            ],
        )?;
        if changed == 0 {
            anyhow::bail!("worktree already has a live-pane suspension record");
        }
        Ok(())
    }

    fn begin_pane_hibernation(&self, row: &PaneHibernationRow) -> Result<bool> {
        if row.state != "suspending" {
            return Ok(false);
        }
        let now = util::now();
        let changed = self.conn().execute(
            "INSERT OR IGNORE INTO worktree_hibernations
               (worktree_path,repo_path,env_name,sandbox_name,snapshot_id,head,state,
                created_at,updated_at,record_kind,session_id,daemon_id,generation)
             VALUES(?1,?2,'','','','', 'suspending',?3,?3,'pane',?4,?5,?6)",
            params![
                row.worktree_path,
                row.repo_path,
                now,
                row.session_id,
                row.daemon_id,
                row.generation,
            ],
        )?;
        Ok(changed == 1)
    }

    fn complete_pane_hibernation(&self, row: &PaneHibernationRow) -> Result<bool> {
        if row.state != "suspending" {
            return Ok(false);
        }
        let changed = self.conn().execute(
            "UPDATE worktree_hibernations SET state='suspended', updated_at=?6
             WHERE worktree_path=?1 AND record_kind='pane' AND state='suspending'
               AND session_id=?2 AND daemon_id=?3 AND generation=?4 AND repo_path=?5",
            params![
                row.worktree_path,
                row.session_id,
                row.daemon_id,
                row.generation,
                row.repo_path,
                util::now(),
            ],
        )?;
        Ok(changed == 1)
    }

    fn pane_hibernation_for(&self, worktree_path: &str) -> Result<Option<PaneHibernationRow>> {
        let row = self
            .conn()
            .query_row(
                "SELECT worktree_path,repo_path,session_id,daemon_id,generation,state,created_at,updated_at
                 FROM worktree_hibernations WHERE worktree_path=?1 AND record_kind='pane'",
                params![worktree_path],
                pane_row_from,
            )
            .optional()?;
        Ok(row)
    }

    fn set_hibernation_state(
        &self,
        worktree_path: &str,
        state: &str,
        snapshot_id: Option<&str>,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE worktree_hibernations SET
               state=?2,
               snapshot_id=COALESCE(?3, snapshot_id),
               updated_at=?4
             WHERE worktree_path=?1 AND record_kind='snapshot'",
            params![worktree_path, state, snapshot_id, util::now()],
        )?;
        Ok(())
    }

    fn hibernation_for(&self, worktree_path: &str) -> Result<Option<HibernationRow>> {
        // No row is the only "not hibernated" answer. Any other failure (a
        // busy/locked DB, an undecodable row) is returned: treating it as a
        // miss would let a caller act on a hibernated worktree as if it were
        // live. Callers decide how to degrade.
        let row = self
            .conn()
            .query_row(
                &format!("SELECT {COLS} FROM worktree_hibernations WHERE worktree_path=?1 AND record_kind='snapshot'"),
                params![worktree_path],
                row_from,
            )
            .optional()?;
        Ok(row)
    }

    fn hibernations(&self) -> Result<Vec<HibernationRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLS} FROM worktree_hibernations WHERE record_kind='snapshot' ORDER BY updated_at DESC"
        ))?;
        let rows = stmt
            .query_map([], row_from)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn delete_hibernation(&self, worktree_path: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM worktree_hibernations WHERE worktree_path=?1 AND record_kind='snapshot'",
            params![worktree_path],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(wt: &str) -> HibernationRow {
        HibernationRow {
            worktree_path: wt.into(),
            repo_path: "/repo".into(),
            env_name: "hetzner".into(),
            sandbox_name: "tg-repo-wt".into(),
            snapshot_id: "00000000000000000009-abcd1234".into(),
            head: "abcd1234".into(),
            state: "capturing".into(),
            created_at: 0,
            updated_at: 0,
        }
    }

    fn pane_row(wt: &str) -> PaneHibernationRow {
        PaneHibernationRow {
            worktree_path: wt.into(),
            repo_path: "/repo".into(),
            session_id: "session-17".into(),
            daemon_id: "daemon-4".into(),
            generation: 23,
            state: "suspending".into(),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn hibernation_row_fsm_roundtrip() {
        let db = Db::open_memory().unwrap();
        assert!(db.hibernation_for("/wt").unwrap().is_none());

        // capturing → hibernated → restoring → deleted (the happy path).
        db.put_hibernation(&row("/wt")).unwrap();
        let got = db.hibernation_for("/wt").unwrap().unwrap();
        assert_eq!(got.state, "capturing");
        assert_eq!(got.sandbox_name, "tg-repo-wt");

        db.set_hibernation_state("/wt", "hibernated", None).unwrap();
        let got = db.hibernation_for("/wt").unwrap().unwrap();
        assert_eq!(got.state, "hibernated");
        // snapshot_id untouched when None is passed.
        assert_eq!(got.snapshot_id, "00000000000000000009-abcd1234");

        db.set_hibernation_state("/wt", "restoring", Some("00000000000000000011-ffff0000"))
            .unwrap();
        let got = db.hibernation_for("/wt").unwrap().unwrap();
        assert_eq!(got.state, "restoring");
        assert_eq!(got.snapshot_id, "00000000000000000011-ffff0000");

        db.delete_hibernation("/wt").unwrap();
        assert!(db.hibernation_for("/wt").unwrap().is_none());
        // Idempotent delete.
        db.delete_hibernation("/wt").unwrap();
    }

    #[test]
    fn hibernation_for_surfaces_an_unreadable_record() {
        let db = Db::open_memory().unwrap();
        db.put_hibernation(&row("/wt")).unwrap();
        // A row whose timestamps cannot decode is a read failure, not a miss.
        db.conn()
            .execute(
                "UPDATE worktree_hibernations SET created_at='not-a-time' WHERE worktree_path='/wt'",
                [],
            )
            .unwrap();
        assert!(db.hibernation_for("/wt").is_err());
        assert!(db.hibernation_for("/absent").unwrap().is_none());
    }

    #[test]
    fn put_replaces_and_list_orders_by_recency() {
        let db = Db::open_memory().unwrap();
        db.put_hibernation(&row("/a")).unwrap();
        db.put_hibernation(&row("/b")).unwrap();
        // Re-put of /a bumps updated_at (and may re-point the snapshot).
        let mut a2 = row("/a");
        a2.snapshot_id = "00000000000000000020-beef0000".into();
        db.put_hibernation(&a2).unwrap();
        let all = db.hibernations().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(
            db.hibernation_for("/a").unwrap().unwrap().snapshot_id,
            "00000000000000000020-beef0000"
        );
    }

    #[test]
    fn pane_hibernation_roundtrips_and_provider_reads_ignore_it() {
        let db = Db::open_memory().unwrap();
        let intent = pane_row("/wt");
        assert!(db.begin_pane_hibernation(&intent).unwrap());

        let stored = db.pane_hibernation_for("/wt").unwrap().unwrap();
        assert_eq!(stored.worktree_path, intent.worktree_path);
        assert_eq!(stored.repo_path, intent.repo_path);
        assert_eq!(stored.session_id, intent.session_id);
        assert_eq!(stored.daemon_id, intent.daemon_id);
        assert_eq!(stored.generation, intent.generation);
        assert_eq!(stored.state, "suspending");

        assert!(db.hibernation_for("/wt").unwrap().is_none());
        assert!(db.hibernations().unwrap().is_empty());
    }

    #[test]
    fn pane_hibernation_completion_rejects_stale_identity() {
        let db = Db::open_memory().unwrap();
        let intent = pane_row("/wt");
        assert!(db.begin_pane_hibernation(&intent).unwrap());

        let mut stale = intent.clone();
        stale.session_id = "replacement-session".into();
        assert!(!db.complete_pane_hibernation(&stale).unwrap());
        assert_eq!(
            db.pane_hibernation_for("/wt").unwrap().unwrap().state,
            "suspending"
        );

        assert!(db.complete_pane_hibernation(&intent).unwrap());
        assert!(!db.complete_pane_hibernation(&intent).unwrap());
        assert_eq!(
            db.pane_hibernation_for("/wt").unwrap().unwrap().state,
            "suspended"
        );
    }

    #[test]
    fn v139_migration_preserves_existing_provider_snapshot_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch(
                    "DROP TABLE worktree_hibernations;
                     CREATE TABLE worktree_hibernations (
                       worktree_path TEXT PRIMARY KEY,
                       repo_path TEXT NOT NULL,
                       env_name TEXT NOT NULL,
                       sandbox_name TEXT NOT NULL,
                       snapshot_id TEXT NOT NULL,
                       head TEXT,
                       state TEXT NOT NULL,
                       created_at INTEGER NOT NULL,
                       updated_at INTEGER NOT NULL
                     );
                     INSERT INTO worktree_hibernations VALUES
                       ('/legacy','/repo','hetzner','tg-repo-wt','snapshot-1','abcd','hibernated',1,2);
                     PRAGMA user_version=137;",
                )
                .unwrap();
        }

        let reopened = Db::open_at(&path).unwrap();
        let got = reopened.hibernation_for("/legacy").unwrap().unwrap();
        assert_eq!(got.snapshot_id, "snapshot-1");
        assert_eq!(got.state, "hibernated");
        assert_eq!(reopened.hibernations().unwrap(), vec![got]);
        assert_eq!(reopened.user_version().unwrap(), crate::db::SCHEMA_VERSION);
        assert!(reopened.pane_hibernation_for("/legacy").unwrap().is_none());
    }

    #[test]
    fn provider_delete_keeps_a_pane_record_at_the_same_path() {
        let db = Db::open_memory().unwrap();
        let intent = pane_row("/wt");
        assert!(db.begin_pane_hibernation(&intent).unwrap());

        db.delete_hibernation("/wt").unwrap();

        let stored = db.pane_hibernation_for("/wt").unwrap().unwrap();
        assert_eq!(stored.worktree_path, intent.worktree_path);
        assert_eq!(stored.repo_path, intent.repo_path);
        assert_eq!(stored.session_id, intent.session_id);
        assert_eq!(stored.daemon_id, intent.daemon_id);
        assert_eq!(stored.generation, intent.generation);
    }

    #[test]
    fn v139_reopen_rejects_a_missing_pane_identity_column() {
        let dir = tempfile::tempdir().unwrap();
        let valid_path = dir.path().join("valid.db");
        {
            let _db = Db::open_at(&valid_path).unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&valid_path).unwrap();
            conn.execute_batch(
                "DROP TABLE worktree_hibernations;
                 CREATE TABLE worktree_hibernations (
                   worktree_path TEXT PRIMARY KEY,
                   repo_path TEXT NOT NULL,
                   env_name TEXT NOT NULL,
                   sandbox_name TEXT NOT NULL,
                   snapshot_id TEXT NOT NULL,
                   head TEXT,
                   state TEXT NOT NULL,
                   created_at INTEGER NOT NULL,
                   updated_at INTEGER NOT NULL
                 );",
            )
            .unwrap();
        }
        let incomplete_path = dir.path().join("incomplete.db");
        std::fs::copy(&valid_path, &incomplete_path).unwrap();

        let error = Db::open_at(&incomplete_path).err().unwrap();
        assert!(format!("{error:#}")
            .contains("schema v139 worktree_hibernations is incomplete"));
    }

    /// Regression (THE-3482): a read failure other than "no row" was logged
    /// and returned as `Ok(None)`, so a hibernated worktree read as live.
    #[test]
    fn hibernation_for_returns_an_error_for_an_unreadable_row() {
        let db = Db::open_memory().unwrap();
        db.put_hibernation(&row("/wt")).unwrap();
        db.conn()
            .execute(
                "UPDATE worktree_hibernations SET state=X'FF00' WHERE worktree_path='/wt'",
                [],
            )
            .unwrap();
        assert!(db.hibernation_for("/wt").is_err());
        // A worktree with no row is still a plain miss.
        assert!(db.hibernation_for("/other").unwrap().is_none());
    }
}
