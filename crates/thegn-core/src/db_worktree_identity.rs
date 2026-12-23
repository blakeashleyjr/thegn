//! Exact worktree identity ledger access.
//!
//! The ledger is intentionally separate from the legacy path/tab registry.
//! Schema creation does not inspect Git and this module never treats a display
//! label or a lossy path as an authority key. Admission callers must first
//! inspect Git, then write a verified row or explicitly quarantine it.

use crate::db::Db;
use crate::models::WorktreeInstanceRow;
use anyhow::{Result, bail};
use rusqlite::{
    OptionalExtension, Row, params,
    types::{Type, ValueRef},
};

pub(crate) const INSTANCE_ID_BYTES: usize = 32;
pub(crate) const GENERATION_BYTES: usize = 16;
pub(crate) const REPOSITORY_ID_BYTES: usize = 32;
pub(crate) const MAX_IDENTITY_FIELD_BYTES: usize = 16 * 1024;
const MAX_REASON_BYTES: usize = 1024;
const MAX_PATH_CLAIMS: usize = 1024;
const MAX_PATH_CLAIM_BYTES: usize = 16 * 1024 * 1024;

/// Expected generation and operation revision for a compare-and-set ledger
/// transition. The generation is stable across rename; the revision changes on
/// every published operation so stale same-generation work cannot commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedWorktreeRevision {
    generation: Vec<u8>,
    operation_revision: i64,
}

impl ExpectedWorktreeRevision {
    pub fn new(generation: &[u8], operation_revision: i64) -> Result<Self> {
        if generation.len() != GENERATION_BYTES || operation_revision < 0 {
            bail!("invalid expected worktree generation or operation revision");
        }
        Ok(Self {
            generation: generation.to_vec(),
            operation_revision,
        })
    }
}

fn validate_row(row: &WorktreeInstanceRow) -> Result<()> {
    for (name, value, exact) in [
        (
            "instance_id",
            row.instance_id.as_slice(),
            Some(INSTANCE_ID_BYTES),
        ),
        (
            "generation",
            row.generation.as_slice(),
            Some(GENERATION_BYTES),
        ),
        ("repo_id", row.repo_id.as_slice(), Some(REPOSITORY_ID_BYTES)),
        ("common_dir", row.common_dir.as_slice(), None),
        ("admin_id", row.admin_id.as_slice(), None),
        ("path", row.path.as_slice(), None),
        ("owner", row.owner.as_slice(), None),
    ] {
        if value.is_empty() || value.len() > MAX_IDENTITY_FIELD_BYTES {
            bail!("{name} is empty or exceeds the identity bound");
        }
        if let Some(exact) = exact
            && value.len() != exact
        {
            bail!("{name} must contain exactly {exact} bytes");
        }
    }
    if let Some(branch) = row.branch_ref.as_deref()
        && (branch.is_empty() || branch.len() > MAX_IDENTITY_FIELD_BYTES || branch.contains(&0))
    {
        bail!("branch_ref is invalid or exceeds the identity bound");
    }
    if row.operation_revision < 0 {
        bail!("operation_revision must not be negative");
    }
    match row.state.as_str() {
        "verified" | "legacy" if row.quarantine_reason.is_none() => Ok(()),
        "quarantined" | "split" => {
            let reason = row
                .quarantine_reason
                .as_deref()
                .filter(|r| !r.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("quarantined worktree claims require a reason"))?;
            if reason.len() > MAX_REASON_BYTES {
                bail!("quarantine reason exceeds its bound");
            }
            Ok(())
        }
        _ => bail!("invalid worktree identity state or quarantine reason"),
    }
}

fn malformed(index: usize, message: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        Type::Blob,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            message,
        )),
    )
}

fn ensure_revision_can_advance(expected: &ExpectedWorktreeRevision) -> Result<()> {
    if expected.operation_revision == i64::MAX {
        bail!("worktree operation revision is exhausted");
    }
    Ok(())
}

fn bounded_blob(
    row: &Row<'_>,
    index: usize,
    name: &str,
    exact: Option<usize>,
) -> rusqlite::Result<Vec<u8>> {
    let bytes = match row.get_ref(index)? {
        ValueRef::Blob(bytes) => bytes,
        _ => return Err(malformed(index, &format!("{name} is not a BLOB"))),
    };
    if bytes.is_empty()
        || bytes.len() > MAX_IDENTITY_FIELD_BYTES
        || exact.is_some_and(|n| bytes.len() != n)
    {
        return Err(malformed(
            index,
            &format!("{name} exceeds its stored bound"),
        ));
    }
    Ok(bytes.to_vec())
}

