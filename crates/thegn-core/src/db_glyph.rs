//! Sidebar-glyph warm-start cache.
//!
//! Persists each worktree's last-known git glyph row (dirty / ahead / behind /
//! branch / repo-root, serialized) so a fresh launch paints last session's
//! sidebar instantly instead of blank-then-scan — stale-while-revalidate: the
//! next hydration refreshes it. Best-effort (git is the source of truth); a miss
//! just re-scans. Kept out of the pinned `db.rs` schema via a lazy
//! `CREATE TABLE IF NOT EXISTS` so the cache can be added without touching the
//! central DDL.

use anyhow::Result;
use rusqlite::params;

use crate::db::Db;
use crate::util;

fn is_missing_glyph_table(error: &rusqlite::Error) -> bool {
    error.to_string().contains("no such table: glyph_cache")
}

impl Db {
    fn ensure_glyph_cache_table(&self) -> Result<()> {
        self.conn().execute_batch(
            "CREATE TABLE IF NOT EXISTS glyph_cache (
                 worktree   TEXT PRIMARY KEY,
                 row_json   TEXT NOT NULL,
                 fetched_at INTEGER NOT NULL
             )",
        )?;
        Ok(())
    }

    /// Upsert a worktree's serialized glyph row.
    pub fn put_glyph_cache(&self, worktree: &str, row_json: &str) -> Result<()> {
        const SQL: &str = r#"INSERT INTO glyph_cache(worktree,row_json,fetched_at)
               VALUES(?1,?2,?3)
               ON CONFLICT(worktree) DO UPDATE SET row_json=?2, fetched_at=?3
               WHERE glyph_cache.row_json IS NOT excluded.row_json"#;
        let now = util::now();
        let conn = self.conn();
        let upsert = |now: i64| {
            conn.prepare_cached(SQL).and_then(|mut statement| {
                statement
                    .execute(params![worktree, row_json, now])
                    .map(|_| ())
            })
        };
        match upsert(now) {
            Ok(()) => Ok(()),
            Err(error) if is_missing_glyph_table(&error) => {
                self.ensure_glyph_cache_table()?;
                upsert(now)?;
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Every cached `(worktree, row_json)` — the launch warm-start seed. Empty on
    /// a first-ever run (no table yet) or any read error.
    pub fn all_glyph_cache(&self) -> Vec<(String, String)> {
        let Ok(mut stmt) = self
            .conn()
            .prepare("SELECT worktree, row_json FROM glyph_cache")
        else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        else {
            return Vec::new();
        };
        rows.filter_map(std::result::Result::ok).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_then_load_roundtrips_and_upserts() {
        let db = Db::open_memory().unwrap();
        assert!(db.all_glyph_cache().is_empty());
        db.put_glyph_cache("/wt/a", "[true,1,0,\"main\",\"/repo\"]")
            .unwrap();
        db.put_glyph_cache("/wt/b", "[false,0,0,null,\"/repo\"]")
            .unwrap();
        let all: std::collections::HashMap<_, _> = db.all_glyph_cache().into_iter().collect();
        assert_eq!(all.len(), 2);
        assert_eq!(all["/wt/a"], "[true,1,0,\"main\",\"/repo\"]");
        // Upsert replaces the row, not appends.
        db.put_glyph_cache("/wt/a", "[false,0,0,null,\"/repo\"]")
            .unwrap();
        let all: std::collections::HashMap<_, _> = db.all_glyph_cache().into_iter().collect();
        assert_eq!(all.len(), 2);
        assert_eq!(all["/wt/a"], "[false,0,0,null,\"/repo\"]");
    }

    #[test]
    fn reading_the_cache_does_not_create_the_table() {
        let db = Db::open_memory().unwrap();
        assert!(db.all_glyph_cache().is_empty());
        let tables: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type='table' AND name='glyph_cache'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
    }

    #[test]
    fn existing_cache_reads_and_writes_do_not_create_the_table_again() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let mut db = Db::open_memory().unwrap();
        let first_row = "[true,1,0,\"main\",\"/repo\"]";
        let second_row = "[false,0,0,null,\"/repo\"]";
        db.put_glyph_cache("/wt/a", first_row).unwrap();
        let authorizer = |ctx: AuthContext<'_>| match ctx.action {
            AuthAction::CreateTable {
                table_name: "glyph_cache",
            } => Authorization::Deny,
            _ => Authorization::Allow,
        };
        db.conn_mut().authorizer(Some(authorizer)).unwrap();

        assert_eq!(
            db.all_glyph_cache(),
            vec![("/wt/a".to_string(), first_row.to_string())]
        );
        db.put_glyph_cache("/wt/a", second_row).unwrap();
        assert_eq!(
            db.all_glyph_cache(),
            vec![("/wt/a".to_string(), second_row.to_string())]
        );
    }

    #[test]
    fn put_unchanged_row_does_not_write_to_the_database() {
        let db = Db::open_memory().unwrap();
        db.put_glyph_cache("/wt/a", "[true,1,0,\"main\",\"/repo\"]")
            .unwrap();
        let changes_before: i64 = db
            .conn()
            .query_row("SELECT total_changes()", [], |row| row.get(0))
            .unwrap();

        db.put_glyph_cache("/wt/a", "[true,1,0,\"main\",\"/repo\"]")
            .unwrap();

        let changes_after: i64 = db
            .conn()
            .query_row("SELECT total_changes()", [], |row| row.get(0))
            .unwrap();
        assert_eq!(changes_after, changes_before);
    }
}
