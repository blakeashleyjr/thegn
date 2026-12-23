//! SQLite space inspection, bounded incremental reclamation, and conversion.

use crate::db::Db;
use crate::db_workspace::{ORPHAN_CACHE_SWEEP_MAX_KEYS, is_removed_root, registered_roots};
use crate::issue::AgentDispatchStatus;
use anyhow::{Result, anyhow};
use rusqlite::{Error as SqlError, ErrorCode, Transaction, TransactionBehavior, params};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

pub const NOTIFICATION_READ_RETENTION_SECS: i64 = 30 * 24 * 60 * 60;
pub const INCREMENTAL_PAGES_PER_ROUND: u32 = 2048;
/// Largest live size a legacy database is converted at automatically.
pub const AUTO_CONVERT_MAX_LIVE_BYTES: u64 = 256 * 1024 * 1024;
/// Extra free space beyond 2x live a conversion needs on the DB's filesystem.
pub const CONVERT_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;
/// Upper bound on incremental-vacuum steps in one automatic maintenance pass.
pub const INCREMENTAL_STEPS_PER_PASS: u32 = 16;
pub(crate) const DISPATCH_TERMINAL_RETENTION_SECS: i64 = 90 * 24 * 60 * 60;
const MIN_RECLAIM_BYTES: u64 = 8 * 1024 * 1024;
const CHECKPOINT_BUSY: Duration = Duration::from_millis(100);
const TERMINAL_DISPATCH_STATUSES: [AgentDispatchStatus; 7] = [
    AgentDispatchStatus::Merged,
    AgentDispatchStatus::Landed,
    AgentDispatchStatus::Superseded,
    AgentDispatchStatus::Abandoned,
    AgentDispatchStatus::Keep,
    AgentDispatchStatus::Done,
    AgentDispatchStatus::Failed,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoVacuum {
    None,
    Full,
    Incremental,
}

impl AutoVacuum {
    fn from_pragma(value: i64) -> Result<Self> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::Full),
            2 => Ok(Self::Incremental),
            other => Err(anyhow!("SQLite returned unknown auto_vacuum mode {other}")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct DbSpace {
    pub page_size: u64,
    pub page_count: u64,
    pub freelist_count: u64,
    pub auto_vacuum: AutoVacuum,
}

impl DbSpace {
    pub fn live_bytes(&self) -> u64 {
        self.page_count
            .saturating_sub(self.freelist_count)
            .saturating_mul(self.page_size)
    }

    pub fn free_bytes(&self) -> u64 {
        self.freelist_count.saturating_mul(self.page_size)
    }

    pub fn file_bytes(&self) -> u64 {
        self.page_count.saturating_mul(self.page_size)
    }
}

#[derive(Debug)]
pub enum VacuumError {
    Busy,
    NotIncremental,
}

impl std::fmt::Display for VacuumError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => formatter.write_str("database is busy"),
            Self::NotIncremental => {
                formatter.write_str("incremental vacuum requires auto_vacuum=INCREMENTAL")
            }
        }
    }
}

impl std::error::Error for VacuumError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConvertOutcome {
    pub before: DbSpace,
    pub after: DbSpace,
}