fn preflight_blob_len(
    row: &Row<'_>,
    index: usize,
    name: &str,
    exact: Option<usize>,
) -> rusqlite::Result<usize> {
    let bytes = match row.get_ref(index)? {
        ValueRef::Blob(bytes) => bytes,
        _ => return Err(malformed(index, &format!("{name} is not a BLOB"))),
    };
    if bytes.is_empty()
        || bytes.len() > MAX_IDENTITY_FIELD_BYTES
        || exact.is_some_and(|n| bytes.len() != n)
    {
        return Err(malformed(
            index,
            &format!("{name} exceeds its stored bound"),
        ));
    }
    Ok(bytes.len())
}

fn preflight_text_len(
    row: &Row<'_>,
    index: usize,
    name: &str,
    max: usize,
) -> rusqlite::Result<usize> {
    let bytes = match row.get_ref(index)? {
        ValueRef::Text(bytes) => bytes,
        _ => return Err(malformed(index, &format!("{name} is not TEXT"))),
    };
    if bytes.is_empty() || bytes.len() > max || std::str::from_utf8(bytes).is_err() {
        return Err(malformed(
            index,
            &format!("{name} exceeds its stored bound"),
        ));
    }
    Ok(bytes.len())
}

/// Validate SQLite's borrowed values before any row field is cloned. This is
/// the admission gate for path enumeration and verification: a malformed or
/// oversized legacy row cannot force an unbounded allocation before the count
/// and aggregate budgets are enforced.
fn preflight_row(row: &Row<'_>) -> rusqlite::Result<usize> {
    let mut total = 0usize;
    for (index, name, exact) in [
        (0, "instance_id", Some(INSTANCE_ID_BYTES)),
        (1, "generation", Some(GENERATION_BYTES)),
        (2, "repo_id", Some(REPOSITORY_ID_BYTES)),
        (3, "common_dir", None),
        (4, "admin_id", None),
        (6, "path", None),
        (7, "owner", None),
    ] {
        total = total
            .checked_add(preflight_blob_len(row, index, name, exact)?)
            .ok_or_else(|| malformed(index, "worktree identity claim size overflow"))?;
    }
    match row.get_ref(5)? {
        ValueRef::Null => {}
        ValueRef::Blob(bytes)
            if !bytes.is_empty()
                && bytes.len() <= MAX_IDENTITY_FIELD_BYTES
                && !bytes.contains(&0) =>
        {
            total = total
                .checked_add(bytes.len())
                .ok_or_else(|| malformed(5, "worktree identity claim size overflow"))?;
        }
        _ => return Err(malformed(5, "branch_ref exceeds its stored bound")),
    }
    total = total
        .checked_add(preflight_text_len(row, 8, "state", 32)?)
        .ok_or_else(|| malformed(8, "worktree identity claim size overflow"))?;
    match row.get_ref(9)? {
        ValueRef::Null => {}
        ValueRef::Text(bytes) if !bytes.is_empty() && bytes.len() <= MAX_REASON_BYTES => {
            if std::str::from_utf8(bytes).is_err() {
                return Err(malformed(9, "quarantine_reason is not UTF-8"));
            }
            total = total
                .checked_add(bytes.len())
                .ok_or_else(|| malformed(9, "worktree identity claim size overflow"))?;
        }
        _ => return Err(malformed(9, "quarantine_reason exceeds its stored bound")),
    }
    if !matches!(row.get_ref(10)?, ValueRef::Integer(value) if value >= 0) {
        return Err(malformed(10, "operation_revision is not a bounded integer"));
    }
    if !matches!(row.get_ref(11)?, ValueRef::Integer(_)) {
        return Err(malformed(11, "created_at is not an integer"));
    }
    Ok(total)
}

fn optional_branch(row: &Row<'_>) -> rusqlite::Result<Option<Vec<u8>>> {
    match row.get_ref(5)? {
        ValueRef::Null => Ok(None),
        ValueRef::Blob(bytes)
            if !bytes.is_empty()
                && bytes.len() <= MAX_IDENTITY_FIELD_BYTES
                && !bytes.contains(&0) =>
        {
            Ok(Some(bytes.to_vec()))
        }
        _ => Err(malformed(5, "branch_ref exceeds its stored bound")),
    }
}

fn bounded_text(row: &Row<'_>, index: usize, name: &str, max: usize) -> rusqlite::Result<String> {
    let bytes = match row.get_ref(index)? {
        ValueRef::Text(bytes) => bytes,
        _ => return Err(malformed(index, &format!("{name} is not TEXT"))),
    };
    if bytes.is_empty() || bytes.len() > max {
        return Err(malformed(
            index,
            &format!("{name} exceeds its stored bound"),
        ));
    }
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| malformed(index, &format!("{name} is not UTF-8")))
}

