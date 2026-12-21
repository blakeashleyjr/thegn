//! Zone existence + membership (the embedded-SQLite [`ZoneStore`] impl): the
//! `zones` table and the nullable `workspaces.zone_id` (schema v33).
//!
//! Sibling `impl` block (via the `conn()` accessor) so the pinned `db.rs` only
//! carries the schema DDL, not these bodies. Membership is DB-tracked, never
//! path-inferred (a filesystem path may only *suggest* a zone in the UI).

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use crate::db::Db;
use crate::store::{ZoneDeleteOutcome, ZoneRow, ZoneStore};

/// SQL selecting a zone row + its member count, parameterised by a WHERE clause.
fn zone_select(where_clause: &str) -> String {
    format!(
        "SELECT z.zone_id, z.name, z.created_at,
                (SELECT COUNT(*) FROM workspaces w WHERE w.zone_id = z.zone_id)
           FROM zones z {where_clause}"
    )
}

fn row_to_zone(r: &rusqlite::Row) -> rusqlite::Result<ZoneRow> {
    Ok(ZoneRow {
        zone_id: r.get(0)?,
        name: r.get(1)?,
        created_at: r.get(2)?,
        member_count: r.get(3)?,
    })
}

/// Refuse zone names `zone assign` could never select: empty or whitespace-only
/// names and the spellings that mean unassign. Enforced here so every store
/// caller, not only the CLI, upholds the zone-name invariant.
fn validate_zone_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        anyhow::bail!("zone name must not be empty");
    }
    if name.eq_ignore_ascii_case("none") || name == "-" {
        anyhow::bail!("zone name {name:?} is reserved: `zone assign {name}` means unassign");
    }
    Ok(())
}

fn delete_zone_in_transaction(db: &Db, zone_id: i64, force: bool) -> Result<ZoneDeleteOutcome> {
    // Count → unassign → delete must be atomic: a concurrent process (a CLI
    // `thegn` subcommand shares this DB file with the live compositor by
    // design) that runs `assign_workspace_zone` between the count and the
    // DELETE would otherwise leave a workspace pointing at the deleted zone.
    // With rowid reuse (no AUTOINCREMENT) the next `create_zone` could then
    // recycle that id and silently absorb the orphan — a policy-boundary
    // error. The transaction closes that window; the unconditional unassign
    // also sweeps any orphan that raced in.
    let members: i64 = db.conn().query_row(
        "SELECT COUNT(*) FROM workspaces WHERE zone_id=?1",
        params![zone_id],
        |r| r.get(0),
    )?;
    if members > 0 && !force {
        return Ok(ZoneDeleteOutcome::RefusedNonEmpty(members));
    }
    db.conn().execute(
        "UPDATE workspaces SET zone_id=NULL WHERE zone_id=?1",
        params![zone_id],
    )?;
    db.conn()
        .execute("DELETE FROM zones WHERE zone_id=?1", params![zone_id])?;
    Ok(ZoneDeleteOutcome::Deleted)
}

impl ZoneStore for Db {
    fn create_zone(&self, name: &str, now: i64) -> Result<i64> {
        validate_zone_name(name)?;
        // `zones.zone_id` is INTEGER PRIMARY KEY *without* AUTOINCREMENT, so
        // SQLite may recycle a deleted zone's rowid. If a prior crash/race left a
        // workspace pointing at that now-freed id (a dangling `zone_id`), the new
        // zone would silently inherit it as a member — a zone-policy boundary the
        // user never chose. Do the insert + orphan-sweep atomically so the fresh
        // zone starts with exactly the members later assigned to it, never
        // recycled ones. (The DDL lives in `db_migrate`, so we defend here rather
        // than depend on an AUTOINCREMENT schema change.)
        self.transaction(|db| {
            db.conn().execute(
                "INSERT INTO zones(name, created_at) VALUES(?1, ?2)",
                params![name, now],
            )?;
            let id = db.conn().last_insert_rowid();
            db.conn().execute(
                "UPDATE workspaces SET zone_id=NULL WHERE zone_id=?1",
                params![id],
            )?;
            Ok(id)
        })
    }

    fn rename_zone(&self, zone_id: i64, new_name: &str) -> Result<()> {
        validate_zone_name(new_name)?;
        let changed = self.conn().execute(
            "UPDATE zones SET name=?2 WHERE zone_id=?1",
            params![zone_id, new_name],
        )?;
        // The id was resolved by name in a separate step; a concurrent delete
        // must surface as an error, not a reported-but-lost rename.
        if changed == 0 {
            anyhow::bail!("zone {zone_id} no longer exists");
        }
        Ok(())
    }