/// Free space around the database, measured by the caller (core does no statvfs).
/// `None` means unknown (statvfs unavailable) and never blocks a conversion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostRoom {
    /// Bytes available on the filesystem holding the database.
    pub db_fs_free: Option<u64>,
    /// Bytes available in the temp directory SQLite's VACUUM may spill into.
    pub tmp_free: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaintenanceStep {
    Nothing,
    Incremental {
        pages: u32,
    },
    Convert,
    TooLargeForAuto {
        live_bytes: u64,
        free_bytes: u64,
    },
    /// A conversion would not fit; nothing is attempted.
    LowDisk {
        need_bytes: u64,
        free_bytes: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub pruned_notifications: usize,
    pub pruned_removed_notifications: usize,
    pub pruned_issue_links: usize,
    pub pruned_dispatches: usize,
    pub pruned_merge_events: usize,
    /// Settled automation proposals and old approval push nonces (v113).
    pub pruned_approval_effects: usize,
    pub reclaimed_pages: u64,
    pub conversion: Option<ConvertOutcome>,
}

impl Db {
    /// Prune read notifications and issue links for a bounded set of removed roots.
    pub(crate) fn prune_removed_worktree_rows(&self, max_keys: usize) -> Result<(usize, usize)> {
        if max_keys == 0 {
            return Ok((0, 0));
        }
        let conn = self.conn();
        let keys = {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT worktree_path FROM (
                   SELECT worktree_path FROM notifications WHERE read=1
                   UNION SELECT worktree_path FROM issue_links
                 ) WHERE worktree_path != '' ORDER BY worktree_path",
            )?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if keys.is_empty() {
            return Ok((0, 0));
        }
        let registered = registered_roots(conn)?;
        let removed: Vec<String> = keys
            .into_iter()
            .filter(|key| is_removed_root(&registered, key))
            .take(max_keys.min(ORPHAN_CACHE_SWEEP_MAX_KEYS))
            .collect();
        if removed.is_empty() {
            return Ok((0, 0));
        }
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let registered = registered_roots(&tx)?;
        let mut notifications = 0;
        let mut issue_links = 0;
        {
            let mut delete_notifications =
                tx.prepare("DELETE FROM notifications WHERE worktree_path=?1 AND read=1")?;
            let mut delete_issue_links =
                tx.prepare("DELETE FROM issue_links WHERE worktree_path=?1")?;
            for key in &removed {
                if !is_removed_root(&registered, key) {
                    continue;
                }
                notifications += delete_notifications.execute(params![key.as_str()])?;
                issue_links += delete_issue_links.execute(params![key.as_str()])?;
            }
        }
        tx.commit()?;
        Ok((notifications, issue_links))
    }

    /// Retire merge-queue audit events of removed roots that no queue row still names.
    pub(crate) fn prune_removed_merge_events(&self, max_keys: usize) -> Result<usize> {
        if max_keys == 0 {
            return Ok(0);
        }
        let conn = self.conn();
        let keys = {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT e.worktree FROM merge_queue_events e \
                 WHERE e.worktree != '' \
                   AND NOT EXISTS (SELECT 1 FROM merge_queue q WHERE q.worktree=e.worktree) \
                 ORDER BY e.worktree",
            )?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if keys.is_empty() {
            return Ok(0);
        }
        let registered = registered_roots(conn)?;
        let removed: Vec<String> = keys
            .into_iter()
            .filter(|key| is_removed_root(&registered, key))
            .take(max_keys.min(ORPHAN_CACHE_SWEEP_MAX_KEYS))
            .collect();
        if removed.is_empty() {
            return Ok(0);
        }
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let registered = registered_roots(&tx)?;
        let mut pruned = 0;
        {
            let mut delete_events = tx.prepare(
                "DELETE FROM merge_queue_events WHERE worktree=?1 \
                 AND NOT EXISTS (SELECT 1 FROM merge_queue WHERE worktree=?1)",
            )?;
            for key in &removed {
                if !is_removed_root(&registered, key) {
                    continue;
                }
                pruned += delete_events.execute(params![key.as_str()])?;
            }
        }
        tx.commit()?;
        Ok(pruned)
    }

    /// Prune old terminal dispatch history while preserving rows still used by admission or supervision.
    pub(crate) fn prune_terminal_dispatches(&self, now_ms: i64) -> Result<usize> {
        // `Keep` pins its worktree against pruning and cleanup, so it never
        // expires through dispatch retention.
        let statuses = TERMINAL_DISPATCH_STATUSES
            .into_iter()
            .filter(|status| *status != AgentDispatchStatus::Keep)
            .map(|status| format!("'{}'", status.as_str()))
            .collect::<Vec<_>>()
            .join(",");
        let cutoff = now_ms.saturating_sub(DISPATCH_TERMINAL_RETENTION_SECS.saturating_mul(1000));
        let conn = self.conn();
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let ids = {
            let query = format!(
                "SELECT d.id FROM agent_dispatches d
                   WHERE d.status IN ({statuses}) AND d.task_kind IS NULL
                     AND COALESCE(d.status_changed_at_ms,d.exited_at_ms,d.dispatched_at_ms) < ?1
                     AND NOT EXISTS (SELECT 1 FROM worktrees w WHERE w.worktree=d.worktree_path)
                     AND NOT EXISTS (SELECT 1 FROM autopilot_runs a WHERE a.dispatch_id=d.id
                                     AND a.state NOT IN ('done','stopped'))"
            );
            let mut stmt = tx.prepare(&query)?;
            let rows = stmt.query_map(params![cutoff], |row| row.get::<_, i64>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut candidates: HashSet<i64> = ids.into_iter().collect();
        if !candidates.is_empty() {
            let children = {
                let mut stmt = tx.prepare(
                    "SELECT parent_id, id FROM agent_dispatches WHERE parent_id IS NOT NULL",
                )?;
                let rows =
                    stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
                    .into_iter()
                    .fold(
                        HashMap::<i64, Vec<i64>>::new(),
                        |mut children, (parent, child)| {
                            children.entry(parent).or_default().push(child);
                            children
                        },
                    )
            };
            loop {
                let retained: HashSet<i64> = candidates
                    .iter()
                    .copied()
                    .filter(|id| {
                        children.get(id).is_none_or(|children| {
                            children.iter().all(|child| candidates.contains(child))
                        })
                    })
                    .collect();
                if retained.len() == candidates.len() {
                    break;
                }
                candidates = retained;
            }
        }
        let mut ids: Vec<i64> = candidates.into_iter().collect();
        ids.sort_unstable();
        if !ids.is_empty() {
            let mut delete_notes =
                tx.prepare("DELETE FROM agent_dispatch_notes WHERE dispatch_id=?1")?;
            let mut delete_validations =
                tx.prepare("DELETE FROM pipeline_validations WHERE dispatch_id=?1")?;
            let mut delete_attestations =
                tx.prepare("DELETE FROM pipeline_gate_attestations WHERE dispatch_id=?1")?;
            // Nothing else deletes capability rows, so they would outlive
            // their dispatch forever.
            let mut delete_capabilities =
                tx.prepare("DELETE FROM dispatch_capabilities WHERE dispatch_id=?1")?;
            let mut delete_dispatch = tx.prepare("DELETE FROM agent_dispatches WHERE id=?1")?;
            for id in &ids {
                delete_notes.execute(params![*id])?;
                delete_validations.execute(params![*id])?;
                delete_attestations.execute(params![*id])?;
                delete_capabilities.execute(params![*id])?;
                delete_dispatch.execute(params![*id])?;
            }
        }
        // Older builds and session-migration cleanup can leave capabilities
        // whose dispatch no longer exists. Reclaim a bounded number per pass.
        tx.execute(
            "DELETE FROM dispatch_capabilities WHERE rowid IN (
                 SELECT c.rowid FROM dispatch_capabilities c
                 WHERE NOT EXISTS (
                     SELECT 1 FROM agent_dispatches d WHERE d.id=c.dispatch_id
                 )
                 ORDER BY c.rowid LIMIT ?1
             )",
            params![ORPHAN_CACHE_SWEEP_MAX_KEYS as i64],
        )?;
        tx.commit()?;
        Ok(ids.len())
    }

    /// Read the current SQLite page and auto-vacuum counters without writing.
    ///
    /// # Errors
    ///
    /// Returns the raw SQLite error when one of the `PRAGMA` reads fails. Busy
    /// or locked results are not mapped to `VacuumError::Busy` here. Also
    /// returns an error when SQLite reports an auto-vacuum mode this build does
    /// not know.
    pub fn space(&self) -> Result<DbSpace> {
        let conn = self.conn();
        let page_size = conn.query_row("PRAGMA page_size", [], |row| row.get::<_, i64>(0))?;
        let page_count = conn.query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))?;
        let freelist_count =
            conn.query_row("PRAGMA freelist_count", [], |row| row.get::<_, i64>(0))?;
        let auto_vacuum = conn.query_row("PRAGMA auto_vacuum", [], |row| row.get::<_, i64>(0))?;
        Ok(DbSpace {
            page_size: page_size as u64,
            page_count: page_count as u64,
            freelist_count: freelist_count as u64,
            auto_vacuum: AutoVacuum::from_pragma(auto_vacuum)?,
        })
    }

    /// Free at most `max_pages` from the freelist in an incremental-mode DB.
    ///
    /// Returns the number of pages actually freed, which may be fewer than
    /// `max_pages`. A `max_pages` of zero frees nothing and returns `Ok(0)`.
    ///
    /// # Errors
    ///
    /// Returns `VacuumError::NotIncremental` before attempting reclamation when
    /// the database is not in incremental auto-vacuum mode. Returns
    /// `VacuumError::Busy` when the `PRAGMA` hits a busy or locked database.
    /// Other SQLite failures, including those from reading the space counters,
    /// are returned as raw errors.
    pub fn incremental_vacuum(&self, max_pages: u32) -> Result<u64> {
        self.incremental_vacuum_then(max_pages, || {})
    }

    /// `incremental_vacuum` with `before_pragma` run after the mode check and
    /// just before the pragma, so tests can interleave another writer there.
    fn incremental_vacuum_then(&self, max_pages: u32, before_pragma: impl FnOnce()) -> Result<u64> {
        if self.space()?.auto_vacuum != AutoVacuum::Incremental {
            return Err(VacuumError::NotIncremental.into());
        }
        before_pragma();
        if max_pages == 0 {
            return Ok(0);
        }
        // The pragma yields one result row per page it frees, so it must be
        // stepped to completion: `execute_batch` steps each statement once
        // and would free a single page whatever `max_pages` says. Counting
        // those rows, rather than diffing `freelist_count` read on separate
        // statements, keeps the result exact while other connections free or
        // allocate pages around the call.
        let mut stmt = self
            .conn()
            .prepare(&format!("PRAGMA incremental_vacuum({max_pages})"))
            .map_err(map_busy)?;
        let mut rows = stmt.query([]).map_err(map_busy)?;
        let mut freed = 0u64;
        while rows.next().map_err(map_busy)?.is_some() {
            freed += 1;
        }
        Ok(freed)
    }

    /// Convert a legacy DB. The connection's previous busy timeout is restored on
    /// all paths.
    ///
    /// The in-place `VACUUM` runs under `busy` as its busy timeout. A failure to
    /// truncate the WAL afterwards is logged and does not fail the conversion.
    ///
    /// # Errors
    ///
    /// Returns `VacuumError::Busy` when the connection is busy or locked during
    /// the `VACUUM`. Returns the raw SQLite error for other failures, including
    /// reads of the space counters. Returns an error when the database is not
    /// in incremental auto-vacuum mode afterwards. On error the database may be
    /// left unconverted, and the caller should not assume it was.
    pub fn convert_to_incremental(&self, busy: Duration) -> Result<ConvertOutcome> {
        let before = self.space()?;
        let previous_timeout = connection_busy_timeout_ms(self.conn());
        let conversion = match self.conn().busy_timeout(busy) {
            Err(error) => Err(map_busy(error)),
            Ok(()) => (|| -> Result<DbSpace> {
                self.conn()
                    .execute_batch("PRAGMA auto_vacuum=INCREMENTAL; VACUUM;")
                    .map_err(map_busy)?;
                if let Err(error) = checkpoint_wal(self.conn()) {
                    tracing::debug!(%error, "could not truncate the state database WAL after VACUUM");
                }
                let after = self.space()?;
                ensure_incremental(after)?;
                Ok(after)
            })(),
        };
        restore_busy_timeout(self.conn(), previous_timeout);
        conversion.map(|after| ConvertOutcome { before, after })
    }

    /// Count the notifications a writable open's startup prune will delete.
    ///
    /// That prune first marks unread failure notifications older than
    /// `FAILURE_ATTENTION_TTL_SECS` read, then deletes read rows past the
    /// retention cutoff, so expired unread failures are counted too.
    ///
    /// # Errors
    ///
    /// Returns the raw SQLite error when the count query fails. Returns an error
    /// when the count does not fit in `usize`.
    pub fn expired_read_notification_count(&self, now_secs: i64) -> Result<usize> {
        let cutoff = now_secs.saturating_sub(NOTIFICATION_READ_RETENTION_SECS);
        let failure_cutoff = now_secs.saturating_sub(crate::attention::FAILURE_ATTENTION_TTL_SECS);
        let count = self.conn().query_row(
            "SELECT count(*) FROM notifications WHERE created_at_ms < ?1 AND (read=1 \
               OR (read=0 AND kind IN ('process_failed','agent_failed','test_failed') \
                   AND created_at_ms < ?2))",
            params![cutoff, failure_cutoff],
            |row| row.get::<_, i64>(0),
        )?;
        Ok(usize::try_from(count)?)
    }

    /// Expire old unread failure notifications, prune expired read notifications
    /// and removed-root rows, then perform the selected step.
    ///
    /// # Errors
    ///
    /// Returns `VacuumError::Busy` when pruning hits a busy or locked database,
    /// or when an incremental-vacuum pragma or conversion `VACUUM` hits one.
    /// SQLite errors from reading space counters are returned raw, including
    /// during a selected step. Other failures are returned raw or as the errors
    /// of `incremental_vacuum` or `convert_to_incremental` when the step fails.
    /// Prunes that already ran are committed and are not rolled back.
    pub fn maintain(&self, now_secs: i64, step: MaintenanceStep) -> Result<MaintenanceReport> {
        let failure_cutoff = now_secs.saturating_sub(crate::attention::FAILURE_ATTENTION_TTL_SECS);
        crate::store::NotificationStore::expire_failures(self, failure_cutoff)
            .map_err(map_busy_any)?;
        let cutoff = now_secs.saturating_sub(NOTIFICATION_READ_RETENTION_SECS);
        let pruned_notifications = self
            .conn()
            .execute(
                "DELETE FROM notifications WHERE read=1 AND created_at_ms < ?1",
                params![cutoff],
            )
            .map_err(map_busy)?;
        let (pruned_removed_notifications, pruned_issue_links) = self
            .prune_removed_worktree_rows(ORPHAN_CACHE_SWEEP_MAX_KEYS)
            .map_err(map_busy_any)?;
        let pruned_dispatches = self
            .prune_terminal_dispatches(now_secs.saturating_mul(1000))
            .map_err(map_busy_any)?;
        let pruned_merge_events = self
            .prune_removed_merge_events(ORPHAN_CACHE_SWEEP_MAX_KEYS)
            .map_err(map_busy_any)?;
        let pruned_approval_effects = self
            .prune_approval_effects(now_secs.saturating_mul(1000))
            .map_err(map_busy_any)?;
        let mut report = MaintenanceReport {
            pruned_notifications,
            pruned_removed_notifications,
            pruned_issue_links,
            pruned_dispatches,
            pruned_merge_events,
            pruned_approval_effects,
            reclaimed_pages: 0,
            conversion: None,
        };
        match step {
            MaintenanceStep::Nothing
            | MaintenanceStep::TooLargeForAuto { .. }
            | MaintenanceStep::LowDisk { .. } => {}
            MaintenanceStep::Incremental { pages } => {
                report.reclaimed_pages = self.incremental_vacuum(pages)?;
            }
            MaintenanceStep::Convert => {
                report.conversion = Some(self.convert_to_incremental(Duration::from_secs(5))?);
            }
        }
        Ok(report)
    }

    /// `PRAGMA wal_checkpoint(TRUNCATE)`; when that is blocked by a reader or
    /// writer, one `PASSIVE` checkpoint instead. Returns whether TRUNCATE
    /// succeeded (the WAL file is then empty).
    ///
    /// # Errors
    ///
    /// Returns the raw SQLite error when the `TRUNCATE` checkpoint fails for a
    /// reason other than busy or locked. Returns `VacuumError::Busy` when the
    /// `PASSIVE` fallback hits a busy or locked database.
    pub fn checkpoint_truncate(&self) -> Result<bool> {
        let conn = self.conn();
        let previous_timeout = connection_busy_timeout_ms(conn);
        if let Err(error) = conn.busy_timeout(CHECKPOINT_BUSY) {
            tracing::debug!(%error, "could not shorten the checkpoint busy timeout");
        }
        let outcome: Result<bool> = (|| {
            let truncated = match checkpoint_wal(conn) {
                Ok(()) => true,
                Err(error) => {
                    let busy = match error.downcast_ref::<SqlError>() {
                        // `checkpoint_wal`'s own "could not acquire the lock" result.
                        None => true,
                        Some(SqlError::SqliteFailure(code, _)) => matches!(
                            code.code,
                            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
                        ),
                        Some(_) => false,
                    };
                    if !busy {
                        return Err(error);
                    }
                    tracing::debug!(%error, "WAL TRUNCATE checkpoint busy; falling back to PASSIVE");
                    false
                }
            };
            if !truncated {
                conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                    row.get::<_, i64>(0)
                })
                .map_err(map_busy)?;
            }
            Ok(truncated)
        })();
        restore_busy_timeout(conn, previous_timeout);
        outcome
    }
}