fn optional_reason(row: &Row<'_>) -> rusqlite::Result<Option<String>> {
    match row.get_ref(9)? {
        ValueRef::Null => Ok(None),
        ValueRef::Text(bytes) if !bytes.is_empty() && bytes.len() <= MAX_REASON_BYTES => {
            std::str::from_utf8(bytes)
                .map(|r| Some(r.to_owned()))
                .map_err(|_| malformed(9, "quarantine_reason is not UTF-8"))
        }
        _ => Err(malformed(9, "quarantine_reason exceeds its stored bound")),
    }
}

fn decode(row: &Row<'_>) -> rusqlite::Result<WorktreeInstanceRow> {
    Ok(WorktreeInstanceRow {
        instance_id: bounded_blob(row, 0, "instance_id", Some(INSTANCE_ID_BYTES))?,
        generation: bounded_blob(row, 1, "generation", Some(GENERATION_BYTES))?,
        repo_id: bounded_blob(row, 2, "repo_id", Some(REPOSITORY_ID_BYTES))?,
        common_dir: bounded_blob(row, 3, "common_dir", None)?,
        admin_id: bounded_blob(row, 4, "admin_id", None)?,
        branch_ref: optional_branch(row)?,
        path: bounded_blob(row, 6, "path", None)?,
        owner: bounded_blob(row, 7, "owner", None)?,
        state: bounded_text(row, 8, "state", 32)?,
        quarantine_reason: optional_reason(row)?,
        operation_revision: row.get(10)?,
        created_at: row.get(11)?,
    })
}

const COLUMNS: &str = "instance_id, generation, repo_id, common_dir, admin_id, branch_ref, path, owner, state, quarantine_reason, operation_revision, created_at";

impl Db {
    pub fn put_worktree_instance(&self, row: &WorktreeInstanceRow) -> Result<()> {
        validate_row(row)?;
        self.conn().execute(
            "INSERT INTO worktree_instances
               (instance_id, generation, repo_id, common_dir, admin_id, branch_ref, path, owner, state, quarantine_reason, operation_revision, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![&row.instance_id, &row.generation, &row.repo_id, &row.common_dir, &row.admin_id,
                &row.branch_ref, &row.path, &row.owner, &row.state, &row.quarantine_reason,
                row.operation_revision, row.created_at],
        )?;
        Ok(())
    }

    pub fn worktree_instance(&self, instance_id: &[u8]) -> Result<Option<WorktreeInstanceRow>> {
        if instance_id.len() != INSTANCE_ID_BYTES {
            bail!("instance_id must contain exactly {INSTANCE_ID_BYTES} bytes");
        }
        let row = self
            .conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM worktree_instances WHERE instance_id=?1"),
                [instance_id],
                decode,
            )
            .optional()?;
        row.map(|value| {
            validate_row(&value)?;
            Ok(value)
        })
        .transpose()
    }

    pub fn worktree_instances_for_path(&self, path: &[u8]) -> Result<Vec<WorktreeInstanceRow>> {
        self.transaction(|db| db.worktree_instances_for_path_snapshot(path))
    }

    fn worktree_instances_for_path_snapshot(
        &self,
        path: &[u8],
    ) -> Result<Vec<WorktreeInstanceRow>> {
        if path.is_empty() || path.len() > MAX_IDENTITY_FIELD_BYTES {
            bail!("path is empty or exceeds the identity bound");
        }
        let query = format!(
            "SELECT {COLUMNS} FROM worktree_instances WHERE path=?1 ORDER BY created_at, instance_id LIMIT ?2"
        );
        let limit = i64::try_from(MAX_PATH_CLAIMS + 1).expect("identity claim limit fits SQLite");
        // Preflight in a first pass so no retained Vec/String is allocated
        // until both the row-count and aggregate-byte budgets are known.
        let mut total_bytes = 0usize;
        {
            let mut stmt = self.conn().prepare(&query)?;
            let rows = stmt.query_map(params![path, limit], preflight_row)?;
            for (index, row) in rows.enumerate() {
                let row_bytes = row?;
                if index >= MAX_PATH_CLAIMS {
                    bail!("worktree path has too many identity claims");
                }
                total_bytes = total_bytes
                    .checked_add(row_bytes)
                    .ok_or_else(|| anyhow::anyhow!("worktree identity claim size overflow"))?;
                if total_bytes > MAX_PATH_CLAIM_BYTES {
                    bail!("worktree path identity claims exceed their aggregate bound");
                }
            }
        }
        let mut stmt = self.conn().prepare(&query)?;
        let rows = stmt.query_map(params![path, limit], decode)?;
        let mut out = Vec::new();
        for row in rows {
            let row = row?;
            validate_row(&row)?;
            out.push(row);
        }
        Ok(out)
    }