    fn rename_zone_by_name(&self, name: &str, new_name: &str) -> Result<()> {
        validate_zone_name(new_name)?;
        self.transaction_immediate(|db| {
            let changed = db.conn().execute(
                "UPDATE zones SET name=?2 WHERE name=?1",
                params![name, new_name],
            )?;
            if changed == 0 {
                anyhow::bail!("zone {name:?} no longer exists");
            }
            Ok(())
        })
    }

    fn delete_zone(&self, zone_id: i64, force: bool) -> Result<ZoneDeleteOutcome> {
        self.transaction_immediate(|db| delete_zone_in_transaction(db, zone_id, force))
    }

    fn delete_zone_by_name(&self, name: &str, force: bool) -> Result<ZoneDeleteOutcome> {
        self.transaction_immediate(|db| {
            let zone_id: Option<i64> = db
                .conn()
                .query_row(
                    "SELECT zone_id FROM zones WHERE name=?1",
                    params![name],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(zone_id) = zone_id else {
                anyhow::bail!("no zone named {name:?}");
            };
            delete_zone_in_transaction(db, zone_id, force)
        })
    }

    fn assign_workspace_zone_by_name(&self, repo_path: &str, zone_name: &str) -> Result<()> {
        self.transaction_immediate(|db| {
            let zone_id: Option<i64> = db
                .conn()
                .query_row(
                    "SELECT zone_id FROM zones WHERE name=?1",
                    params![zone_name],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(zone_id) = zone_id else {
                anyhow::bail!("zone {zone_name:?} no longer exists");
            };
            db.conn().execute(
                "UPDATE workspaces SET zone_id=?2 WHERE repo_path=?1",
                params![repo_path, zone_id],
            )?;
            Ok(())
        })
    }

    fn list_zones(&self) -> Result<Vec<ZoneRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&zone_select("ORDER BY z.name"))?;
        let rows = stmt
            .query_map([], row_to_zone)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn assign_workspace_zone(&self, repo_path: &str, zone: Option<i64>) -> Result<()> {
        // Callers resolve a zone name to an id in a separate step, so a
        // concurrent `delete_zone` can free the id first. Writing it anyway
        // would leave a dangling `zone_id` (the workspace silently renders
        // unzoned, and a later `create_zone` may recycle the id) while the
        // caller reports success. Check and write in one transaction.
        self.transaction_immediate(|db| {
            if let Some(zone_id) = zone {
                let exists: bool = db.conn().query_row(
                    "SELECT EXISTS(SELECT 1 FROM zones WHERE zone_id=?1)",
                    params![zone_id],
                    |r| r.get(0),
                )?;
                if !exists {
                    anyhow::bail!("zone {zone_id} no longer exists");
                }
            }
            db.conn().execute(
                "UPDATE workspaces SET zone_id=?2 WHERE repo_path=?1",
                params![repo_path, zone],
            )?;
            Ok(())
        })
    }

    fn zone_of_workspace(&self, repo_path: &str) -> Result<Option<ZoneRow>> {
        let conn = self.conn();
        let sql = zone_select("JOIN workspaces w ON w.zone_id = z.zone_id WHERE w.repo_path=?1");
        let row = conn
            .query_row(&sql, params![repo_path], row_to_zone)
            .optional()?;
        Ok(row)
    }

    fn workspace_zones(&self) -> Result<Vec<(String, String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT w.repo_path, z.name FROM workspaces w
               JOIN zones z ON z.zone_id = w.zone_id
              ORDER BY w.repo_path LIMIT 4096",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn zone_of_worktree(&self, worktree: &str) -> Result<Option<ZoneRow>> {
        // worktree → its repo_path → the workspace's zone. If the arg isn't a
        // known worktree, treat it as a repo path directly (home-tab panes).
        let repo_path: Option<String> = self
            .conn()
            .query_row(
                "SELECT repo_path FROM worktrees WHERE worktree=?1",
                params![worktree],
                |r| r.get(0),
            )
            .optional()?;
        let key = repo_path.unwrap_or_else(|| worktree.to_string());
        self.zone_of_workspace(&key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::WorkspaceStore;

    fn db() -> Db {
        Db::open_memory().expect("in-memory db")
    }

    fn add_ws(db: &Db, repo: &str) {
        db.put_workspace(repo, "ws", "repo").unwrap();
    }

    #[test]
    fn create_list_and_member_count() {
        let db = db();
        let a = db.create_zone("client-a", 10).unwrap();
        db.create_zone("client-b", 11).unwrap();
        add_ws(&db, "/repo1");
        db.assign_workspace_zone("/repo1", Some(a)).unwrap();
        let zones = db.list_zones().unwrap();
        assert_eq!(zones.len(), 2);
        // Ordered by name: client-a first.
        assert_eq!(zones[0].name, "client-a");
        assert_eq!(zones[0].member_count, 1);
        assert_eq!(zones[1].member_count, 0);
    }

    #[test]
    fn invalid_zone_names_are_refused() {
        let db = db();
        for name in ["", "   ", "none", "None", "NONE", "-"] {
            assert!(db.create_zone(name, 1).is_err(), "created zone {name:?}");
        }
        let zone = db.create_zone("keep", 1).unwrap();
        for name in ["", "  ", "none", "NONE", "-"] {
            assert!(
                db.rename_zone(zone, name).is_err(),
                "renamed zone to {name:?}"
            );
            assert!(
                db.rename_zone_by_name("keep", name).is_err(),
                "renamed zone by name to {name:?}"
            );
        }
        assert_eq!(db.list_zones().unwrap()[0].name, "keep");
    }

    #[test]
    fn duplicate_name_rejected() {
        let db = db();
        db.create_zone("dup", 1).unwrap();
        assert!(db.create_zone("dup", 2).is_err());
    }

    #[test]
    fn delete_refuses_nonempty_unless_forced() {
        let db = db();
        let z = db.create_zone("z", 1).unwrap();
        add_ws(&db, "/r");
        db.assign_workspace_zone("/r", Some(z)).unwrap();
        assert_eq!(
            db.delete_zone(z, false).unwrap(),
            ZoneDeleteOutcome::RefusedNonEmpty(1)
        );
        // Force unassigns then deletes.
        assert_eq!(db.delete_zone(z, true).unwrap(), ZoneDeleteOutcome::Deleted);
        assert!(db.zone_of_workspace("/r").unwrap().is_none());
        assert!(db.list_zones().unwrap().is_empty());
    }

    #[test]
    fn membership_lookup_by_workspace_and_worktree() {
        let db = db();
        let z = db.create_zone("z", 1).unwrap();
        add_ws(&db, "/repo");
        db.assign_workspace_zone("/repo", Some(z)).unwrap();
        // Register a worktree under that repo.
        db.put_worktree("t", "/repo", "/repo/wt", "main", None, None)
            .unwrap();
        assert_eq!(db.zone_of_workspace("/repo").unwrap().unwrap().name, "z");
        assert_eq!(db.zone_of_worktree("/repo/wt").unwrap().unwrap().name, "z");
        // Unknown worktree falls back to repo-path interpretation.
        assert_eq!(db.zone_of_worktree("/repo").unwrap().unwrap().name, "z");
        assert!(db.zone_of_worktree("/other").unwrap().is_none());
    }

    #[test]
    fn create_zone_sweeps_recycled_rowid_orphans() {
        // Reproduce the rowid-reuse aliasing: a workspace left pointing at a
        // zone_id that a later create_zone recycles must NOT silently become a
        // member of the new zone.
        let db = db();
        let a = db.create_zone("client-a", 1).unwrap();
        add_ws(&db, "/orphan");
        db.assign_workspace_zone("/orphan", Some(a)).unwrap();
        // Simulate the race: the zone row is deleted out from under the
        // assignment (as if a concurrent assign landed after delete_zone's count),
        // leaving `/orphan` dangling at the now-free id `a`.
        db.conn()
            .execute("DELETE FROM zones WHERE zone_id=?1", params![a])
            .unwrap();
        assert_eq!(
            db.zone_of_workspace("/orphan").unwrap().map(|z| z.name),
            None,
            "dangling id renders as unzoned"
        );
        // A new zone recycles the freed rowid (no AUTOINCREMENT). It must start
        // empty — the orphan is swept, not inherited.
        let b = db.create_zone("client-b", 2).unwrap();
        assert_eq!(b, a, "SQLite recycled the freed rowid (test precondition)");
        assert_eq!(
            db.list_zones()
                .unwrap()
                .into_iter()
                .find(|z| z.zone_id == b)
                .unwrap()
                .member_count,
            0,
            "recycled-id zone did not absorb the orphaned workspace"
        );
        assert!(
            db.zone_of_workspace("/orphan").unwrap().is_none(),
            "orphan stays unzoned after the recycled create"
        );
    }

    #[test]
    fn delete_zone_is_atomic_across_count_and_delete() {
        // Force-delete a non-empty zone: the members are unassigned AND the zone
        // row is gone as one unit (no partial state where the zone is deleted but
        // a member still points at it).
        let db = db();
        let z = db.create_zone("z", 1).unwrap();
        add_ws(&db, "/a");
        add_ws(&db, "/b");
        db.assign_workspace_zone("/a", Some(z)).unwrap();
        db.assign_workspace_zone("/b", Some(z)).unwrap();
        assert_eq!(db.delete_zone(z, true).unwrap(), ZoneDeleteOutcome::Deleted);
        assert!(db.list_zones().unwrap().is_empty());
        // No workspace still references the deleted zone.
        let dangling: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM workspaces WHERE zone_id=?1",
                params![z],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dangling, 0, "no dangling zone_id survives the delete");
    }

    #[test]
    fn assign_to_a_deleted_zone_is_refused_and_leaves_membership_unchanged() {
        let db = db();
        let keep = db.create_zone("keep", 1).unwrap();
        let gone = db.create_zone("gone", 2).unwrap();
        add_ws(&db, "/r");
        db.assign_workspace_zone("/r", Some(keep)).unwrap();
        // The id was resolved by name, then a concurrent `zone rm` freed it.
        assert_eq!(
            db.delete_zone(gone, false).unwrap(),
            ZoneDeleteOutcome::Deleted
        );
        let err = db.assign_workspace_zone("/r", Some(gone)).unwrap_err();
        assert!(err.to_string().contains("no longer exists"), "{err:#}");
        assert_eq!(db.zone_of_workspace("/r").unwrap().unwrap().name, "keep");
        let dangling: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM workspaces WHERE zone_id=?1",
                params![gone],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dangling, 0, "no dangling zone_id is written");
    }

    #[test]
    fn rename_of_a_deleted_zone_is_reported() {
        let db = db();
        let z = db.create_zone("old", 1).unwrap();
        db.rename_zone(z, "new").unwrap();
        assert_eq!(db.list_zones().unwrap()[0].name, "new");
        assert_eq!(
            db.delete_zone(z, false).unwrap(),
            ZoneDeleteOutcome::Deleted
        );
        let err = db.rename_zone(z, "newer").unwrap_err();
        assert!(err.to_string().contains("no longer exists"), "{err:#}");
    }

    #[test]
    fn name_based_zone_mutations_do_not_follow_reused_ids() {
        let db = db();
        let zone = db.create_zone("requested", 1).unwrap();
        add_ws(&db, "/r");
        assert_eq!(
            db.delete_zone(zone, false).unwrap(),
            ZoneDeleteOutcome::Deleted
        );
        let replacement = db.create_zone("replacement", 2).unwrap();
        assert_eq!(replacement, zone, "SQLite reuses the highest deleted rowid");

        let rename_error = db.rename_zone_by_name("requested", "renamed").unwrap_err();
        assert!(rename_error.to_string().contains("no longer exists"));
        let assign_error = db
            .assign_workspace_zone_by_name("/r", "requested")
            .unwrap_err();
        assert!(assign_error.to_string().contains("no longer exists"));
        let delete_error = db.delete_zone_by_name("requested", true).unwrap_err();
        assert!(delete_error.to_string().contains("no zone named"));
        assert_eq!(db.list_zones().unwrap()[0].name, "replacement");
        assert!(db.zone_of_workspace("/r").unwrap().is_none());
    }

    #[test]
    fn zone_removal_waits_for_competing_replacement_commit_before_name_lookup() {
        use std::sync::mpsc;

        let dir = std::env::temp_dir().join(format!(
            "tg-db-zone-removal-contention-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        let db = Db::open_at(&path).unwrap();
        let zone = db.create_zone("requested", 1).unwrap();

        let (staged_tx, staged_rx) = mpsc::channel();
        let (commit_tx, commit_rx) = mpsc::channel();
        let writer_path = path.clone();
        let writer = std::thread::spawn(move || {
            let writer_db = Db::open_at(&writer_path).unwrap();
            writer_db
                .transaction_immediate(|writer_db| {
                    writer_db
                        .conn()
                        .execute("DELETE FROM zones WHERE zone_id=?1", params![zone])?;
                    writer_db.conn().execute(
                        "INSERT INTO zones(name, created_at) VALUES(?1, ?2)",
                        params!["replacement", 2],
                    )?;
                    assert_eq!(writer_db.conn().last_insert_rowid(), zone);
                    staged_tx.send(()).unwrap();
                    commit_rx.recv().unwrap();
                    Ok(())
                })
                .unwrap();
        });
        staged_rx.recv().unwrap();

        // WAL readers still see the committed name while the writer's
        // deletion and replacement remain uncommitted.
        assert_eq!(db.list_zones().unwrap()[0].name, "requested");

        let (removing_tx, removing_rx) = mpsc::channel();
        let removal_path = path.clone();
        let removal = std::thread::spawn(move || {
            let removal_db = Db::open_at(&removal_path).unwrap();
            removing_tx.send(()).unwrap();
            removal_db.delete_zone_by_name("requested", true)
        });
        removing_rx.recv().unwrap();
        commit_tx.send(()).unwrap();

        let error = removal.join().unwrap().unwrap_err();
        assert!(error.to_string().contains("no zone named"), "{error:#}");
        writer.join().unwrap();
        let zones = db.list_zones().unwrap();
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].zone_id, zone);
        assert_eq!(zones[0].name, "replacement");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn assignment_waits_for_a_writer_on_another_connection() {
        use std::sync::mpsc;

        let dir =
            std::env::temp_dir().join(format!("tg-db-zone-contention-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        let db = Db::open_at(&path).unwrap();
        let zone = db.create_zone("z", 1).unwrap();
        add_ws(&db, "/r");

        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writer_path = path.clone();
        let writer = std::thread::spawn(move || {
            let writer_db = Db::open_at(&writer_path).unwrap();
            writer_db
                .transaction_immediate(|writer_db| {
                    writer_db.create_zone("other", 2)?;
                    locked_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                })
                .unwrap();
        });
        locked_rx.recv().unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            release_tx.send(()).unwrap();
        });

        db.assign_workspace_zone("/r", Some(zone)).unwrap();
        releaser.join().unwrap();
        writer.join().unwrap();
        assert_eq!(db.zone_of_workspace("/r").unwrap().unwrap().name, "z");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unassign_clears_zone() {
        let db = db();
        let z = db.create_zone("z", 1).unwrap();
        add_ws(&db, "/r");
        db.assign_workspace_zone("/r", Some(z)).unwrap();
        db.assign_workspace_zone("/r", None).unwrap();
        assert!(db.zone_of_workspace("/r").unwrap().is_none());
        assert_eq!(db.list_zones().unwrap()[0].member_count, 0);
    }

    #[test]
    fn migrates_zones_additive_from_v32() {
        use rusqlite::Connection;
        let dir = std::env::temp_dir().join(format!("tg-db-zone-mig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 32;
                 CREATE TABLE workspaces (repo_path TEXT PRIMARY KEY, name TEXT);
                 INSERT INTO workspaces(repo_path,name) VALUES('/keep','k');",
            )
            .unwrap();
        }
        let db = Db::open_at(&path).unwrap();
        let z = db.create_zone("z", 1).unwrap();
        db.assign_workspace_zone("/keep", Some(z)).unwrap();
        assert_eq!(db.zone_of_workspace("/keep").unwrap().unwrap().name, "z");
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn workspace_zones_lists_assigned_pairs_in_order() {
        let db = db();
        let z = db.create_zone("z1", 1).unwrap();
        add_ws(&db, "/b");
        add_ws(&db, "/a");
        add_ws(&db, "/unzoned");
        db.assign_workspace_zone("/b", Some(z)).unwrap();
        db.assign_workspace_zone("/a", Some(z)).unwrap();
        assert_eq!(
            db.workspace_zones().unwrap(),
            vec![
                ("/a".to_string(), "z1".to_string()),
                ("/b".to_string(), "z1".to_string())
            ]
        );
    }

    #[test]
    fn workspace_zones_excludes_dangling_zone_id() {
        let db = db();
        let z = db.create_zone("z1", 1).unwrap();
        add_ws(&db, "/r");
        db.assign_workspace_zone("/r", Some(z)).unwrap();
        db.conn()
            .execute("DELETE FROM zones WHERE zone_id=?1", params![z])
            .unwrap();
        assert!(db.workspace_zones().unwrap().is_empty());
    }

    #[test]
    fn workspace_zones_propagates_error() {
        let db = db();
        db.conn().execute_batch("DROP TABLE zones").unwrap();
        assert!(db.workspace_zones().is_err());
    }
}