fn connection_busy_timeout_ms(conn: &rusqlite::Connection) -> Option<i64> {
    match conn.query_row("PRAGMA busy_timeout", [], |row| row.get::<_, i64>(0)) {
        Ok(timeout) => Some(timeout),
        Err(error) => {
            tracing::debug!(%error, "could not read the database busy timeout");
            None
        }
    }
}

fn restore_busy_timeout(conn: &rusqlite::Connection, previous_ms: Option<i64>) {
    let millis = previous_ms
        .and_then(|timeout| u64::try_from(timeout).ok())
        .unwrap_or(5000);
    if let Err(error) = conn.busy_timeout(Duration::from_millis(millis)) {
        tracing::debug!(%error, "could not restore the database busy timeout");
    }
}

fn checkpoint_wal(conn: &rusqlite::Connection) -> Result<()> {
    let busy = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(anyhow::Error::from)?;
    if busy != 0 {
        return Err(anyhow!(
            "WAL checkpoint could not acquire the database lock"
        ));
    }
    Ok(())
}

fn ensure_incremental(after: DbSpace) -> Result<()> {
    if after.auto_vacuum != AutoVacuum::Incremental {
        return Err(anyhow!(
            "database conversion did not enable incremental auto-vacuum"
        ));
    }
    Ok(())
}

fn map_busy(error: SqlError) -> anyhow::Error {
    match error {
        SqlError::SqliteFailure(code, _)
            if matches!(
                code.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            ) =>
        {
            VacuumError::Busy.into()
        }
        error => error.into(),
    }
}

fn map_busy_any(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<SqlError>() {
        Ok(sql) => map_busy(sql),
        Err(other) => other,
    }
}

/// Bytes a backup-free in-place VACUUM needs on the DB filesystem: the new
/// copy lands in the WAL (about `live` bytes) next to the old file, plus
/// [`CONVERT_HEADROOM_BYTES`].
pub fn conversion_needs_bytes(space: &DbSpace) -> u64 {
    space
        .live_bytes()
        .saturating_mul(2)
        .saturating_add(CONVERT_HEADROOM_BYTES)
}

