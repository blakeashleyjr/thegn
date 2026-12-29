//! Value-free credential inventory and audit persistence.

use anyhow::Result;

/// A persisted audit row. Its fields describe metadata only; it has no value
/// or payload field in the Rust type or database schema.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CredentialAuditRow {
    pub at: i64,
    pub actor: String,
    pub action: String,
    pub credential_id: Option<String>,
    pub worktree: Option<String>,
    pub sandbox: Option<String>,
    pub outcome: String,
}

impl crate::db::Db {
    /// Append one value-free event and remove events older than 90 days.
    pub fn record_credential_audit(&self, row: &CredentialAuditRow) -> Result<()> {
        self.conn().execute(
            "INSERT INTO credential_audit
             (at, actor, action, credential_id, worktree, sandbox, outcome)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                row.at,
                row.actor,
                row.action,
                row.credential_id,
                row.worktree,
                row.sandbox,
                row.outcome
            ],
        )?;
        self.prune_credential_audit(row.at)?;
        Ok(())
    }

    /// Read recent audit records, newest first, bounded by `limit`.
    pub fn credential_audit(&self, since: i64, limit: usize) -> Result<Vec<CredentialAuditRow>> {
        let now = crate::util::now();
        self.prune_credential_audit(now)?;
        let since = since.max(now.saturating_sub(90 * 24 * 60 * 60));
        let mut statement = self.conn().prepare(
            "SELECT at, actor, action, credential_id, worktree, sandbox, outcome
             FROM credential_audit WHERE at >= ?1 ORDER BY at DESC, id DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(rusqlite::params![since, limit as i64], |row| {
            Ok(CredentialAuditRow {
                at: row.get(0)?,
                actor: row.get(1)?,
                action: row.get(2)?,
                credential_id: row.get(3)?,
                worktree: row.get(4)?,
                sandbox: row.get(5)?,
                outcome: row.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Prune audit rows outside the documented 90-day retention window.
    pub fn prune_credential_audit(&self, now: i64) -> Result<usize> {
        let cutoff = now.saturating_sub(90 * 24 * 60 * 60);
        Ok(self
            .conn()
            .execute("DELETE FROM credential_audit WHERE at < ?1", [cutoff])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[test]
    fn audit_retention_keeps_boundary_and_prunes_older_rows() {
        let db = Db::open_memory().unwrap();
        let now = crate::util::now();
        for (at, action) in [(now - 90 * 86400 - 1, "old"), (now - 90 * 86400, "keep")] {
            db.record_credential_audit(&CredentialAuditRow {
                at,
                actor: "test".into(),
                action: action.into(),
                credential_id: Some("github-app".into()),
                worktree: None,
                sandbox: None,
                outcome: "ok".into(),
            })
            .unwrap();
        }
        db.conn()
            .execute(
                "INSERT INTO credential_audit (at, actor, action, outcome)
                 VALUES (?1, 'test', 'idle-old', 'ok')",
                [now - 90 * 86400 - 2],
            )
            .unwrap();
        // An idle audit read also prunes; query from zero to inspect every
        // surviving timestamp rather than filtering away the deleted row.
        let rows = db.credential_audit(0, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].action, "keep");
        let count: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM credential_audit", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1, "the expired row must be physically deleted");
    }
}