    /// Quarantine or split a claim with an exact generation/revision CAS.
    pub fn quarantine_worktree_instance(
        &self,
        instance_id: &[u8],
        expected: &ExpectedWorktreeRevision,
        state: &str,
        reason: &str,
    ) -> Result<bool> {
        if instance_id.len() != INSTANCE_ID_BYTES {
            bail!("instance_id must contain exactly {INSTANCE_ID_BYTES} bytes");
        }
        if !matches!(state, "quarantined" | "split")
            || reason.trim().is_empty()
            || reason.len() > MAX_REASON_BYTES
        {
            bail!("quarantine state requires a bounded non-empty reason");
        }
        ensure_revision_can_advance(expected)?;
        let changed = self.conn().execute(
            "UPDATE worktree_instances SET state=?3, quarantine_reason=?4, operation_revision=operation_revision+1
              WHERE instance_id=?1 AND generation=?2 AND operation_revision=?5",
            params![instance_id, &expected.generation, state, reason, expected.operation_revision],
        )?;
        Ok(changed == 1)
    }

    /// Promote a legacy claim only when its exact generation/revision is still
    /// current. A partial-index conflict returns an error; no row wins first.
    pub fn verify_worktree_instance(
        &self,
        instance_id: &[u8],
        expected: &ExpectedWorktreeRevision,
    ) -> Result<bool> {
        if instance_id.len() != INSTANCE_ID_BYTES {
            bail!("instance_id must contain exactly {INSTANCE_ID_BYTES} bytes");
        }
        self.transaction_immediate(|db| {
            let Some((path, repo_id, admin_id, generation, revision, state)) = db
                .conn()
                .query_row(
                    "SELECT path, repo_id, admin_id, generation, operation_revision, state, quarantine_reason
                       FROM worktree_instances WHERE instance_id=?1",
                    [instance_id],
                    |row| {
                        let path_len = preflight_blob_len(row, 0, "path", None)?;
                        let repo_len = preflight_blob_len(
                            row,
                            1,
                            "repo_id",
                            Some(REPOSITORY_ID_BYTES),
                        )?;
                        let admin_len = preflight_blob_len(row, 2, "admin_id", None)?;
                        let generation_len = preflight_blob_len(
                            row,
                            3,
                            "generation",
                            Some(GENERATION_BYTES),
                        )?;
                        let revision = match row.get_ref(4)? {
                            ValueRef::Integer(value) if value >= 0 => value,
                            _ => return Err(malformed(4, "operation_revision is not a bounded integer")),
                        };
                        // A well-formed claim that is not (or no longer) an
                        // unquarantined legacy row is a CAS miss, not corrupt
                        // data; only wrongly typed columns are malformed.
                        preflight_text_len(row, 5, "state", 32)?;
                        let is_legacy = match row.get_ref(5)? {
                            ValueRef::Text(bytes) => bytes == b"legacy",
                            _ => return Err(malformed(5, "worktree claim state is not UTF-8 text")),
                        };
                        let unquarantined = match row.get_ref(6)? {
                            ValueRef::Null => true,
                            ValueRef::Text(_) => {
                                preflight_text_len(row, 6, "quarantine_reason", MAX_REASON_BYTES)?;
                                false
                            }
                            _ => return Err(malformed(6, "quarantine reason is not text or NULL")),
                        };
                        let state = is_legacy && unquarantined;
                        let path = match row.get_ref(0)? {
                            ValueRef::Blob(bytes) => bytes.to_vec(),
                            _ => unreachable!("preflight checked path type"),
                        };
                        let repo_id = match row.get_ref(1)? {
                            ValueRef::Blob(bytes) => bytes.to_vec(),
                            _ => unreachable!("preflight checked repository type"),
                        };
                        let admin_id = match row.get_ref(2)? {
                            ValueRef::Blob(bytes) => bytes.to_vec(),
                            _ => unreachable!("preflight checked admin type"),
                        };
                        let generation = match row.get_ref(3)? {
                            ValueRef::Blob(bytes) => bytes.to_vec(),
                            _ => unreachable!("preflight checked generation type"),
                        };
                        debug_assert_eq!(path.len(), path_len);
                        debug_assert_eq!(repo_id.len(), repo_len);
                        debug_assert_eq!(admin_id.len(), admin_len);
                        debug_assert_eq!(generation.len(), generation_len);
                        Ok((path, repo_id, admin_id, generation, revision, state))
                    },
                )
                .optional()?
            else {
                return Ok(false);
            };
            if generation != expected.generation
                || revision != expected.operation_revision
                || !state
            {
                return Ok(false);
            }
            // A stale or already-transitioned claim is a CAS miss even when
            // its observed revision cannot advance. Exhaustion matters only
            // once this is confirmed as a matching legacy row eligible for
            // promotion.
            ensure_revision_can_advance(expected)?;
            let competing_path: bool = db.conn().query_row(
                "SELECT EXISTS(
                   SELECT 1 FROM worktree_instances
                    WHERE instance_id != ?1 AND path = ?2 LIMIT 1
                 )",
                params![instance_id, &path],
                |row| row.get(0),
            )?;
            let competing_repo_admin: bool = db.conn().query_row(
                "SELECT EXISTS(
                   SELECT 1 FROM worktree_instances
                    WHERE instance_id != ?1 AND repo_id = ?2 AND admin_id = ?3 LIMIT 1
                 )",
                params![instance_id, &repo_id, &admin_id],
                |row| row.get(0),
            )?;
            if competing_path || competing_repo_admin {
                bail!("worktree identity has unresolved competing claims");
            }
            let changed = db.conn().execute(
                "UPDATE worktree_instances SET state='verified', quarantine_reason=NULL, operation_revision=operation_revision+1
                  WHERE instance_id=?1 AND generation=?2 AND operation_revision=?3 AND state='legacy' AND quarantine_reason IS NULL",
                params![instance_id, &expected.generation, expected.operation_revision],
            )?;
            Ok(changed == 1)
        })
    }

    /// Reconcile the legacy tab-ambiguity quarantine (THE-516).
    ///
    /// `contested` rows still in the `legacy` state are stamped
    /// `quarantined` with `reason`; rows previously stamped with the SAME
    /// reason that are no longer contested are returned to `legacy`. The
    /// stamp is therefore RECONCILED, not sticky: resolving the ambiguity
    /// (renaming a branch, removing a worktree) clears it on the next pass,
    /// and the later legacy-admission lane never inherits a stale marker.
    /// Annotation only — it opens, moves and deletes nothing.
    pub fn reconcile_legacy_tab_quarantine(
        &self,
        contested: &[String],
        reason: &str,
    ) -> Result<(usize, usize)> {
        if reason.trim().is_empty() || reason.len() > MAX_REASON_BYTES {
            bail!("quarantine requires a bounded non-empty reason");
        }
        self.transaction_immediate(|db| {
            let mut stamped = 0;
            for wt in contested {
                stamped += db.conn().execute(
                    "UPDATE worktrees SET identity_state='quarantined', quarantine_reason=?2
                      WHERE worktree=?1 AND identity_state='legacy'",
                    params![wt, reason],
                )?;
            }
            let mut cleared = 0;
            let mut stmt = db.conn().prepare(
                "SELECT worktree FROM worktrees
                  WHERE identity_state='quarantined' AND quarantine_reason=?1",
            )?;
            let stale: Vec<String> = stmt
                .query_map(params![reason], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter(|wt| !contested.contains(wt))
                .collect();
            drop(stmt);
            for wt in stale {
                cleared += db.conn().execute(
                    "UPDATE worktrees SET identity_state='legacy', quarantine_reason=NULL
                      WHERE worktree=?1 AND identity_state='quarantined' AND quarantine_reason=?2",
                    params![wt, reason],
                )?;
            }
            Ok((stamped, cleared))
        })
    }

    /// Registry rows currently quarantined, as `(worktree path, reason)`.
    /// Read-only: used by the startup notice and `thegn doctor` so a
    /// quarantined worktree is reported rather than silently missing.
    pub fn quarantined_worktree_rows(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn().prepare(
            "SELECT worktree, COALESCE(quarantine_reason,'') FROM worktrees
              WHERE identity_state='quarantined' ORDER BY worktree LIMIT 1024",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn advance_worktree_operation_revision(
        &self,
        instance_id: &[u8],
        expected: &ExpectedWorktreeRevision,
    ) -> Result<bool> {
        if instance_id.len() != INSTANCE_ID_BYTES {
            bail!("instance_id must contain exactly {INSTANCE_ID_BYTES} bytes");
        }
        ensure_revision_can_advance(expected)?;
        let changed = self.conn().execute(
            "UPDATE worktree_instances SET operation_revision=operation_revision+1 WHERE instance_id=?1 AND generation=?2 AND operation_revision=?3",
            params![instance_id, &expected.generation, expected.operation_revision],
        )?;
        Ok(changed == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(seed: u8, path: &[u8]) -> WorktreeInstanceRow {
        WorktreeInstanceRow {
            instance_id: vec![seed; INSTANCE_ID_BYTES],
            generation: vec![seed.wrapping_add(1); GENERATION_BYTES],
            repo_id: vec![seed.wrapping_add(2); REPOSITORY_ID_BYTES],
            common_dir: b"/repo/.git".to_vec(),
            admin_id: vec![seed.wrapping_add(3); 4],
            branch_ref: Some(b"feat/a".to_vec()),
            path: path.to_vec(),
            owner: b"test".to_vec(),
            state: "legacy".into(),
            quarantine_reason: None,
            operation_revision: 0,
            created_at: i64::from(seed),
        }
    }

    #[test]
    fn competing_legacy_claims_never_promote_first_wins() {
        let db = Db::open_memory().unwrap();
        let first = row(1, b"/repo/.worktrees/one");
        let second = row(2, b"/repo/.worktrees/one");
        db.put_worktree_instance(&first).unwrap();
        db.put_worktree_instance(&second).unwrap();
        assert_eq!(
            db.worktree_instances_for_path(first.path.as_slice())
                .unwrap()
                .len(),
            2
        );
        let expected = ExpectedWorktreeRevision::new(&first.generation, 0).unwrap();
        assert!(
            db.verify_worktree_instance(&first.instance_id, &expected)
                .is_err()
        );
        let expected_second = ExpectedWorktreeRevision::new(&second.generation, 0).unwrap();
        assert!(
            db.verify_worktree_instance(&second.instance_id, &expected_second)
                .is_err()
        );
        assert!(
            db.worktree_instance(&first.instance_id)
                .unwrap()
                .unwrap()
                .state
                == "legacy"
        );
    }

    #[test]
    fn verifying_a_non_legacy_claim_is_a_cas_miss_not_an_error() {
        // Regression: verified or quarantined rows made the row closure
        // report a "malformed" error instead of the documented `Ok(false)`.
        let db = Db::open_memory().unwrap();
        let legacy = row(6, b"/repo/.worktrees/verify");
        db.put_worktree_instance(&legacy).unwrap();
        let expected = ExpectedWorktreeRevision::new(&legacy.generation, 0).unwrap();
        assert!(
            db.verify_worktree_instance(&legacy.instance_id, &expected)
                .unwrap()
        );
        // Re-verifying the now-verified claim at its new revision misses.
        let again = ExpectedWorktreeRevision::new(&legacy.generation, 1).unwrap();
        assert!(
            !db.verify_worktree_instance(&legacy.instance_id, &again)
                .unwrap()
        );

        let mut quarantined = row(7, b"/repo/.worktrees/quarantined");
        quarantined.state = "quarantined".into();
        quarantined.quarantine_reason = Some("contested".into());
        db.put_worktree_instance(&quarantined).unwrap();
        let expected = ExpectedWorktreeRevision::new(&quarantined.generation, 0).unwrap();
        assert!(
            !db.verify_worktree_instance(&quarantined.instance_id, &expected)
                .unwrap()
        );
        assert_eq!(
            db.worktree_instance(&quarantined.instance_id)
                .unwrap()
                .unwrap()
                .state,
            "quarantined"
        );

        // A legacy row carrying a stray reason (a hand-edited or older
        // database) is also a CAS miss, never promoted.
        db.conn()
            .execute(
                "UPDATE worktree_instances SET state='legacy' WHERE instance_id=?1",
                [&quarantined.instance_id],
            )
            .unwrap();
        assert!(
            !db.verify_worktree_instance(&quarantined.instance_id, &expected)
                .unwrap()
        );

        // Wrongly typed and invalid UTF-8 quarantine reasons are malformed,
        // even though both would otherwise look like reason-bearing misses.
        db.conn()
            .execute(
                "UPDATE worktree_instances SET quarantine_reason=X'00' WHERE instance_id=?1",
                [&quarantined.instance_id],
            )
            .unwrap();
        assert!(
            db.verify_worktree_instance(&quarantined.instance_id, &expected)
                .is_err()
        );
        db.conn()
            .execute(
                "UPDATE worktree_instances SET quarantine_reason=CAST(X'FF' AS TEXT) WHERE instance_id=?1",
                [&quarantined.instance_id],
            )
            .unwrap();
        assert!(
            db.verify_worktree_instance(&quarantined.instance_id, &expected)
                .is_err()
        );
    }

    #[test]
    fn verify_worktree_instance_waits_for_a_writer_lock() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.sqlite");
        let db = Db::open_at(&path).unwrap();
        let legacy = row(21, b"/repo/.worktrees/writer-wait");
        db.put_worktree_instance(&legacy).unwrap();
        let expected = ExpectedWorktreeRevision::new(&legacy.generation, 0).unwrap();

        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writer_path = path.clone();
        let writer = std::thread::spawn(move || {
            let writer_db = Db::open_at(&writer_path).unwrap();
            writer_db
                .transaction_immediate(|writer_db| {
                    writer_db.put_worktree_instance(&row(22, b"/repo/.worktrees/other-writer"))?;
                    locked_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                })
                .unwrap();
        });
        locked_rx.recv().unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            release_tx.send(()).unwrap();
        });

        assert!(
            db.verify_worktree_instance(&legacy.instance_id, &expected)
                .unwrap()
        );
        releaser.join().unwrap();
        writer.join().unwrap();
    }

    #[test]
    fn reconcile_legacy_tab_quarantine_waits_for_a_writer_lock() {
        use crate::store::WorkspaceStore;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.sqlite");
        let db = Db::open_at(&path).unwrap();
        db.put_worktree("app/feat-a", "/r", "/wt/one", "feat/a", None, None)
            .unwrap();
        db.reconcile_legacy_tab_quarantine(&["/wt/one".to_string()], "ambiguous tab")
            .unwrap();

        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let writer_path = path.clone();
        let writer = std::thread::spawn(move || {
            let writer_db = Db::open_at(&writer_path).unwrap();
            writer_db
                .transaction_immediate(|writer_db| {
                    writer_db.put_worktree_instance(&row(23, b"/repo/.worktrees/other-writer"))?;
                    locked_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                })
                .unwrap();
        });
        locked_rx.recv().unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            release_tx.send(()).unwrap();
        });

        assert_eq!(
            db.reconcile_legacy_tab_quarantine(&[], "ambiguous tab")
                .unwrap(),
            (0, 1)
        );
        releaser.join().unwrap();
        writer.join().unwrap();
    }

    #[test]
    fn verify_revision_exhaustion_applies_only_to_matching_legacy_claims() {
        let db = Db::open_memory().unwrap();
        let mut legacy = row(8, b"/repo/.worktrees/last-revision");
        legacy.operation_revision = i64::MAX - 1;
        db.put_worktree_instance(&legacy).unwrap();

        let before_exhaustion =
            ExpectedWorktreeRevision::new(&legacy.generation, i64::MAX - 1).unwrap();
        assert!(
            db.verify_worktree_instance(&legacy.instance_id, &before_exhaustion)
                .unwrap()
        );

        let verified_at_max = ExpectedWorktreeRevision::new(&legacy.generation, i64::MAX).unwrap();
        assert!(
            !db.verify_worktree_instance(&legacy.instance_id, &verified_at_max)
                .unwrap()
        );

        let mut still_legacy = row(9, b"/repo/.worktrees/legacy-max");
        still_legacy.operation_revision = i64::MAX;
        db.put_worktree_instance(&still_legacy).unwrap();
        let matching_legacy =
            ExpectedWorktreeRevision::new(&still_legacy.generation, i64::MAX).unwrap();
        assert!(
            db.verify_worktree_instance(&still_legacy.instance_id, &matching_legacy)
                .is_err()
        );
    }

    #[test]
    fn detached_claims_and_revision_transitions_are_bounded() {
        let db = Db::open_memory().unwrap();
        let mut detached = row(3, b"/repo/.worktrees/detached");
        detached.branch_ref = None;
        db.put_worktree_instance(&detached).unwrap();
        let expected = ExpectedWorktreeRevision::new(&detached.generation, 0).unwrap();
        assert!(
            db.advance_worktree_operation_revision(&detached.instance_id, &expected)
                .unwrap()
        );
        assert!(
            !db.advance_worktree_operation_revision(&detached.instance_id, &expected)
                .unwrap()
        );
        let current = db
            .worktree_instance(&detached.instance_id)
            .unwrap()
            .unwrap();
        assert_eq!(current.branch_ref, None);
        assert_eq!(current.operation_revision, 1);
    }

    #[test]
    fn revision_maximum_is_rejected_before_sqlite_can_promote_it() {
        let db = Db::open_memory().unwrap();
        let mut row = row(4, b"/repo/.worktrees/max");
        row.operation_revision = i64::MAX;
        db.put_worktree_instance(&row).unwrap();
        let expected = ExpectedWorktreeRevision::new(&row.generation, i64::MAX).unwrap();
        assert!(
            db.advance_worktree_operation_revision(&row.instance_id, &expected)
                .is_err()
        );
        assert_eq!(
            db.worktree_instance(&row.instance_id)
                .unwrap()
                .unwrap()
                .operation_revision,
            i64::MAX
        );
    }

    #[test]
    fn path_claim_listing_has_exact_and_over_limit_behavior() {
        let db = Db::open_memory().unwrap();
        for index in 0..=MAX_PATH_CLAIMS {
            let mut claim = row(5, b"/repo/.worktrees/many");
            claim.instance_id[0] = (index & 0xff) as u8;
            claim.instance_id[1] = (index >> 8) as u8;
            claim.generation[0] = (index & 0xff) as u8;
            claim.created_at = index as i64;
            db.put_worktree_instance(&claim).unwrap();
        }
        assert!(
            db.worktree_instances_for_path(b"/repo/.worktrees/many")
                .is_err()
        );
        // A fresh database with exactly the cap is still a complete result,
        // rather than an arbitrary SQL prefix.
        let exact = Db::open_memory().unwrap();
        for index in 0..MAX_PATH_CLAIMS {
            let mut claim = row(6, b"/repo/.worktrees/exact");
            claim.instance_id[0] = (index & 0xff) as u8;
            claim.instance_id[1] = (index >> 8) as u8;
            claim.generation[0] = (index & 0xff) as u8;
            claim.created_at = index as i64;
            exact.put_worktree_instance(&claim).unwrap();
        }
        assert_eq!(
            exact
                .worktree_instances_for_path(b"/repo/.worktrees/exact")
                .unwrap()
                .len(),
            MAX_PATH_CLAIMS
        );

        let malformed = Db::open_memory().unwrap();
        malformed
            .conn()
            .execute(
                "INSERT INTO worktree_instances
                 (instance_id,generation,repo_id,common_dir,admin_id,branch_ref,path,owner,state,operation_revision,created_at)
                 VALUES (?1,?2,?3,zeroblob(?4),?5,?6,?7,?8,'legacy',0,0)",
                params![
                    vec![7u8; INSTANCE_ID_BYTES],
                    vec![8u8; GENERATION_BYTES],
                    vec![9u8; REPOSITORY_ID_BYTES],
                    i64::try_from(MAX_IDENTITY_FIELD_BYTES + 1).unwrap(),
                    vec![10u8; 4],
                    b"branch".as_slice(),
                    b"/repo/.worktrees/oversized".as_slice(),
                    b"test".as_slice(),
                ],
            )
            .unwrap();
        assert!(
            malformed
                .worktree_instances_for_path(b"/repo/.worktrees/oversized")
                .is_err()
        );
    }

    #[test]
    fn legacy_tab_quarantine_is_reconciled_and_never_removes_a_row() {
        use crate::store::WorkspaceStore;
        let db = Db::open_memory().unwrap();
        db.put_worktree("app/feat-a", "/r", "/wt/one", "feat/a", None, None)
            .unwrap();
        db.put_worktree("app/feat-a", "/r", "/wt/two", "feat-a", None, None)
            .unwrap();
        let contested = vec!["/wt/one".to_string(), "/wt/two".to_string()];
        assert_eq!(
            db.reconcile_legacy_tab_quarantine(&contested, "ambiguous tab")
                .unwrap(),
            (2, 0)
        );
        // Idempotent: already-quarantined rows are not re-stamped or cleared.
        assert_eq!(
            db.reconcile_legacy_tab_quarantine(&contested, "ambiguous tab")
                .unwrap(),
            (0, 0)
        );
        assert_eq!(db.worktrees().unwrap().len(), 2, "no row is deleted");
        assert_eq!(
            db.quarantined_worktree_rows().unwrap(),
            vec![
                ("/wt/one".to_string(), "ambiguous tab".to_string()),
                ("/wt/two".to_string(), "ambiguous tab".to_string()),
            ]
        );

        // Resolving the ambiguity (one worktree renamed away) clears the
        // stamp for the row that is no longer contested.
        let resolved = vec!["/wt/one".to_string()];
        assert_eq!(
            db.reconcile_legacy_tab_quarantine(&resolved, "ambiguous tab")
                .unwrap(),
            (0, 1)
        );
        assert_eq!(
            db.quarantined_worktree_rows().unwrap(),
            vec![("/wt/one".to_string(), "ambiguous tab".to_string())]
        );
        // A quarantine stamped for a DIFFERENT reason is left alone.
        assert_eq!(
            db.reconcile_legacy_tab_quarantine(&[], "other reason")
                .unwrap(),
            (0, 0)
        );
        assert_eq!(db.quarantined_worktree_rows().unwrap().len(), 1);
        assert!(db.reconcile_legacy_tab_quarantine(&contested, " ").is_err());
    }
}