/// Decide one bounded maintenance step without touching SQLite.
///
/// Unknown room (`None`) never blocks a conversion on that filesystem
/// (statvfs unavailable), but a known short one always does. The temp
/// directory needs `live` bytes for VACUUM's transient copy.
pub fn plan_maintenance(
    space: &DbSpace,
    room: HostRoom,
    auto_attempts_left: u32,
) -> MaintenanceStep {
    let threshold = MIN_RECLAIM_BYTES.max(space.file_bytes().div_ceil(10));
    if space.auto_vacuum == AutoVacuum::Incremental && space.free_bytes() >= threshold {
        return MaintenanceStep::Incremental {
            pages: u32::try_from(space.freelist_count)
                .unwrap_or(u32::MAX)
                .min(INCREMENTAL_PAGES_PER_ROUND),
        };
    }
    if space.auto_vacuum == AutoVacuum::Incremental {
        return MaintenanceStep::Nothing;
    }
    if auto_attempts_left == 0 {
        return MaintenanceStep::Nothing;
    }
    if space.live_bytes() > AUTO_CONVERT_MAX_LIVE_BYTES {
        return MaintenanceStep::TooLargeForAuto {
            live_bytes: space.live_bytes(),
            free_bytes: space.free_bytes(),
        };
    }
    let need = conversion_needs_bytes(space);
    if let Some(free) = room.db_fs_free
        && free < need
    {
        return MaintenanceStep::LowDisk {
            need_bytes: need,
            free_bytes: free,
        };
    }
    if let Some(free) = room.tmp_free
        && free < space.live_bytes()
    {
        return MaintenanceStep::LowDisk {
            need_bytes: space.live_bytes(),
            free_bytes: free,
        };
    }
    MaintenanceStep::Convert
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{NotificationStore, WorktreeAuxStore};
    use rusqlite::Connection;

    fn temp_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::Builder::new().tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("state.db")).unwrap();
        (dir, db)
    }

    fn full_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::Builder::new().tempdir().unwrap();
        let path = dir.path().join("state.db");
        drop(Db::open_at(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA auto_vacuum=NONE; VACUUM; CREATE TABLE fixture(data BLOB);")
            .unwrap();
        drop(conn);
        let db = Db::open_at(&path).unwrap();
        (dir, db)
    }

    #[test]
    fn fresh_file_db_is_incremental() {
        let (_dir, db) = temp_db();
        assert_eq!(db.space().unwrap().auto_vacuum, AutoVacuum::Incremental);
    }

    #[test]
    fn convert_existing_full_db_to_incremental_shrinks_file() {
        let (_dir, db) = full_db();
        db.conn()
            .execute("INSERT INTO fixture(data) VALUES(zeroblob(2097152))", [])
            .unwrap();
        db.conn().execute("DELETE FROM fixture", []).unwrap();
        let before_pages = db.space().unwrap().page_count;
        let converted = db.convert_to_incremental(Duration::from_secs(1)).unwrap();
        assert_eq!(converted.after.auto_vacuum, AutoVacuum::Incremental);
        assert!(converted.after.page_count < before_pages);
    }

    #[test]
    fn incremental_vacuum_frees_pages_and_refuses_in_none_mode() {
        let (_dir, db) = temp_db();
        db.conn()
            .execute("CREATE TABLE fixture(data BLOB)", [])
            .unwrap();
        db.conn()
            .execute("INSERT INTO fixture(data) VALUES(zeroblob(2097152))", [])
            .unwrap();
        db.conn().execute("DELETE FROM fixture", []).unwrap();
        assert_eq!(db.incremental_vacuum(0).unwrap(), 0);
        // More than one page: a single-stepped pragma frees exactly one.
        assert!(db.incremental_vacuum(2048).unwrap() > 1);
        let (_dir, legacy) = full_db();
        assert!(matches!(
            legacy
                .incremental_vacuum(1)
                .unwrap_err()
                .downcast_ref::<VacuumError>(),
            Some(VacuumError::NotIncremental)
        ));
    }

    #[test]
    fn incremental_vacuum_counts_freed_pages_despite_concurrent_frees() {
        let (dir, db) = temp_db();
        db.conn()
            .execute("CREATE TABLE fixture(data BLOB)", [])
            .unwrap();
        db.conn()
            .execute("INSERT INTO fixture(data) VALUES(zeroblob(2097152))", [])
            .unwrap();
        // Start from an empty freelist so only the other writer adds pages.
        db.incremental_vacuum(u32::MAX).unwrap();
        assert_eq!(db.space().unwrap().freelist_count, 0);
        let other = Connection::open(dir.path().join("state.db")).unwrap();
        let freed = db
            .incremental_vacuum_then(2, || {
                other.execute("DELETE FROM fixture", []).unwrap();
            })
            .unwrap();
        // A freelist diff reads 0 before and hundreds after, saturating to 0.
        assert_eq!(freed, 2);
        assert!(db.space().unwrap().freelist_count > 0);
    }

    #[test]
    fn convert_reports_busy_when_another_connection_holds_the_write_lock() {
        let (dir, db) = full_db();
        let locker = Connection::open(dir.path().join("state.db")).unwrap();
        locker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let error = db
            .convert_to_incremental(Duration::from_millis(50))
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<VacuumError>(),
            Some(VacuumError::Busy)
        ));
        assert_eq!(db.space().unwrap().auto_vacuum, AutoVacuum::None);
        locker.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn pragma_modes_and_non_busy_errors_are_typed() {
        assert_eq!(AutoVacuum::from_pragma(0).unwrap(), AutoVacuum::None);
        assert_eq!(AutoVacuum::from_pragma(1).unwrap(), AutoVacuum::Full);
        assert_eq!(AutoVacuum::from_pragma(2).unwrap(), AutoVacuum::Incremental);
        assert!(AutoVacuum::from_pragma(3).is_err());
        let error = map_busy(SqlError::InvalidQuery);
        assert!(error.downcast_ref::<VacuumError>().is_none());
    }

    #[test]
    fn vacuum_error_display_and_conversion_mode_check_are_stable() {
        assert_eq!(VacuumError::Busy.to_string(), "database is busy");
        assert_eq!(
            VacuumError::NotIncremental.to_string(),
            "incremental vacuum requires auto_vacuum=INCREMENTAL"
        );
        let legacy = DbSpace {
            page_size: 4096,
            page_count: 1,
            freelist_count: 0,
            auto_vacuum: AutoVacuum::None,
        };
        assert!(
            ensure_incremental(legacy)
                .unwrap_err()
                .to_string()
                .contains("database conversion did not enable incremental auto-vacuum")
        );
    }

    #[test]
    fn maintain_executes_incremental_convert_and_large_steps() {
        let (_dir, db) = temp_db();
        // Schema migrations can leave free pages behind; start from none so the
        // step's reclaim count is about this call alone.
        db.incremental_vacuum(u32::MAX).unwrap();
        let incremental = db
            .maintain(2_000_000_000, MaintenanceStep::Incremental { pages: 1 })
            .unwrap();
        assert_eq!(incremental.reclaimed_pages, 0);
        let converted = db
            .maintain(2_000_000_000, MaintenanceStep::Convert)
            .unwrap();
        assert_eq!(
            converted.conversion.unwrap().after.auto_vacuum,
            AutoVacuum::Incremental
        );
        let large = db
            .maintain(
                2_000_000_000,
                MaintenanceStep::TooLargeForAuto {
                    live_bytes: 1,
                    free_bytes: 1,
                },
            )
            .unwrap();
        assert_eq!(large.reclaimed_pages, 0);
        assert!(large.conversion.is_none());
    }

    #[test]
    fn plan_maintenance_thresholds_and_caps() {
        let base = DbSpace {
            page_size: 4096,
            page_count: 65536,
            freelist_count: 0,
            auto_vacuum: AutoVacuum::None,
        };
        assert_eq!(base.live_bytes(), AUTO_CONVERT_MAX_LIVE_BYTES);
        assert_eq!(
            plan_maintenance(&base, HostRoom::default(), 1),
            MaintenanceStep::Convert
        );
        let too_large = DbSpace {
            page_count: base.page_count + 1,
            ..base
        };
        assert!(matches!(
            plan_maintenance(&too_large, HostRoom::default(), 1),
            MaintenanceStep::TooLargeForAuto { .. }
        ));
        assert_eq!(
            plan_maintenance(&base, HostRoom::default(), 0),
            MaintenanceStep::Nothing
        );
        let incremental = DbSpace {
            page_count: 20_000,
            freelist_count: 2048,
            auto_vacuum: AutoVacuum::Incremental,
            ..base
        };
        assert_eq!(
            plan_maintenance(&incremental, HostRoom::default(), 0),
            MaintenanceStep::Incremental { pages: 2048 }
        );
        let ten_percent = DbSpace {
            page_size: 100_000,
            page_count: 1000,
            freelist_count: 100,
            ..incremental
        };
        assert_eq!(
            plan_maintenance(&ten_percent, HostRoom::default(), 0),
            MaintenanceStep::Incremental { pages: 100 }
        );
        let below_ten_percent = DbSpace {
            freelist_count: 99,
            ..ten_percent
        };
        assert_eq!(
            plan_maintenance(&below_ten_percent, HostRoom::default(), 0),
            MaintenanceStep::Nothing
        );
        let eight_mib = DbSpace {
            page_count: 5000,
            freelist_count: 2048,
            ..incremental
        };
        assert_eq!(
            plan_maintenance(&eight_mib, HostRoom::default(), 0),
            MaintenanceStep::Incremental { pages: 2048 }
        );
        let below_eight_mib = DbSpace {
            freelist_count: 2047,
            ..eight_mib
        };
        assert_eq!(
            plan_maintenance(&below_eight_mib, HostRoom::default(), 0),
            MaintenanceStep::Nothing
        );
    }

    const MIB: u64 = 1024 * 1024;

    fn legacy_of(live_mib: u64) -> DbSpace {
        DbSpace {
            page_size: 4096,
            page_count: live_mib * MIB / 4096,
            freelist_count: 0,
            auto_vacuum: AutoVacuum::None,
        }
    }

    #[test]
    fn auto_convert_ceiling_is_256_mib() {
        assert_eq!(AUTO_CONVERT_MAX_LIVE_BYTES, 256 * MIB);
        assert_eq!(CONVERT_HEADROOM_BYTES, 64 * MIB);
        assert_eq!(INCREMENTAL_STEPS_PER_PASS, 16);
    }

    #[test]
    fn plan_maintenance_table_with_host_room() {
        let unknown = HostRoom::default();
        let plenty = HostRoom {
            db_fs_free: Some(10_000 * MIB),
            tmp_free: Some(10_000 * MIB),
        };
        // Legacy 200 MiB converts; 300 MiB asks for a manual vacuum.
        let legacy200 = legacy_of(200);
        assert_eq!(
            plan_maintenance(&legacy200, plenty, 1),
            MaintenanceStep::Convert
        );
        assert!(matches!(
            plan_maintenance(&legacy_of(300), plenty, 1),
            MaintenanceStep::TooLargeForAuto { live_bytes, .. } if live_bytes == 300 * MIB
        ));
        // Unknown room never blocks.
        assert_eq!(
            plan_maintenance(&legacy200, unknown, 1),
            MaintenanceStep::Convert
        );
        // The DB filesystem is short of 2x live + headroom.
        let need = conversion_needs_bytes(&legacy200);
        assert_eq!(need, 464 * MIB);
        let short = HostRoom {
            db_fs_free: Some(need - 1),
            tmp_free: None,
        };
        assert_eq!(
            plan_maintenance(&legacy200, short, 1),
            MaintenanceStep::LowDisk {
                need_bytes: need,
                free_bytes: need - 1
            }
        );
        let exact = HostRoom {
            db_fs_free: Some(need),
            tmp_free: None,
        };
        assert_eq!(
            plan_maintenance(&legacy200, exact, 1),
            MaintenanceStep::Convert
        );
        // The temp dir is short of live bytes.
        let tmp_short = HostRoom {
            db_fs_free: None,
            tmp_free: Some(200 * MIB - 1),
        };
        assert_eq!(
            plan_maintenance(&legacy200, tmp_short, 1),
            MaintenanceStep::LowDisk {
                need_bytes: 200 * MIB,
                free_bytes: 200 * MIB - 1
            }
        );
        // Attempts exhausted: nothing, even with room.
        assert_eq!(
            plan_maintenance(&legacy200, plenty, 0),
            MaintenanceStep::Nothing
        );
        // Incremental: below threshold nothing; above, pages capped. Room is
        // irrelevant to an incremental step.
        let incremental = DbSpace {
            page_size: 4096,
            page_count: 100_000,
            freelist_count: 1000,
            auto_vacuum: AutoVacuum::Incremental,
        };
        assert_eq!(
            plan_maintenance(&incremental, short, 1),
            MaintenanceStep::Nothing
        );
        let reclaimable = DbSpace {
            freelist_count: 50_000,
            ..incremental
        };
        assert_eq!(
            plan_maintenance(&reclaimable, short, 1),
            MaintenanceStep::Incremental {
                pages: INCREMENTAL_PAGES_PER_ROUND
            }
        );
    }

    #[test]
    fn conversion_needs_twice_live_plus_headroom() {
        let space = legacy_of(10);
        assert_eq!(
            conversion_needs_bytes(&space),
            20 * MIB + CONVERT_HEADROOM_BYTES
        );
        let huge = DbSpace {
            page_size: u64::MAX,
            page_count: 2,
            ..space
        };
        assert_eq!(conversion_needs_bytes(&huge), u64::MAX);
    }

    #[test]
    fn fresh_open_at_database_reports_incremental_auto_vacuum() {
        // Pins the fresh-database `auto_vacuum=INCREMENTAL` set in db.rs.
        let dir = tempfile::Builder::new().tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("fresh.db")).unwrap();
        assert_eq!(db.space().unwrap().auto_vacuum, AutoVacuum::Incremental);
    }

    #[test]
    fn checkpoint_truncate_empties_the_wal() {
        let dir = tempfile::Builder::new().tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = Db::open_at(&path).unwrap();
        db.conn()
            .execute_batch(
                "PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE wal_fixture(data BLOB);
                 INSERT INTO wal_fixture(data) VALUES(zeroblob(262144));",
            )
            .unwrap();
        let wal = dir.path().join("state.db-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);
        assert!(db.checkpoint_truncate().unwrap());
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
    }

    #[test]
    fn checkpoint_truncate_falls_back_to_passive_when_a_reader_pins_the_wal() {
        let dir = tempfile::Builder::new().tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = Db::open_at(&path).unwrap();
        db.conn()
            .execute_batch(
                "PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE wal_fixture(data BLOB);
                 INSERT INTO wal_fixture(data) VALUES(zeroblob(65536));",
            )
            .unwrap();
        db.conn().busy_timeout(Duration::from_millis(10)).unwrap();
        let reader = Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM wal_fixture;")
            .unwrap();
        db.conn()
            .execute("INSERT INTO wal_fixture(data) VALUES(zeroblob(65536))", [])
            .unwrap();
        assert!(!db.checkpoint_truncate().unwrap());
        reader.execute_batch("COMMIT").unwrap();
        restore_busy_timeout(db.conn(), Some(5000));
    }

    #[test]
    fn vacuum_helpers_preserve_the_connections_busy_timeout() {
        let dir = tempfile::Builder::new().tempdir().unwrap();
        let path = dir.path().join("state.db");
        let db = Db::open_at_with_busy_timeout(&path, Duration::from_millis(1234)).unwrap();
        db.convert_to_incremental(Duration::from_millis(250))
            .unwrap();
        let after_convert: i64 = db
            .conn()
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(after_convert, 1234);
        db.checkpoint_truncate().unwrap();
        let after_checkpoint: i64 = db
            .conn()
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(after_checkpoint, 1234);
    }

    #[test]
    fn maintain_prunes_old_read_notifications_and_keeps_unread() {
        let (_dir, db) = temp_db();
        let now = 2_000_000_000;
        db.conn().execute("INSERT INTO notifications(kind,issue_id,message,created_at_ms,read,worktree_path) VALUES('old','1','old',?1,1,'')", [now - NOTIFICATION_READ_RETENTION_SECS - 1]).unwrap();
        db.conn().execute("INSERT INTO notifications(kind,issue_id,message,created_at_ms,read,worktree_path) VALUES('unread','2','unread',?1,0,'')", [now - NOTIFICATION_READ_RETENTION_SECS - 1]).unwrap();
        assert_eq!(db.expired_read_notification_count(now).unwrap(), 1);
        let report = db.maintain(now, MaintenanceStep::Nothing).unwrap();
        assert_eq!(report.pruned_notifications, 1);
        assert_eq!(db.expired_read_notification_count(now).unwrap(), 0);
        let remaining: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM notifications", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 1);
    }

    #[test]
    fn maintain_expires_week_old_unread_failures_and_prunes_expired_ones() {
        let (_dir, db) = temp_db();
        let now = 2_000_000_000;
        let expired = now - NOTIFICATION_READ_RETENTION_SECS - 1;
        let stale = now - crate::attention::FAILURE_ATTENTION_TTL_SECS - 1;
        let recent = now - 60;
        db.conn()
            .execute(
                "INSERT INTO notifications(kind,issue_id,message,created_at_ms,read,worktree_path) \
                 VALUES('process_failed','expired','m',?1,0,''), \
                       ('agent_failed','stale','m',?2,0,''), \
                       ('test_failed','recent','m',?3,0,''), \
                       ('fixture','other','m',?1,0,'')",
                params![expired, stale, recent],
            )
            .unwrap();
        let report = db.maintain(now, MaintenanceStep::Nothing).unwrap();
        assert_eq!(report.pruned_notifications, 1);
        let mut stmt = db
            .conn()
            .prepare("SELECT issue_id, read FROM notifications ORDER BY issue_id")
            .unwrap();
        let rows: Vec<(String, i64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("other".to_owned(), 0),
                ("recent".to_owned(), 0),
                ("stale".to_owned(), 1),
            ]
        );
    }

    #[test]
    fn maintain_expires_unread_failures_before_pruning_read_rows() {
        let (_dir, db) = temp_db();
        let now = 2_000_000_000;
        let old = now - NOTIFICATION_READ_RETENTION_SECS - 1;
        let recent = now - crate::attention::FAILURE_ATTENTION_TTL_SECS - 1;
        for (kind, created) in [
            ("process_failed", old),
            ("process_failed", recent),
            ("unread", old),
        ] {
            db.conn()
                .execute(
                    "INSERT INTO notifications(kind,issue_id,message,created_at_ms,read,worktree_path) \
                     VALUES(?1,'1','m',?2,0,'')",
                    params![kind, created],
                )
                .unwrap();
        }
        assert_eq!(db.expired_read_notification_count(now).unwrap(), 1);
        let report = db.maintain(now, MaintenanceStep::Nothing).unwrap();
        assert_eq!(report.pruned_notifications, 1);
        let remaining: Vec<(String, i64)> = db
            .conn()
            .prepare("SELECT kind, read FROM notifications ORDER BY id")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            remaining,
            vec![
                ("process_failed".to_string(), 1),
                ("unread".to_string(), 0),
            ]
        );
    }

    #[test]
    fn expired_count_includes_unread_failures_the_startup_prune_deletes() {
        let (_dir, db) = temp_db();
        let now = crate::util::now();
        let old = now - NOTIFICATION_READ_RETENTION_SECS - 3600;
        for (kind, read) in [
            ("old", 1),
            ("process_failed", 0),
            ("unread", 0),
            ("agent_failed", 2),
        ] {
            db.conn().execute("INSERT INTO notifications(kind,issue_id,message,created_at_ms,read,worktree_path) VALUES(?1,'1','m',?2,?3,'')", params![kind, old, read]).unwrap();
        }
        let counted = db.expired_read_notification_count(now).unwrap();
        // The startup prune deletes the same rows.
        let pruned = db
            .prune_notifications(NOTIFICATION_READ_RETENTION_SECS)
            .unwrap();
        assert_eq!(pruned, 2);
        assert_eq!(counted, pruned);
        let unread_invalid_read: i64 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM notifications WHERE kind='agent_failed' AND read=2",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unread_invalid_read, 1);
    }

    fn notification(db: &Db, issue: &str, worktree: &str, read: i64, created: i64) {
        db.conn()
            .execute(
                "INSERT INTO notifications(kind,issue_id,message,created_at_ms,read,worktree_path) \
             VALUES('fixture',?1,'fixture',?2,?3,?4)",
                params![issue, created, read, worktree],
            )
            .unwrap();
    }

    #[test]
    fn removed_worktree_read_notifications_prune_and_unread_survive() {
        let (dir, db) = temp_db();
        let gone = dir.path().join("gone").to_string_lossy().into_owned();
        let registered = dir.path().join("registered").to_string_lossy().into_owned();
        let ancestor = dir.path().join("ancestor").to_string_lossy().into_owned();
        let registered_child = format!("{ancestor}/child");
        let existing = dir.path().join("existing");
        std::fs::create_dir(&existing).unwrap();
        let existing = existing.to_string_lossy().into_owned();
        db.conn()
            .execute(
                "INSERT INTO worktrees(worktree,repo_path,location) VALUES(?1,?2,'local')",
                params![registered, registered],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO worktrees(worktree,repo_path,location) VALUES(?1,?2,'remote')",
                params![registered_child, registered],
            )
            .unwrap();
        let now = 2_000_000_000;
        notification(&db, "read-gone", &gone, 1, now);
        notification(&db, "unread-gone", &gone, 0, now);
        notification(&db, "registered", &registered, 1, now);
        notification(&db, "existing", &existing, 1, now);
        notification(&db, "ancestor", &ancestor, 1, now);
        notification(&db, "empty", "", 1, now);

        assert_eq!(db.prune_removed_worktree_rows(0).unwrap(), (0, 0));
        let (removed_notifications, removed_links) = db
            .prune_removed_worktree_rows(ORPHAN_CACHE_SWEEP_MAX_KEYS)
            .unwrap();
        assert_eq!((removed_notifications, removed_links), (1, 0));
        let unread: i64 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM notifications WHERE issue_id='unread-gone'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unread, 1);
        let retained_read: i64 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM notifications WHERE read=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained_read, 4);
    }

    #[test]
    fn unread_removed_notification_is_pruned_once_read() {
        let (dir, db) = temp_db();
        let gone = dir.path().join("gone").to_string_lossy().into_owned();
        notification(&db, "unread", &gone, 0, 2_000_000_000);
        assert_eq!(db.prune_removed_worktree_rows(8).unwrap(), (0, 0));
        db.conn()
            .execute(
                "UPDATE notifications SET read=1 WHERE issue_id='unread'",
                [],
            )
            .unwrap();
        assert_eq!(db.prune_removed_worktree_rows(8).unwrap(), (1, 0));
    }

    #[test]
    fn issue_links_of_removed_worktrees_are_pruned() {
        let (dir, db) = temp_db();
        let gone = dir.path().join("gone").to_string_lossy().into_owned();
        let registered = dir.path().join("registered").to_string_lossy().into_owned();
        let remote = dir.path().join("remote").to_string_lossy().into_owned();
        let existing = dir.path().join("existing");
        std::fs::create_dir(&existing).unwrap();
        let existing = existing.to_string_lossy().into_owned();
        db.conn()
            .execute(
                "INSERT INTO worktrees(worktree,location) VALUES(?1,'local'),(?2,'remote')",
                params![registered, remote],
            )
            .unwrap();
        for (path, id) in [
            (&gone, "gone"),
            (&registered, "registered"),
            (&remote, "remote"),
            (&existing, "existing"),
        ] {
            db.conn()
                .execute(
                    "INSERT INTO issue_links(worktree_path,issue_id,linked_at) VALUES(?1,?2,1)",
                    params![path, id],
                )
                .unwrap();
        }
        assert_eq!(db.prune_removed_worktree_rows(8).unwrap(), (0, 1));
        let count: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM issue_links", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 3);
    }

    fn merge_events(db: &Db, worktree: &str, keep_row: bool) {
        db.enqueue_merge(worktree, "feature", "main").unwrap();
        db.update_merge_status(worktree, "deferred", None, None, None)
            .unwrap();
        assert_eq!(
            db.retry_held_merge_entry(worktree).unwrap(),
            crate::store::MergeRetryOutcome::Rearmed
        );
        if !keep_row {
            db.remove_merge_entry(worktree).unwrap();
        }
    }

    #[test]
    fn merge_events_of_removed_unqueued_worktrees_are_pruned() {
        let (dir, db) = temp_db();
        let gone = dir.path().join("gone").to_string_lossy().into_owned();
        let queued = dir.path().join("queued").to_string_lossy().into_owned();
        let registered = dir.path().join("registered").to_string_lossy().into_owned();
        let existing_path = dir.path().join("existing");
        std::fs::create_dir(&existing_path).unwrap();
        let existing = existing_path.to_string_lossy().into_owned();
        let ancestor = dir.path().join("ancestor").to_string_lossy().into_owned();
        let descendant_registration = format!("{ancestor}/registered-child");
        db.conn()
            .execute(
                "INSERT INTO worktrees(worktree,location) VALUES(?1,'local'),(?2,'local')",
                params![registered, descendant_registration],
            )
            .unwrap();
        for (path, keep_row) in [
            (gone.as_str(), false),
            (queued.as_str(), true),
            (registered.as_str(), false),
            (existing.as_str(), false),
            (ancestor.as_str(), false),
        ] {
            merge_events(&db, path, keep_row);
        }

        assert_eq!(db.prune_removed_merge_events(0).unwrap(), 0);
        assert_eq!(db.prune_removed_merge_events(8).unwrap(), 2);
        assert!(db.merge_queue_events(&gone, 10).unwrap().is_empty());
        assert_eq!(db.merge_queue_events(&queued, 10).unwrap().len(), 1);
        assert_eq!(db.merge_queue_events(&registered, 10).unwrap().len(), 2);
        assert_eq!(db.merge_queue_events(&existing, 10).unwrap().len(), 2);
        assert_eq!(db.merge_queue_events(&ancestor, 10).unwrap().len(), 2);
    }

    #[test]
    fn merge_event_sweep_respects_max_keys() {
        let (dir, db) = temp_db();
        let paths = ["gone-a", "gone-b", "gone-c"]
            .map(|name| dir.path().join(name).to_string_lossy().into_owned());
        for path in &paths {
            merge_events(&db, path, false);
        }

        assert_eq!(db.prune_removed_merge_events(2).unwrap(), 4);
        assert_eq!(
            paths
                .iter()
                .filter(|path| db.merge_queue_events(path, 10).unwrap().is_empty())
                .count(),
            2
        );
        assert_eq!(db.prune_removed_merge_events(2).unwrap(), 2);
        assert!(
            paths
                .iter()
                .all(|path| db.merge_queue_events(path, 10).unwrap().is_empty())
        );
    }

    #[test]
    fn removed_root_sweeps_recheck_registry_once_in_one_transaction() {
        use rusqlite::hooks::{AuthAction, Authorization};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (dir, mut db) = temp_db();
        for index in 0..3 {
            let gone = dir
                .path()
                .join(format!("gone-{index}"))
                .to_string_lossy()
                .into_owned();
            notification(&db, &format!("read-{index}"), &gone, 1, 1);
            merge_events(&db, &gone, false);
        }
        let registry_reads = Arc::new(AtomicUsize::new(0));
        let reads = Arc::clone(&registry_reads);
        db.conn_mut()
            .authorizer(Some(move |context: rusqlite::hooks::AuthContext<'_>| {
                if let AuthAction::Read { table_name, .. } = context.action
                    && (table_name == "worktrees" || table_name == "workspaces")
                {
                    reads.fetch_add(1, Ordering::SeqCst);
                }
                Authorization::Allow
            }))
            .unwrap();
        let commits = Arc::new(AtomicUsize::new(0));
        let commit_count = Arc::clone(&commits);
        db.conn_mut()
            .commit_hook(Some(move || {
                commit_count.fetch_add(1, Ordering::SeqCst);
                false
            }))
            .unwrap();
        drop(registered_roots(db.conn()).unwrap());
        let baseline_reads = registry_reads.swap(0, Ordering::SeqCst);
        assert!(baseline_reads > 0);
        commits.swap(0, Ordering::SeqCst);

        assert_eq!(
            db.prune_removed_worktree_rows(ORPHAN_CACHE_SWEEP_MAX_KEYS)
                .unwrap(),
            (3, 0)
        );
        assert_eq!(commits.swap(0, Ordering::SeqCst), 1);
        let sweep_reads = registry_reads.swap(0, Ordering::SeqCst);
        assert!(
            sweep_reads <= baseline_reads * 2,
            "row sweep read the worktree registry {sweep_reads} vs baseline {baseline_reads}"
        );

        assert_eq!(
            db.prune_removed_merge_events(ORPHAN_CACHE_SWEEP_MAX_KEYS)
                .unwrap(),
            6
        );
        assert_eq!(commits.swap(0, Ordering::SeqCst), 1);
        let merge_reads = registry_reads.swap(0, Ordering::SeqCst);
        assert!(
            merge_reads <= baseline_reads * 2,
            "merge sweep read the worktree registry {merge_reads} vs baseline {baseline_reads}"
        );
    }

    #[test]
    fn removed_root_sweeps_skip_registry_reads_without_candidates() {
        use rusqlite::hooks::{AuthAction, Authorization};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_dir, mut db) = temp_db();
        let registry_reads = Arc::new(AtomicUsize::new(0));
        let reads = Arc::clone(&registry_reads);
        db.conn_mut()
            .authorizer(Some(move |context: rusqlite::hooks::AuthContext<'_>| {
                if let AuthAction::Read { table_name, .. } = context.action
                    && (table_name == "worktrees" || table_name == "workspaces")
                {
                    reads.fetch_add(1, Ordering::SeqCst);
                }
                Authorization::Allow
            }))
            .unwrap();

        assert_eq!(
            db.prune_removed_worktree_rows(ORPHAN_CACHE_SWEEP_MAX_KEYS)
                .unwrap(),
            (0, 0)
        );
        assert_eq!(registry_reads.load(Ordering::SeqCst), 0);
        assert_eq!(
            db.prune_removed_merge_events(ORPHAN_CACHE_SWEEP_MAX_KEYS)
                .unwrap(),
            0
        );
        assert_eq!(registry_reads.load(Ordering::SeqCst), 0);
    }

    fn dispatch(
        db: &Db,
        worktree: &str,
        status: &str,
        dispatched: i64,
        changed: Option<i64>,
        task_kind: Option<&str>,
        parent_id: Option<i64>,
    ) -> i64 {
        db.conn().execute(
            "INSERT INTO agent_dispatches(issue_id,worktree_path,agent_name,dispatched_at_ms,status,status_changed_at_ms,task_kind,parent_id) \
             VALUES(?1,?2,'fixture',?3,?4,?5,?6,?7)",
            params![worktree, worktree, dispatched, status, changed, task_kind, parent_id],
        ).unwrap();
        db.conn().last_insert_rowid()
    }

    #[test]
    fn terminal_dispatch_retention_is_ninety_days() {
        let (_dir, db) = temp_db();
        let now = 2_000_000_000_000_i64;
        let old = now - 200 * 24 * 60 * 60 * 1000;
        let done_old = dispatch(&db, "/gone/old", "done", old, None, None, None);
        let done_89 = dispatch(
            &db,
            "/gone/recent",
            "done",
            now - 89 * 24 * 60 * 60 * 1000,
            None,
            None,
            None,
        );
        for status in ["running", "queued", "waiting_human", "pr_open", "unknown"] {
            dispatch(
                &db,
                &format!("/gone/{status}"),
                status,
                old,
                None,
                None,
                None,
            );
        }
        let changed_recent = dispatch(
            &db,
            "/gone/changed",
            "done",
            old,
            Some(now - 10 * 24 * 60 * 60 * 1000),
            None,
            None,
        );
        assert_eq!(db.prune_terminal_dispatches(now).unwrap(), 1);
        assert!(db.get_dispatch(done_old).unwrap().is_none());
        assert!(db.get_dispatch(done_89).unwrap().is_some());
        assert!(db.get_dispatch(changed_recent).unwrap().is_some());
        let remaining: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM agent_dispatches", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(remaining, 7);
    }

    #[test]
    fn pruned_dispatch_takes_notes_and_validations() {
        let (_dir, db) = temp_db();
        let now = 2_000_000_000_000_i64;
        let old = now - 91 * 24 * 60 * 60 * 1000;
        let expired = dispatch(&db, "/gone/expired", "failed", old, None, None, None);
        db.conn()
            .execute(
                "INSERT INTO worktrees(worktree) VALUES('/registered/retained')",
                [],
            )
            .unwrap();
        let retained = dispatch(&db, "/registered/retained", "failed", old, None, None, None);
        db.conn().execute("INSERT INTO agent_dispatch_notes(dispatch_id,created_at_ms,text) VALUES(?1,1,'note'),(?2,1,'note')", params![expired, retained]).unwrap();
        db.conn().execute("INSERT INTO pipeline_validations(dispatch_id,task,commit_sha,class,ran_at_ms) VALUES(?1,'task','sha','class',1),(?2,'task','sha','class',1)", params![expired, retained]).unwrap();
        assert_eq!(db.prune_terminal_dispatches(now).unwrap(), 1);
        let notes: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM agent_dispatch_notes", [], |row| {
                row.get(0)
            })
            .unwrap();
        let validations: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM pipeline_validations", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!((notes, validations), (1, 1));
    }

    #[test]
    fn pruned_dispatch_takes_gate_attestations() {
        let (_dir, db) = temp_db();
        let now = 2_000_000_000_000_i64;
        let old = now - 91 * 24 * 60 * 60 * 1000;
        let expired = dispatch(&db, "/gone/expired-gate", "failed", old, None, None, None);
        db.conn()
            .execute(
                "INSERT INTO worktrees(worktree) VALUES('/registered/retained-gate')",
                [],
            )
            .unwrap();
        let retained = dispatch(
            &db,
            "/registered/retained-gate",
            "failed",
            old,
            None,
            None,
            None,
        );
        for id in [expired, retained] {
            db.conn().execute("INSERT INTO pipeline_gate_attestations(dispatch_id,repo,worktree,branch_ref,commit_oid,tree_oid,command,started_ms,ended_ms,outcome,log_path,runner) VALUES(?1,'/repo/.git','/wt','refs/heads/x',?2,?3,'gate',1,2,'passed','/log','lead_runner')", params![id, "a".repeat(40), "b".repeat(40)]).unwrap();
        }
        assert_eq!(db.prune_terminal_dispatches(now).unwrap(), 1);
        let rows: Vec<i64> = db
            .conn()
            .prepare("SELECT dispatch_id FROM pipeline_gate_attestations ORDER BY dispatch_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows, vec![retained]);
    }

    #[test]
    fn pruned_dispatch_takes_capabilities() {
        let (_dir, db) = temp_db();
        let now = 2_000_000_000_000_i64;
        let old = now - 91 * 24 * 60 * 60 * 1000;
        let expired = dispatch(&db, "/gone/expired-cap", "done", old, None, None, None);
        db.conn()
            .execute(
                "INSERT INTO worktrees(worktree) VALUES('/registered/retained-cap')",
                [],
            )
            .unwrap();
        let retained = dispatch(
            &db,
            "/registered/retained-cap",
            "done",
            old,
            None,
            None,
            None,
        );
        for id in [expired, retained] {
            db.conn().execute("INSERT INTO dispatch_capabilities(token_sha256,dispatch_id,session_id,run_gen,verbs,created_at_ms,expires_at_ms) VALUES(?1,?2,'s',0,'report',1,2)", params![format!("token-{id}"), id]).unwrap();
        }
        db.conn().execute("INSERT INTO dispatch_capabilities(token_sha256,dispatch_id,session_id,run_gen,verbs,created_at_ms,expires_at_ms) VALUES('orphan-capability',999999,'s',0,'report',1,2)", []).unwrap();
        assert_eq!(db.prune_terminal_dispatches(now).unwrap(), 1);
        let rows: Vec<i64> = db
            .conn()
            .prepare("SELECT dispatch_id FROM dispatch_capabilities ORDER BY dispatch_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows, vec![retained]);
        db.conn().execute("INSERT INTO dispatch_capabilities(token_sha256,dispatch_id,session_id,run_gen,verbs,created_at_ms,expires_at_ms) VALUES('second-orphan-capability',999998,'s',0,'report',1,2)", []).unwrap();
        assert_eq!(db.prune_terminal_dispatches(now).unwrap(), 0);
        let orphan_count: i64 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM dispatch_capabilities WHERE dispatch_id=999998",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(orphan_count, 0);
    }

    #[test]
    fn dispatch_retention_keeps_referenced_rows() {
        let (_dir, db) = temp_db();
        let now = 2_000_000_000_000_i64;
        let old = now - 91 * 24 * 60 * 60 * 1000;
        let registered_path = "/registered/wt";
        db.conn()
            .execute(
                "INSERT INTO worktrees(worktree) VALUES(?1)",
                [registered_path],
            )
            .unwrap();
        let registered = dispatch(&db, registered_path, "done", old, None, None, None);
        let autopilot = dispatch(&db, "/gone/autopilot", "done", old, None, None, None);
        db.conn().execute("INSERT INTO autopilot_runs(provider,account,issue_id,repo_root,state,dispatch_id,created_at,updated_at) VALUES('p','a','i','/repo','working',?1,1,1)", [autopilot]).unwrap();
        let parent = dispatch(&db, "/gone/parent", "done", old, None, None, None);
        dispatch(&db, "/gone/child", "running", old, None, None, Some(parent));
        let review = dispatch(&db, "/gone/review", "done", old, None, Some("review"), None);
        assert_eq!(db.prune_terminal_dispatches(now).unwrap(), 0);
        for id in [registered, autopilot, parent, review] {
            assert!(db.get_dispatch(id).unwrap().is_some());
        }
    }

    #[test]
    fn dispatch_retention_preserves_keep_rows() {
        let (_dir, db) = temp_db();
        let now = 2_000_000_000_000_i64;
        let old = now - 91 * 24 * 60 * 60 * 1000;
        let kept = dispatch(&db, "/gone/kept", "keep", old, None, None, None);
        let done = dispatch(&db, "/gone/done", "done", old, None, None, None);
        assert_eq!(db.prune_terminal_dispatches(now).unwrap(), 1);
        assert!(db.get_dispatch(kept).unwrap().is_some());
        assert!(db.get_dispatch(done).unwrap().is_none());
    }

    #[test]
    fn terminal_dispatch_status_coverage_is_exhaustive() {
        let statuses = TERMINAL_DISPATCH_STATUSES.map(AgentDispatchStatus::as_str);
        assert_eq!(
            statuses,
            [
                "merged",
                "landed",
                "superseded",
                "abandoned",
                "keep",
                "done",
                "failed"
            ]
        );
        let all_statuses = [
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Spawning,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::WaitingHuman,
            AgentDispatchStatus::PrOpen,
            AgentDispatchStatus::Merged,
            AgentDispatchStatus::Landed,
            AgentDispatchStatus::Superseded,
            AgentDispatchStatus::Abandoned,
            AgentDispatchStatus::Keep,
            AgentDispatchStatus::Done,
            AgentDispatchStatus::Failed,
            AgentDispatchStatus::Unknown,
        ];
        let terminal_statuses: Vec<_> = all_statuses
            .into_iter()
            .filter(|status| status.is_terminal())
            .collect();
        assert_eq!(terminal_statuses, TERMINAL_DISPATCH_STATUSES);
        for status in all_statuses {
            let exhaustive_terminal = match status {
                AgentDispatchStatus::Merged
                | AgentDispatchStatus::Landed
                | AgentDispatchStatus::Superseded
                | AgentDispatchStatus::Abandoned
                | AgentDispatchStatus::Keep
                | AgentDispatchStatus::Done
                | AgentDispatchStatus::Failed => true,
                AgentDispatchStatus::Queued
                | AgentDispatchStatus::Spawning
                | AgentDispatchStatus::Running
                | AgentDispatchStatus::WaitingHuman
                | AgentDispatchStatus::PrOpen
                | AgentDispatchStatus::Unknown => false,
            };
            assert_eq!(status.is_terminal(), exhaustive_terminal);
        }
    }

    #[test]
    fn terminal_dispatch_retention_keeps_all_ancestors_of_non_candidate_child() {
        let (_dir, db) = temp_db();
        let now = 2_000_000_000_000_i64;
        let old = now - 91 * 24 * 60 * 60 * 1000;
        let grandparent = dispatch(&db, "/gone/grandparent", "done", old, None, None, None);
        let parent = dispatch(
            &db,
            "/gone/parent",
            "done",
            old,
            None,
            None,
            Some(grandparent),
        );
        let child = dispatch(&db, "/gone/child", "running", old, None, None, Some(parent));

        assert_eq!(db.prune_terminal_dispatches(now).unwrap(), 0);
        for id in [grandparent, parent, child] {
            assert!(db.get_dispatch(id).unwrap().is_some());
        }
    }

    #[test]
    fn terminal_dispatch_sweep_skips_child_scan_when_nothing_expired() {
        use rusqlite::hooks::{AuthAction, Authorization};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_dir, mut db) = temp_db();
        let now = 2_000_000_000_000_i64;
        let parent = dispatch(&db, "/gone/recent-parent", "done", now, None, None, None);
        dispatch(
            &db,
            "/gone/recent-child",
            "done",
            now,
            None,
            None,
            Some(parent),
        );
        let parent_reads = Arc::new(AtomicUsize::new(0));
        let reads = Arc::clone(&parent_reads);
        db.conn_mut()
            .authorizer(Some(move |context: rusqlite::hooks::AuthContext<'_>| {
                if let AuthAction::Read {
                    table_name,
                    column_name,
                } = context.action
                    && table_name == "agent_dispatches"
                    && column_name == "parent_id"
                {
                    reads.fetch_add(1, Ordering::SeqCst);
                }
                Authorization::Allow
            }))
            .unwrap();
        assert_eq!(db.prune_terminal_dispatches(now).unwrap(), 0);
        assert_eq!(parent_reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn terminal_dispatch_sweep_prepares_row_deletes_once() {
        use rusqlite::hooks::{AuthAction, Authorization};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_dir, mut db) = temp_db();
        let now = 2_000_000_000_000_i64;
        let old = now - 91 * 24 * 60 * 60 * 1000;
        for index in 0..4 {
            dispatch(
                &db,
                &format!("/gone/expired-{index}"),
                "done",
                old,
                None,
                None,
                None,
            );
        }
        let note_deletes = Arc::new(AtomicUsize::new(0));
        let deletes = Arc::clone(&note_deletes);
        db.conn_mut()
            .authorizer(Some(move |context: rusqlite::hooks::AuthContext<'_>| {
                if let AuthAction::Delete { table_name } = context.action
                    && table_name == "agent_dispatch_notes"
                {
                    deletes.fetch_add(1, Ordering::SeqCst);
                }
                Authorization::Allow
            }))
            .unwrap();
        assert_eq!(db.prune_terminal_dispatches(now).unwrap(), 4);
        assert!(note_deletes.load(Ordering::SeqCst) < 4);
    }

    #[test]
    fn maintain_classifies_busy_as_vacuum_busy_smoke() {
        let (dir, db) = temp_db();
        db.conn().busy_timeout(Duration::from_millis(10)).unwrap();
        let locker = Connection::open(dir.path().join("state.db")).unwrap();
        locker.execute_batch("BEGIN IMMEDIATE").unwrap();
        // The initial notification retention write needs the write lock, so this
        // is a general busy-classification smoke test. The helper regression below
        // specifically exercises the anyhow-wrapped transaction error.
        let result = db.maintain(2_000_000_000, MaintenanceStep::Nothing);
        assert!(matches!(
            result,
            Err(error) if matches!(error.downcast_ref::<VacuumError>(), Some(VacuumError::Busy))
        ));
        locker.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn anyhow_wrapped_sqlite_busy_is_classified() {
        let (dir, db) = temp_db();
        db.conn().busy_timeout(Duration::from_millis(10)).unwrap();
        let gone = dir.path().join("gone").to_string_lossy().into_owned();
        notification(&db, "gone", &gone, 1, 2_000_000_000);
        let locker = Connection::open(dir.path().join("state.db")).unwrap();
        locker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let error = db.prune_removed_worktree_rows(1).unwrap_err();
        let error = map_busy_any(error);
        assert!(matches!(
            error.downcast_ref::<VacuumError>(),
            Some(VacuumError::Busy)
        ));
        locker.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn maintain_reports_retention_counts() {
        let (dir, db) = temp_db();
        let now = 2_000_000_000_i64;
        let gone = dir.path().join("gone").to_string_lossy().into_owned();
        notification(&db, "read", &gone, 1, now);
        db.conn()
            .execute(
                "INSERT INTO issue_links(worktree_path,issue_id,linked_at) VALUES(?1,'issue',1)",
                [&gone],
            )
            .unwrap();
        dispatch(
            &db,
            "/gone/dispatch",
            "done",
            now * 1000 - 91 * 24 * 60 * 60 * 1000,
            None,
            None,
            None,
        );
        merge_events(&db, &gone, false);
        let report = db.maintain(now, MaintenanceStep::Nothing).unwrap();
        assert_eq!(report.pruned_removed_notifications, 1);
        assert_eq!(report.pruned_issue_links, 1);
        assert_eq!(report.pruned_dispatches, 1);
        assert_eq!(report.pruned_merge_events, 2);
    }

    #[test]
    fn notification_retention_constant_is_thirty_days() {
        assert_eq!(NOTIFICATION_READ_RETENTION_SECS, 30 * 24 * 60 * 60);
    }
}
