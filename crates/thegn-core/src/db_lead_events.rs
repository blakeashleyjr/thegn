//! SQLite side of the Lead control-call log (schema v149); see
//! [`crate::store::LeadEventStore`].

use anyhow::Result;
use rusqlite::{Connection, params};

use crate::db::Db;
use crate::store::{LeadEventRow, LeadEventStore, NewLeadEvent};

/// Newest rows kept.
pub(crate) const MAX_ROWS: i64 = 10_000;

/// v149: `lead_events`, one row per audited Lead control call.
pub(crate) fn migrate_v149(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS lead_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            at_ms INTEGER NOT NULL,
            pairing_id TEXT NOT NULL,
            label TEXT NOT NULL,
            capability TEXT NOT NULL,
            resource TEXT NOT NULL,
            outcome TEXT NOT NULL,
            refusal TEXT,
            args TEXT
        );",
    )?;
    Ok(())
}

pub(crate) fn verify_v149_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT id, at_ms, pairing_id, label, capability, resource, outcome, refusal, args
         FROM lead_events LIMIT 0",
    )
    .map_err(|error| anyhow::anyhow!("schema v149 lead_events is unusable ({error})"))?;
    Ok(())
}

impl LeadEventStore for Db {
    fn insert_lead_event(&self, event: &NewLeadEvent) -> Result<i64> {
        let tx = self.conn().unchecked_transaction()?;
        tx.execute(
            "INSERT INTO lead_events
                (at_ms, pairing_id, label, capability, resource, outcome, refusal, args)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                event.at_ms,
                event.pairing_id,
                event.label,
                event.capability,
                event.resource,
                event.outcome,
                event.refusal,
                event.args,
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute("DELETE FROM lead_events WHERE id <= ?1", [id - MAX_ROWS])?;
        tx.commit()?;
        Ok(id)
    }

    fn lead_events(&self, after_id: i64, limit: usize) -> Result<Vec<LeadEventRow>> {
        let limit = i64::try_from(limit).unwrap_or(MAX_ROWS).min(MAX_ROWS);
        let mut stmt = self.conn().prepare(
            "SELECT id, at_ms, pairing_id, label, capability, resource, outcome, refusal, args
             FROM lead_events WHERE id > ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![after_id, limit], |row| {
            Ok(LeadEventRow {
                id: row.get(0)?,
                at_ms: row.get(1)?,
                pairing_id: row.get(2)?,
                label: row.get(3)?,
                capability: row.get(4)?,
                resource: row.get(5)?,
                outcome: row.get(6)?,
                refusal: row.get(7)?,
                args: row.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(resource: &str) -> NewLeadEvent {
        NewLeadEvent {
            at_ms: 1_000,
            pairing_id: "p1".into(),
            label: "lead:g/0".into(),
            capability: "workers.spawn".into(),
            resource: resource.into(),
            outcome: "ok".into(),
            refusal: None,
            args: Some("{}".into()),
        }
    }

    #[test]
    fn lists_newest_first_after_an_id() {
        let db = Db::open_memory().unwrap();
        let first = db.insert_lead_event(&event("/w/a")).unwrap();
        let refused = NewLeadEvent {
            outcome: "lead_confined".into(),
            refusal: Some("lead-confined: no".into()),
            ..event("/w/b")
        };
        let second = db.insert_lead_event(&refused).unwrap();

        let rows = db.lead_events(0, 10).unwrap();
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            [second, first]
        );
        assert_eq!(rows[0].refusal.as_deref(), Some("lead-confined: no"));
        assert_eq!(rows[1].args.as_deref(), Some("{}"));
        assert_eq!(db.lead_events(0, 1).unwrap().len(), 1);
        assert_eq!(db.lead_events(first, 10).unwrap(), rows[..1]);
        assert!(db.lead_events(second, 10).unwrap().is_empty());
    }

    #[test]
    fn insert_trims_rows_past_the_cap() {
        let db = Db::open_memory().unwrap();
        let first = db.insert_lead_event(&event("/w/old")).unwrap();
        // Jump the id sequence to the cap instead of writing every row.
        db.conn()
            .execute(
                "INSERT INTO lead_events
                    (id, at_ms, pairing_id, label, capability, resource, outcome)
                 VALUES (?1, 1, 'p1', 'lead', 'workers.spawn', '/w/mid', 'ok')",
                [first + MAX_ROWS - 1],
            )
            .unwrap();
        assert_eq!(db.lead_events(0, 10).unwrap().len(), 2);
        let newest = db.insert_lead_event(&event("/w/new")).unwrap();
        assert_eq!(newest, first + MAX_ROWS);
        let rows = db.lead_events(0, 10).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.resource.as_str())
                .collect::<Vec<_>>(),
            ["/w/new", "/w/mid"]
        );
    }

    #[test]
    fn open_at_upgrades_a_v148_database() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("thegn.db");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute_batch("DROP TABLE lead_events; PRAGMA user_version=148;")
                .unwrap();
            assert!(verify_v149_schema(db.conn()).is_err());
        }
        let upgraded = Db::open_at(&path).unwrap();
        verify_v149_schema(upgraded.conn()).unwrap();
        assert!(upgraded.lead_events(0, 10).unwrap().is_empty());
    }
}
