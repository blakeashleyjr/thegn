//! v52: the calendar cache — `calendar_events` (per-account events) and
//! `calendar_sync` (per-account cursor + last-fetch bookkeeping). SQLite impl
//! of [`crate::store::CalendarStore`].
//!
//! Row-per-event rather than one JSON blob per account, deliberately departing
//! from the `pr_cache`/`issue_cache` shape:
//!
//! 1. an incremental sync delivers deltas and tombstones, and a blob would
//!    force a full refetch to apply a single deletion;
//! 2. showing one month should not deserialize a year of events;
//! 3. a "next event" bar widget wants one indexed row, not a whole calendar.

use std::fmt::Write as _;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::db::Db;
use crate::store::{
    CalendarCancellation, CalendarCursor, CalendarDiagnosticCounts, CalendarDiagnosticsRow,
    CalendarPageApplied, CalendarPageWrite, CalendarRow, CalendarStore, CalendarSyncRow,
    CalendarTombstones, EmptySnapshot,
};
use crate::util;

/// Create the calendar cache tables. Schema v84 rebuilds the calendar key to
/// include the recurrence instance id.
pub(crate) fn migrate_v52(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS calendar_events (
            account    TEXT NOT NULL,
            uid        TEXT NOT NULL,
            calendar   TEXT NOT NULL DEFAULT '',
            start_ms   INTEGER NOT NULL,
            end_ms     INTEGER NOT NULL,
            recurring  INTEGER NOT NULL DEFAULT 0,
            json       TEXT NOT NULL,
            fetched_at INTEGER NOT NULL,
            PRIMARY KEY (account, uid)
        );
        CREATE INDEX IF NOT EXISTS calendar_events_span
            ON calendar_events(start_ms, end_ms);
        CREATE INDEX IF NOT EXISTS calendar_events_recurring
            ON calendar_events(recurring);

        CREATE TABLE IF NOT EXISTS calendar_sync (
            account         TEXT PRIMARY KEY,
            provider        TEXT NOT NULL DEFAULT '',
            sync_token      TEXT NOT NULL DEFAULT '',
            fetched_at      INTEGER NOT NULL DEFAULT 0,
            last_error      TEXT NOT NULL DEFAULT '',
            horizon_from_ms INTEGER NOT NULL DEFAULT 0,
            horizon_to_ms   INTEGER NOT NULL DEFAULT 0
        );
        "#,
    )?;
    Ok(())
}

impl CalendarStore for Db {
    fn get_calendar_events(
        &self,
        from_ms: i64,
        to_ms: i64,
        accounts: &[String],
    ) -> Result<Vec<(String, String)>> {
        // `recurring = 1 OR overlaps` keeps the range query honest: a weekly
        // master from two years ago still produces occurrences in this month,
        // so it must be loaded and expanded even though its own span misses.
        // Bounded in practice — masters are a small fraction of rows.
        let mut sql = String::from(
            "SELECT account, json FROM calendar_events \
             WHERE (recurring = 1 OR rid <> '' OR (start_ms < ?1 AND end_ms > ?2))",
        );
        if !accounts.is_empty() {
            sql.push_str(" AND account IN (");
            for i in 0..accounts.len() {
                if i > 0 {
                    sql.push(',');
                }
                // Bound parameters start after the two span placeholders.
                write!(sql, "?{}", i + 3).expect("writing to String cannot fail");
            }
            sql.push(')');
        }
        sql.push_str(" ORDER BY start_ms, uid, rid");

        let mut stmt = self.conn().prepare(&sql)?;
        let mut binds: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(to_ms), Box::new(from_ms)];
        for a in accounts {
            binds.push(Box::new(a.clone()));
        }
        let refs: Vec<&dyn rusqlite::ToSql> = binds.iter().map(|b| b.as_ref()).collect();
        let rows = stmt.query_map(refs.as_slice(), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.flatten().collect())
    }

    fn put_calendar_events(&self, account: &str, rows: &[CalendarRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let conn = self.conn();
        // One transaction for the batch: a 2000-event account is otherwise 2000
        // WAL commits on the background lane, competing for the write lock the
        // compositor's session persist needs.
        conn.execute_batch("BEGIN")?;
        let res = upsert_calendar_rows(conn, account, rows);
        if res.is_ok() {
            conn.execute_batch("COMMIT")?;
        } else {
            let _ = conn.execute_batch("ROLLBACK"); // best-effort: rollback after a failed statement; the original error is returned as `res`
        }
        res
    }

    fn delete_calendar_events(&self, account: &str, uids: &[String]) -> Result<()> {
        if uids.is_empty() {
            return Ok(());
        }
        let conn = self.conn();
        conn.execute_batch("BEGIN")?;
        let res = delete_calendar_tombstones(conn, account, &CalendarTombstones::Uids(uids));
        if res.is_ok() {
            conn.execute_batch("COMMIT")?;
        } else {
            let _ = conn.execute_batch("ROLLBACK"); // best-effort: rollback after a failed statement; the original error is returned as `res`
        }
        res
    }

    fn delete_calendar_events_by_href(
        &self,
        account: &str,
        resources: &[(String, String)],
    ) -> Result<()> {
        if resources.is_empty() {
            return Ok(());
        }
        let conn = self.conn();
        conn.execute_batch("BEGIN")?;
        let res =
            delete_calendar_tombstones(conn, account, &CalendarTombstones::Resources(resources));
        if res.is_ok() {
            conn.execute_batch("COMMIT")?;
        } else {
            let _ = conn.execute_batch("ROLLBACK"); // best-effort: rollback after a failed statement; the original error is returned as `res`
        }
        res
    }

    fn replace_calendar_account(&self, account: &str, rows: &[CalendarRow]) -> Result<()> {
        let conn = self.conn();
        // Delete-then-insert inside ONE transaction: a crash between the two
        // would otherwise leave the account's calendar empty on disk.
        conn.execute_batch("BEGIN")?;
        let res = replace_calendar_rows(conn, account, rows).map(|_| ());
        if res.is_ok() {
            conn.execute_batch("COMMIT")?;
        } else {
            let _ = conn.execute_batch("ROLLBACK"); // best-effort: rollback after a failed statement; the original error is returned as `res`
        }
        res
    }

    fn get_calendar_sync(&self, account: &str) -> Result<Option<CalendarSyncRow>> {
        Ok(self
            .conn()
            .query_row(
                r#"SELECT account, provider, sync_token, fetched_at, last_error,
                          horizon_from_ms, horizon_to_ms
                   FROM calendar_sync WHERE account = ?1"#,
                params![account],
                |r| {
                    Ok(CalendarSyncRow {
                        account: r.get(0)?,
                        provider: r.get(1)?,
                        sync_token: r.get(2)?,
                        fetched_at: r.get(3)?,
                        last_error: r.get(4)?,
                        horizon_from_ms: r.get(5)?,
                        horizon_to_ms: r.get(6)?,
                    })
                },
            )
            .optional()?)
    }

    fn put_calendar_sync(
        &self,
        account: &str,
        provider: &str,
        sync_token: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<()> {
        write_calendar_cursor(
            self.conn(),
            account,
            &CalendarCursor {
                provider,
                sync_token,
                horizon_from_ms: from_ms,
                horizon_to_ms: to_ms,
            },
        )
    }

    fn set_calendar_error(&self, account: &str, err: &str) -> Result<()> {
        // Deliberately does NOT touch `sync_token` or the events: the prior
        // cache stays valid and the next attempt still resumes incrementally.
        //
        // It DOES advance `fetched_at`, which is the attempt stamp the
        // freshness guard reads — without that, a provider that fails (or keeps
        // returning an empty calendar) would be re-hit every time the popup
        // opens instead of on the normal cadence.
        write_calendar_error(self.conn(), account, err)
    }

    fn has_calendar_events(&self, account: &str) -> Result<bool> {
        let n: i64 = self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM calendar_events WHERE account = ?1)",
            params![account],
            |r| r.get(0),
        )?;
        Ok(n != 0)
    }

    fn apply_calendar_page(
        &self,
        account: &str,
        write: &CalendarPageWrite<'_>,
        cursor: &CalendarCursor<'_>,
    ) -> Result<CalendarPageApplied> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let applied = match write {
            CalendarPageWrite::Unchanged => {
                write_calendar_cursor(&tx, account, cursor)?;
                CalendarPageApplied::FreshnessOnly
            }
            CalendarPageWrite::Replace {
                rows,
                empty,
                cancellations,
            } => {
                let reject = rows.is_empty()
                    && matches!(empty, EmptySnapshot::KeepCachedEvents)
                    && calendar_account_has_events(&tx, account)?;
                if reject {
                    write_calendar_error(&tx, account, "provider returned an empty calendar")?;
                    CalendarPageApplied::RejectedEmpty
                } else {
                    for cancellation in *cancellations {
                        apply_calendar_cancellation(&tx, account, cancellation)?;
                    }
                    let removed = replace_calendar_rows(&tx, account, rows)?;
                    write_calendar_cursor(&tx, account, cursor)?;
                    CalendarPageApplied::Applied {
                        events_changed: removed > 0 || !rows.is_empty(),
                    }
                }
            }
            CalendarPageWrite::Delta { rows, tombstones } => {
                upsert_calendar_rows(&tx, account, rows)?;
                delete_calendar_tombstones(&tx, account, tombstones)?;
                write_calendar_cursor(&tx, account, cursor)?;
                CalendarPageApplied::Applied {
                    events_changed: !rows.is_empty() || !tombstones.is_empty(),
                }
            }
        };
        tx.commit()?;
        Ok(applied)
    }

    fn prune_calendar_events(&self, before_ms: i64) -> Result<usize> {
        // Recurrence masters are never pruned by age — an old DTSTART still
        // generates today's occurrences.
        Ok(self.conn().execute(
            "DELETE FROM calendar_events WHERE recurring = 0 AND end_ms < ?1 \
             AND (rid = '' OR CASE WHEN length(rid) = 8 \
                 THEN rid < strftime('%Y%m%d', ?1 / 1000, 'unixepoch') \
                 ELSE substr(rid, 1, 8) < strftime('%Y%m%d', ?1 / 1000, 'unixepoch') \
             END)",
            params![before_ms],
        )?)
    }

    fn put_calendar_diagnostics(
        &self,
        account: &str,
        counts: &CalendarDiagnosticCounts,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO calendar_diagnostics (account, quarantined_events, unresolved_zones, other, overflow, recorded_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(account) DO UPDATE SET quarantined_events = ?2, unresolved_zones = ?3, \
             other = ?4, overflow = ?5, recorded_at = ?6",
            params![
                account,
                counts.quarantined_events,
                counts.unresolved_zones,
                counts.other,
                counts.overflow,
                util::now(),
            ],
        )?;
        Ok(())
    }

    fn calendar_diagnostics(&self) -> Result<Vec<CalendarDiagnosticsRow>> {
        let mut stmt = self.conn().prepare(
            "SELECT account, quarantined_events, unresolved_zones, other, overflow, recorded_at \
             FROM calendar_diagnostics ORDER BY account",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(CalendarDiagnosticsRow {
                account: row.get(0)?,
                counts: CalendarDiagnosticCounts {
                    quarantined_events: row.get(1)?,
                    unresolved_zones: row.get(2)?,
                    other: row.get(3)?,
                    overflow: row.get(4)?,
                },
                recorded_at: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

fn write_calendar_cursor(
    conn: &Connection,
    account: &str,
    cursor: &CalendarCursor<'_>,
) -> Result<()> {
    conn.execute(
        r#"INSERT INTO calendar_sync
             (account, provider, sync_token, fetched_at, last_error,
              horizon_from_ms, horizon_to_ms)
           VALUES (?1, ?2, ?3, ?4, '', ?5, ?6)
           ON CONFLICT(account) DO UPDATE SET
             provider = ?2, sync_token = ?3, fetched_at = ?4,
             -- A success clears the previous error; otherwise a one-off
             -- failure would be reported forever.
             last_error = '', horizon_from_ms = ?5, horizon_to_ms = ?6"#,
        params![
            account,
            cursor.provider,
            cursor.sync_token,
            util::now(),
            cursor.horizon_from_ms,
            cursor.horizon_to_ms
        ],
    )?;
    Ok(())
}

fn write_calendar_error(conn: &Connection, account: &str, error: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO calendar_sync (account, last_error, fetched_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(account) DO UPDATE SET last_error = ?2, fetched_at = ?3",
        params![account, error, util::now()],
    )?;
    Ok(())
}

fn calendar_account_has_events(conn: &Connection, account: &str) -> Result<bool> {
    let exists: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM calendar_events WHERE account = ?1)",
        params![account],
        |row| row.get(0),
    )?;
    Ok(exists != 0)
}

fn upsert_calendar_rows(conn: &Connection, account: &str, rows: &[CalendarRow]) -> Result<()> {
    for master in rows.iter().filter(|row| row.recurrence_key.is_empty()) {
        let resource_key = master.href.as_deref().unwrap_or("");
        let prior_master: Option<Option<i64>> = conn
            .query_row(
                "SELECT revision FROM calendar_events \
                 WHERE account = ?1 AND resource_key = ?2 AND uid = ?3 AND rid = ''",
                params![account, resource_key, master.uid],
                |row| row.get(0),
            )
            .optional()?;
        if prior_master
            .is_some_and(|revision| revision_order(master.revision) < revision_order(revision))
        {
            continue;
        }
        let master_fence: Option<Option<i64>> = conn
            .query_row(
                "SELECT revision FROM calendar_cancellation_fences \
                 WHERE account = ?1 AND resource_key = ?2 AND uid = ?3 AND rid = ''",
                params![account, resource_key, master.uid],
                |row| row.get(0),
            )
            .optional()?;
        if master_fence
            .is_some_and(|revision| revision_order(master.revision) <= revision_order(revision))
        {
            continue;
        }
        let mut stmt = conn.prepare(
            "SELECT rid, revision FROM calendar_events \
             WHERE account = ?1 AND resource_key = ?2 AND uid = ?3",
        )?;
        let existing = stmt
            .query_map(params![account, resource_key, master.uid], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        for (rid, old_revision) in existing {
            let included = rows.iter().any(|row| {
                row.href.as_deref().unwrap_or("") == resource_key
                    && row.uid == master.uid
                    && row.recurrence_key == rid
            });
            if !included && revision_order(master.revision) >= revision_order(old_revision) {
                conn.execute(
                    "DELETE FROM calendar_events WHERE account = ?1 AND resource_key = ?2 AND uid = ?3 AND rid = ?4",
                    params![account, resource_key, master.uid, rid],
                )?;
            }
        }
    }
    let now = util::now();
    let mut stmt = conn.prepare_cached(
        r#"INSERT INTO calendar_events
             (account, resource_key, uid, rid, calendar, start_ms, end_ms, recurring, json, fetched_at, href, revision)
           VALUES (?1, COALESCE(?2, ''), ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?2, ?11)
           ON CONFLICT(account, resource_key, uid, rid) DO UPDATE SET
             calendar = excluded.calendar, start_ms = excluded.start_ms, end_ms = excluded.end_ms,
             recurring = excluded.recurring, json = excluded.json, fetched_at = excluded.fetched_at,
             href = excluded.href, revision = excluded.revision
           WHERE COALESCE(calendar_events.revision, 0) <= COALESCE(excluded.revision, 0)"#,
    )?;
    for row in rows {
        let resource_key = row.href.as_deref().unwrap_or("");
        let exact_fence: Option<Option<i64>> = conn
            .query_row(
                "SELECT revision FROM calendar_cancellation_fences \
                 WHERE account = ?1 AND resource_key = ?2 AND uid = ?3 AND rid = ?4",
                params![account, resource_key, row.uid, row.recurrence_key],
                |result| result.get(0),
            )
            .optional()?;
        let series_fence: Option<Option<i64>> = if row.recurrence_key.is_empty() {
            None
        } else {
            conn.query_row(
                "SELECT revision FROM calendar_cancellation_fences \
                 WHERE account = ?1 AND resource_key = ?2 AND uid = ?3 AND rid = ''",
                params![account, resource_key, row.uid],
                |result| result.get(0),
            )
            .optional()?
        };
        if exact_fence.is_some_and(|fence| revision_order(row.revision) <= revision_order(fence))
            || series_fence
                .is_some_and(|fence| revision_order(row.revision) <= revision_order(fence))
        {
            continue;
        }
        stmt.execute(params![
            account,
            row.href,
            row.uid,
            row.recurrence_key,
            row.calendar,
            row.start_ms,
            row.end_ms,
            row.recurring as i64,
            row.json,
            now,
            row.revision
        ])?;
    }
    Ok(())
}

/// Missing provider sequence sorts as zero, while remaining NULL in storage.
fn revision_order(revision: Option<i64>) -> i64 {
    revision.unwrap_or(0)
}

fn insert_replacement_rows(conn: &Connection, account: &str, rows: &[CalendarRow]) -> Result<()> {
    upsert_calendar_rows(conn, account, rows)
}

fn replace_calendar_rows(conn: &Connection, account: &str, rows: &[CalendarRow]) -> Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT resource_key, uid, rid, calendar, start_ms, end_ms, recurring, json, href, revision \
         FROM calendar_events WHERE account = ?1",
    )?;
    let existing = stmt
        .query_map(params![account], |row| {
            Ok(CalendarRow {
                href: row.get(8)?,
                uid: row.get(1)?,
                recurrence_key: row.get(2)?,
                calendar: row.get(3)?,
                start_ms: row.get(4)?,
                end_ms: row.get(5)?,
                recurring: row.get::<_, i64>(6)? != 0,
                json: row.get(7)?,
                revision: row.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let mut preserved = Vec::new();
    for old in &existing {
        if let Some(incoming) = rows.iter().find(|new| {
            new.href == old.href && new.uid == old.uid && new.recurrence_key == old.recurrence_key
        }) && revision_order(incoming.revision) < revision_order(old.revision)
        {
            preserved.push(old.clone());
        }
    }
    let removed = conn.execute(
        "DELETE FROM calendar_events WHERE account = ?1",
        params![account],
    )?;
    insert_replacement_rows(conn, account, rows)?;
    insert_replacement_rows(conn, account, &preserved)?;
    Ok(removed)
}

fn delete_calendar_tombstones(
    conn: &Connection,
    account: &str,
    tombstones: &CalendarTombstones<'_>,
) -> Result<()> {
    match tombstones {
        CalendarTombstones::Uids(uids) => {
            let mut stmt =
                conn.prepare_cached("DELETE FROM calendar_events WHERE account = ?1 AND uid = ?2")?;
            for uid in *uids {
                stmt.execute(params![account, uid])?;
            }
        }
        CalendarTombstones::Resources(resources) => {
            let mut stmt = conn.prepare_cached(
                "DELETE FROM calendar_events WHERE account = ?1 AND (href = ?2 OR (href IS NULL AND uid = ?3))",
            )?;
            for (href, legacy_uid) in *resources {
                stmt.execute(params![account, href, legacy_uid])?;
            }
        }
        CalendarTombstones::Revisions(cancellations) => {
            for cancellation in *cancellations {
                apply_calendar_cancellation(conn, account, cancellation)?;
            }
        }
        CalendarTombstones::ResourcesAndRevisions {
            resources,
            cancellations,
        } => {
            delete_calendar_tombstones(conn, account, &CalendarTombstones::Resources(resources))?;
            for cancellation in *cancellations {
                apply_calendar_cancellation(conn, account, cancellation)?;
            }
        }
        CalendarTombstones::Mixed { uids, resources } => {
            delete_calendar_tombstones(conn, account, &CalendarTombstones::Uids(uids))?;
            delete_calendar_tombstones(conn, account, &CalendarTombstones::Resources(resources))?;
        }
    }
    Ok(())
}

fn apply_calendar_cancellation(
    conn: &Connection,
    account: &str,
    cancellation: &CalendarCancellation,
) -> Result<()> {
    let resource_key = cancellation.href.as_deref().unwrap_or("");
    let existing = if cancellation.recurrence_key.is_empty() {
        let mut stmt = conn.prepare(
            "SELECT revision FROM calendar_events WHERE account = ?1 AND resource_key = ?2 AND uid = ?3",
        )?;
        let revisions = stmt
            .query_map(params![account, resource_key, cancellation.uid], |row| {
                row.get::<_, Option<i64>>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        revisions
            .into_iter()
            .max_by_key(|revision| revision_order(*revision))
    } else {
        conn.query_row(
            "SELECT revision FROM calendar_events \
             WHERE account = ?1 AND resource_key = ?2 AND uid = ?3 AND rid = ?4",
            params![
                account,
                resource_key,
                cancellation.uid,
                cancellation.recurrence_key
            ],
            |row| row.get(0),
        )
        .optional()?
    };
    if existing.is_some_and(|existing_revision| {
        revision_order(cancellation.revision) < revision_order(existing_revision)
    }) {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO calendar_cancellation_fences \
             (account, resource_key, uid, rid, revision) VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT(account, resource_key, uid, rid) DO UPDATE SET revision = \
           CASE WHEN calendar_cancellation_fences.revision IS NULL THEN excluded.revision \
                WHEN excluded.revision IS NULL THEN calendar_cancellation_fences.revision \
                ELSE MAX(calendar_cancellation_fences.revision, excluded.revision) END",
        params![
            account,
            resource_key,
            cancellation.uid,
            cancellation.recurrence_key,
            cancellation.revision
        ],
    )?;
    if cancellation.recurrence_key.is_empty() {
        let mut stmt = conn.prepare(
            "SELECT rid, revision FROM calendar_events WHERE account = ?1 AND resource_key = ?2 AND uid = ?3",
        )?;
        let rows = stmt
            .query_map(params![account, resource_key, cancellation.uid], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        for (rid, revision) in rows {
            if revision_order(revision) <= revision_order(cancellation.revision) {
                conn.execute(
                    "DELETE FROM calendar_events WHERE account = ?1 AND resource_key = ?2 AND uid = ?3 AND rid = ?4",
                    params![account, resource_key, cancellation.uid, rid],
                )?;
            }
        }
    } else {
        conn.execute(
            "DELETE FROM calendar_events WHERE account = ?1 AND resource_key = ?2 AND uid = ?3 AND rid = ?4 \
             AND COALESCE(revision, 0) <= COALESCE(?5, 0)",
            params![account, resource_key, cancellation.uid, cancellation.recurrence_key, cancellation.revision],
        )?;
    }
    Ok(())
}

/// How long a reminder claim is kept: longer than the 28-day maximum lead
/// (`calendar::reminders::MAX_LEAD_MINS`) plus the one-hour catch-up window,
/// so a claim is never pruned while its trigger can still be re-evaluated.
pub const REMINDER_CLAIM_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

impl Db {
    /// Atomically claim one reminder firing. `Ok(true)`: this caller won and
    /// must deliver; `Ok(false)`: someone already claimed it (deliver nothing).
    /// An `Err` is NOT "unclaimed": the caller delivers nothing.
    pub fn claim_calendar_reminder(&self, source_ref: &str, now_ms: i64) -> Result<bool> {
        if source_ref.is_empty() {
            anyhow::bail!("calendar reminder claim source_ref must not be empty");
        }
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM calendar_reminder_claims WHERE claimed_ms < ?1",
            [now_ms.saturating_sub(REMINDER_CLAIM_RETENTION_MS)],
        )?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO calendar_reminder_claims(source_ref, claimed_ms) VALUES (?1, ?2)",
            params![source_ref, now_ms],
        )?;
        tx.commit()?;
        Ok(inserted == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::NotificationStore;

    fn row(uid: &str) -> CalendarRow {
        CalendarRow {
            uid: uid.to_owned(),
            start_ms: 1_000,
            end_ms: 2_000,
            json: format!(r#"{{"uid":"{uid}"}}"#),
            ..Default::default()
        }
    }

    fn revisioned_row(uid: &str, href: &str, rid: &str, revision: i64, title: &str) -> CalendarRow {
        CalendarRow {
            recurrence_key: rid.to_owned(),
            href: Some(href.to_owned()),
            revision: Some(revision),
            json: format!(r#"{{"uid":"{uid}","title":"{title}"}}"#),
            ..row(uid)
        }
    }

    fn cursor(token: &str) -> CalendarCursor<'_> {
        CalendarCursor {
            provider: "test-provider",
            sync_token: token,
            horizon_from_ms: 100,
            horizon_to_ms: 900,
        }
    }

    fn events(db: &Db, account: &str) -> Vec<String> {
        db.get_calendar_events(0, i64::MAX, &[account.to_owned()])
            .unwrap()
            .into_iter()
            .map(|(_, json)| json)
            .collect()
    }

    fn token(db: &Db, account: &str) -> String {
        match db.get_calendar_sync(account).unwrap() {
            Some(sync) => sync.sync_token,
            None => String::new(),
        }
    }

    fn seeded() -> Db {
        let db = Db::open_memory().unwrap();
        let prior = [row("prior")];
        db.replace_calendar_account("acct", &prior).unwrap();
        db.put_calendar_sync("acct", "test-provider", "old-token", 1, 2)
            .unwrap();
        db
    }

    fn reject_cursor_writes(db: &Db) {
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_calendar_sync_insert BEFORE INSERT ON calendar_sync \
                 BEGIN SELECT RAISE(ABORT, 'injected insert'); END; \
                 CREATE TRIGGER reject_calendar_sync_update BEFORE UPDATE ON calendar_sync \
                 BEGIN SELECT RAISE(ABORT, 'injected update'); END;",
            )
            .unwrap();
    }

    #[test]
    fn delta_rolls_back_upserts_when_a_tombstone_fails() {
        let db = seeded();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_calendar_delete BEFORE DELETE ON calendar_events \
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let additions = [row("new")];
        let deletions = ["prior".to_owned()];
        let result = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &additions,
                tombstones: CalendarTombstones::Uids(&deletions),
            },
            &cursor("new-token"),
        );
        assert!(result.is_err(), "injected tombstone failure must propagate");
        let observed = events(&db, "acct");
        assert_eq!(
            observed,
            vec![r#"{"uid":"prior"}"#.to_owned()],
            "rows: {observed:?}"
        );
        let observed_token = token(&db, "acct");
        assert_eq!(observed_token, "old-token", "token: {observed_token}");
    }

    #[test]
    fn delta_rolls_back_when_a_later_upsert_fails() {
        let db = seeded();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_boom_calendar_insert BEFORE INSERT ON calendar_events \
                 WHEN NEW.uid = 'boom' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let additions = [row("ok"), row("boom")];
        let result = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &additions,
                tombstones: CalendarTombstones::Uids(&[]),
            },
            &cursor("new-token"),
        );
        assert!(result.is_err(), "injected upsert failure must propagate");
        let observed = events(&db, "acct");
        assert_eq!(
            observed,
            vec![r#"{"uid":"prior"}"#.to_owned()],
            "rows: {observed:?}"
        );
        let observed_token = token(&db, "acct");
        assert_eq!(observed_token, "old-token", "token: {observed_token}");
    }

    #[test]
    fn delta_rolls_back_when_the_cursor_write_fails() {
        let db = seeded();
        reject_cursor_writes(&db);
        let additions = [row("new")];
        let deletions = ["prior".to_owned()];
        let result = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &additions,
                tombstones: CalendarTombstones::Uids(&deletions),
            },
            &cursor("new-token"),
        );
        assert!(result.is_err(), "injected cursor failure must propagate");
        let observed = events(&db, "acct");
        assert_eq!(
            observed,
            vec![r#"{"uid":"prior"}"#.to_owned()],
            "rows: {observed:?}"
        );
        let observed_token = token(&db, "acct");
        assert_eq!(observed_token, "old-token", "token: {observed_token}");
    }

    #[test]
    fn replace_rolls_back_when_the_replacement_delete_fails() {
        let db = seeded();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_calendar_delete BEFORE DELETE ON calendar_events \
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let replacements = [row("replacement")];
        let result = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Replace {
                rows: &replacements,
                empty: EmptySnapshot::Believe,
                cancellations: &[],
            },
            &cursor("new-token"),
        );
        assert!(
            result.is_err(),
            "injected replacement delete must propagate"
        );
        let observed = events(&db, "acct");
        assert_eq!(
            observed,
            vec![r#"{"uid":"prior"}"#.to_owned()],
            "rows: {observed:?}"
        );
        let observed_token = token(&db, "acct");
        assert_eq!(observed_token, "old-token", "token: {observed_token}");
    }

    #[test]
    fn replace_rolls_back_when_a_later_insert_fails() {
        let db = seeded();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_boom_calendar_insert BEFORE INSERT ON calendar_events \
                 WHEN NEW.uid = 'boom' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let replacements = [row("ok"), row("boom")];
        let result = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Replace {
                rows: &replacements,
                empty: EmptySnapshot::Believe,
                cancellations: &[],
            },
            &cursor("new-token"),
        );
        assert!(result.is_err(), "injected insert failure must propagate");
        let observed = events(&db, "acct");
        assert_eq!(
            observed,
            vec![r#"{"uid":"prior"}"#.to_owned()],
            "rows: {observed:?}"
        );
        let observed_token = token(&db, "acct");
        assert_eq!(observed_token, "old-token", "token: {observed_token}");
    }

    #[test]
    fn replace_rolls_back_when_the_cursor_write_fails() {
        let db = seeded();
        reject_cursor_writes(&db);
        let replacements = [row("replacement")];
        let result = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Replace {
                rows: &replacements,
                empty: EmptySnapshot::Believe,
                cancellations: &[],
            },
            &cursor("new-token"),
        );
        assert!(result.is_err(), "injected cursor failure must propagate");
        let observed = events(&db, "acct");
        assert_eq!(
            observed,
            vec![r#"{"uid":"prior"}"#.to_owned()],
            "rows: {observed:?}"
        );
        let observed_token = token(&db, "acct");
        assert_eq!(observed_token, "old-token", "token: {observed_token}");
    }

    #[test]
    fn unchanged_rolls_back_and_errors_when_the_cursor_write_fails() {
        let db = seeded();
        reject_cursor_writes(&db);
        let result =
            db.apply_calendar_page("acct", &CalendarPageWrite::Unchanged, &cursor("new-token"));
        assert!(result.is_err(), "injected cursor failure must propagate");
        let observed = events(&db, "acct");
        assert_eq!(
            observed,
            vec![r#"{"uid":"prior"}"#.to_owned()],
            "rows: {observed:?}"
        );
        let observed_token = token(&db, "acct");
        assert_eq!(observed_token, "old-token", "token: {observed_token}");
    }

    #[test]
    fn a_commit_constraint_failure_rolls_back_events_and_cursor() {
        let db = seeded();
        db.conn()
            .execute_batch(
                "PRAGMA foreign_keys = ON; \
                 CREATE TABLE calendar_commit_parent (id INTEGER PRIMARY KEY); \
                 CREATE TABLE calendar_commit_child (parent_id INTEGER NOT NULL, \
                   FOREIGN KEY(parent_id) REFERENCES calendar_commit_parent(id) \
                   DEFERRABLE INITIALLY DEFERRED); \
                 CREATE TRIGGER reject_calendar_commit AFTER INSERT ON calendar_events \
                   BEGIN INSERT INTO calendar_commit_child(parent_id) VALUES (999); END;",
            )
            .unwrap();
        let additions = [row("new")];
        let result = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &additions,
                tombstones: CalendarTombstones::Uids(&[]),
            },
            &cursor("new-token"),
        );
        assert!(result.is_err(), "deferred commit constraint must propagate");
        let observed = events(&db, "acct");
        assert_eq!(
            observed,
            vec![r#"{"uid":"prior"}"#.to_owned()],
            "rows: {observed:?}"
        );
        let observed_token = token(&db, "acct");
        assert_eq!(observed_token, "old-token", "token: {observed_token}");
    }

    #[test]
    fn delta_commits_rows_tombstones_and_cursor_together() {
        let db = seeded();
        let additions = [row("new")];
        let deletions = ["prior".to_owned()];
        let result = db
            .apply_calendar_page(
                "acct",
                &CalendarPageWrite::Delta {
                    rows: &additions,
                    tombstones: CalendarTombstones::Uids(&deletions),
                },
                &cursor("new-token"),
            )
            .unwrap();
        assert_eq!(
            result,
            CalendarPageApplied::Applied {
                events_changed: true
            }
        );
        let observed = events(&db, "acct");
        assert_eq!(
            observed,
            vec![r#"{"uid":"new"}"#.to_owned()],
            "rows: {observed:?}"
        );
        let observed_token = token(&db, "acct");
        assert_eq!(observed_token, "new-token", "token: {observed_token}");
    }

    #[test]
    fn resource_master_update_removes_omitted_components_but_sparse_update_keeps_siblings() {
        let db = Db::open_memory().unwrap();
        let initial = [
            revisioned_row("series", "/calendar", "", 4, "master-old"),
            revisioned_row("series", "/calendar", "/one", 4, "one"),
            revisioned_row("series", "/calendar", "/two", 4, "two"),
        ];
        db.put_calendar_events("acct", &initial).unwrap();
        let sparse = [revisioned_row("series", "/calendar", "/one", 5, "one-new")];
        db.put_calendar_events("acct", &sparse).unwrap();
        assert_eq!(events(&db, "acct").len(), 3);

        let authoritative = [revisioned_row("series", "/calendar", "", 6, "master-new")];
        db.put_calendar_events("acct", &authoritative).unwrap();
        assert_eq!(events(&db, "acct"), vec![authoritative[0].json.clone()]);
    }

    #[test]
    fn replacement_cancellation_compares_before_removing_rows_and_rolls_back_with_cursor() {
        let db = Db::open_memory().unwrap();
        let current = [revisioned_row("series", "/calendar", "", 7, "current")];
        db.put_calendar_events("acct", &current).unwrap();
        let stale = [CalendarCancellation {
            uid: "series".to_owned(),
            recurrence_key: String::new(),
            href: Some("/calendar".to_owned()),
            revision: Some(6),
        }];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Replace {
                rows: &current,
                empty: EmptySnapshot::Believe,
                cancellations: &stale,
            },
            &cursor("stale-cancel-snapshot"),
        )
        .unwrap();
        assert_eq!(events(&db, "acct"), vec![current[0].json.clone()]);
        let current_cancel = [CalendarCancellation {
            revision: Some(8),
            ..stale[0].clone()
        }];
        let stale_event = [revisioned_row("series", "/calendar", "", 7, "stale")];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Replace {
                rows: &stale_event,
                empty: EmptySnapshot::Believe,
                cancellations: &current_cancel,
            },
            &cursor("current-cancel-snapshot"),
        )
        .unwrap();
        assert!(events(&db, "acct").is_empty());

        let db = Db::open_memory().unwrap();
        db.put_calendar_events("acct", &current).unwrap();
        reject_cursor_writes(&db);
        let newer = [CalendarCancellation {
            revision: Some(8),
            ..stale[0].clone()
        }];
        let result = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Replace {
                rows: &[],
                empty: EmptySnapshot::Believe,
                cancellations: &newer,
            },
            &cursor("failure"),
        );
        assert!(result.is_err());
        assert_eq!(events(&db, "acct"), vec![current[0].json.clone()]);
        assert_eq!(token(&db, "acct"), "");
        let fence_count: i64 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM calendar_cancellation_fences",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fence_count, 0);
    }

    #[test]
    fn mixed_resource_deletion_and_cancellation_share_page_transaction() {
        let db = seeded();
        let rows = [
            revisioned_row("gone", "/deleted-resource", "", 1, "gone"),
            revisioned_row("cancel", "/live-resource", "", 1, "cancel"),
        ];
        db.put_calendar_events("acct", &rows).unwrap();
        let resources = [("/deleted-resource".to_owned(), "gone".to_owned())];
        let cancellations = [CalendarCancellation {
            uid: "cancel".to_owned(),
            recurrence_key: String::new(),
            href: Some("/live-resource".to_owned()),
            revision: Some(2),
        }];
        let result = db
            .apply_calendar_page(
                "acct",
                &CalendarPageWrite::Delta {
                    rows: &[],
                    tombstones: CalendarTombstones::ResourcesAndRevisions {
                        resources: &resources,
                        cancellations: &cancellations,
                    },
                },
                &cursor("mixed"),
            )
            .unwrap();
        assert_eq!(
            result,
            CalendarPageApplied::Applied {
                events_changed: true
            }
        );
        assert!(events(&db, "acct").is_empty());
        assert_eq!(token(&db, "acct"), "mixed");
    }

    #[test]
    fn mixed_tombstones_roll_back_when_cursor_write_fails() {
        let db = seeded();
        let rows = [
            revisioned_row("gone", "/deleted-resource", "", 1, "gone"),
            revisioned_row("cancel", "/live-resource", "", 1, "cancel"),
        ];
        db.put_calendar_events("acct", &rows).unwrap();
        let before = events(&db, "acct");
        let resources = [("/deleted-resource".to_owned(), "gone".to_owned())];
        let cancellations = [CalendarCancellation {
            uid: "cancel".to_owned(),
            recurrence_key: String::new(),
            href: Some("/live-resource".to_owned()),
            revision: Some(2),
        }];
        reject_cursor_writes(&db);
        let result = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &[],
                tombstones: CalendarTombstones::ResourcesAndRevisions {
                    resources: &resources,
                    cancellations: &cancellations,
                },
            },
            &cursor("mixed-failure"),
        );
        assert!(result.is_err());
        assert_eq!(events(&db, "acct"), before);
        assert_eq!(token(&db, "acct"), "old-token");
        let fence_count: i64 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM calendar_cancellation_fences",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fence_count, 0);
    }

    #[test]
    fn stale_revision_cancellation_keeps_newer_row_and_unrelated_scopes() {
        let db = Db::open_memory().unwrap();
        let cached = [
            revisioned_row("same", "/one", "", 7, "newer"),
            revisioned_row("same", "/two", "", 2, "other-resource"),
            revisioned_row("same", "/one", "", 5, "other-account"),
        ];
        db.put_calendar_events("acct", &cached[..2]).unwrap();
        db.put_calendar_events("other", &cached[2..]).unwrap();
        let cancellation = [CalendarCancellation {
            uid: "same".to_owned(),
            recurrence_key: String::new(),
            href: Some("/one".to_owned()),
            revision: Some(6),
        }];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &[],
                tombstones: CalendarTombstones::Revisions(&cancellation),
            },
            &cursor("after-stale"),
        )
        .unwrap();
        let observed = events(&db, "acct");
        assert_eq!(observed.len(), 2);
        assert!(observed.contains(&cached[0].json));
        assert!(observed.contains(&cached[1].json));
        assert_eq!(events(&db, "other"), vec![cached[2].json.clone()]);
        assert_eq!(token(&db, "acct"), "after-stale");

        let successful = [CalendarCancellation {
            uid: "same".to_owned(),
            recurrence_key: String::new(),
            href: Some("/one".to_owned()),
            revision: Some(8),
        }];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &[],
                tombstones: CalendarTombstones::Revisions(&successful),
            },
            &cursor("after-current"),
        )
        .unwrap();
        assert_eq!(events(&db, "acct"), vec![cached[1].json.clone()]);
        assert_eq!(events(&db, "other"), vec![cached[2].json.clone()]);
    }

    #[test]
    fn cancellation_fence_blocks_older_rows_across_pages_but_allows_newer_revision() {
        let db = Db::open_memory().unwrap();
        let cancellation = [CalendarCancellation {
            uid: "series".to_owned(),
            recurrence_key: "20270102T090000Z".to_owned(),
            href: Some("/calendar".to_owned()),
            revision: Some(8),
        }];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &[],
                tombstones: CalendarTombstones::Revisions(&cancellation),
            },
            &cursor("cancelled"),
        )
        .unwrap();
        let stale = [revisioned_row(
            "series",
            "/calendar",
            "20270102T090000Z",
            7,
            "stale",
        )];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &stale,
                tombstones: CalendarTombstones::Revisions(&[]),
            },
            &cursor("stale-replay"),
        )
        .unwrap();
        assert!(events(&db, "acct").is_empty());
        let newer = [revisioned_row(
            "series",
            "/calendar",
            "20270102T090000Z",
            9,
            "restored",
        )];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &newer,
                tombstones: CalendarTombstones::Revisions(&[]),
            },
            &cursor("newer-event"),
        )
        .unwrap();
        assert_eq!(events(&db, "acct"), vec![newer[0].json.clone()]);
    }

    #[test]
    fn stale_account_replacement_preserves_newer_restoration_and_cursor() {
        let db = Db::open_memory().unwrap();
        let cancelled = [CalendarCancellation {
            uid: "series".to_owned(),
            recurrence_key: "20270102T090000Z".to_owned(),
            href: Some("/calendar".to_owned()),
            revision: Some(8),
        }];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &[],
                tombstones: CalendarTombstones::Revisions(&cancelled),
            },
            &cursor("cancel"),
        )
        .unwrap();
        let restored = [revisioned_row(
            "series",
            "/calendar",
            "20270102T090000Z",
            9,
            "restored",
        )];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &restored,
                tombstones: CalendarTombstones::Revisions(&[]),
            },
            &cursor("restore"),
        )
        .unwrap();
        let stale = [revisioned_row(
            "series",
            "/calendar",
            "20270102T090000Z",
            7,
            "stale",
        )];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Replace {
                rows: &stale,
                empty: EmptySnapshot::Believe,
                cancellations: &[],
            },
            &cursor("stale-replacement"),
        )
        .unwrap();
        assert_eq!(events(&db, "acct"), vec![restored[0].json.clone()]);
        assert_eq!(token(&db, "acct"), "stale-replacement");
    }

    #[test]
    fn revisioned_cancellation_distinguishes_master_from_detached_instance() {
        let db = Db::open_memory().unwrap();
        let rows = [
            revisioned_row("series", "/calendar", "", 3, "master"),
            revisioned_row("series", "/calendar", "20270102T090000Z", 3, "instance"),
        ];
        db.put_calendar_events("acct", &rows).unwrap();
        let cancellation = [CalendarCancellation {
            uid: "series".to_owned(),
            recurrence_key: "20270102T090000Z".to_owned(),
            href: Some("/calendar".to_owned()),
            revision: Some(4),
        }];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &[],
                tombstones: CalendarTombstones::Revisions(&cancellation),
            },
            &cursor("instance-cancelled"),
        )
        .unwrap();
        assert_eq!(events(&db, "acct"), vec![rows[0].json.clone()]);
    }

    #[test]
    fn master_cancellation_scopes_series_and_fences_detached_replays() {
        let db = Db::open_memory().unwrap();
        let rows = [
            revisioned_row("series", "/calendar", "", 3, "master"),
            revisioned_row("series", "/calendar", "20270102T090000Z", 3, "instance"),
            revisioned_row("other", "/calendar", "20270102T090000Z", 3, "other"),
        ];
        db.put_calendar_events("acct", &rows).unwrap();
        let cancellation = [CalendarCancellation {
            uid: "series".to_owned(),
            recurrence_key: String::new(),
            href: Some("/calendar".to_owned()),
            revision: Some(4),
        }];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &[],
                tombstones: CalendarTombstones::Revisions(&cancellation),
            },
            &cursor("master-cancelled"),
        )
        .unwrap();
        let replay = [revisioned_row(
            "series",
            "/calendar",
            "20270102T090000Z",
            3,
            "replay",
        )];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &replay,
                tombstones: CalendarTombstones::Revisions(&[]),
            },
            &cursor("detached-replay"),
        )
        .unwrap();
        assert_eq!(events(&db, "acct"), vec![rows[2].json.clone()]);

        let db = Db::open_memory().unwrap();
        let newer_detached = [revisioned_row(
            "series",
            "/calendar",
            "20270102T090000Z",
            9,
            "newer",
        )];
        db.put_calendar_events("acct", &newer_detached).unwrap();
        let stale_master_cancel = [CalendarCancellation {
            uid: "series".to_owned(),
            recurrence_key: String::new(),
            href: Some("/calendar".to_owned()),
            revision: Some(8),
        }];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &[],
                tombstones: CalendarTombstones::Revisions(&stale_master_cancel),
            },
            &cursor("stale-master-cancel"),
        )
        .unwrap();
        assert_eq!(events(&db, "acct"), vec![newer_detached[0].json.clone()]);
    }

    #[test]
    fn missing_revision_sorts_with_zero_and_known_revisions() {
        let db = Db::open_memory().unwrap();
        let unknown = [CalendarCancellation {
            uid: "series".to_owned(),
            recurrence_key: String::new(),
            href: Some("/calendar".to_owned()),
            revision: None,
        }];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &[],
                tombstones: CalendarTombstones::Revisions(&unknown),
            },
            &cursor("unknown-cancel"),
        )
        .unwrap();
        let zero = [revisioned_row("series", "/calendar", "", 0, "zero")];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &zero,
                tombstones: CalendarTombstones::Revisions(&[]),
            },
            &cursor("zero-replay"),
        )
        .unwrap();
        assert!(events(&db, "acct").is_empty());
        let newer = [revisioned_row("series", "/calendar", "", 1, "one")];
        let _applied = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &newer,
                tombstones: CalendarTombstones::Revisions(&[]),
            },
            &cursor("known-newer"),
        )
        .unwrap();
        assert_eq!(events(&db, "acct"), vec![newer[0].json.clone()]);
    }

    #[test]
    fn revisioned_cancellation_and_fence_roll_back_when_cursor_write_fails() {
        let db = seeded();
        reject_cursor_writes(&db);
        let cancellation = [CalendarCancellation {
            uid: "prior".to_owned(),
            recurrence_key: String::new(),
            href: None,
            revision: Some(4),
        }];
        let result = db.apply_calendar_page(
            "acct",
            &CalendarPageWrite::Delta {
                rows: &[],
                tombstones: CalendarTombstones::Revisions(&cancellation),
            },
            &cursor("new-token"),
        );
        assert!(result.is_err());
        assert_eq!(events(&db, "acct"), vec![r#"{"uid":"prior"}"#.to_owned()]);
        assert_eq!(token(&db, "acct"), "old-token");
        let fence_count: i64 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM calendar_cancellation_fences",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fence_count, 0);
    }

    #[test]
    fn unchanged_page_stamps_the_cursor_and_touches_no_event() {
        let db = seeded();
        db.set_calendar_error("acct", "old failure").unwrap();
        let before = events(&db, "acct");
        let result = db
            .apply_calendar_page("acct", &CalendarPageWrite::Unchanged, &cursor("new-token"))
            .unwrap();
        assert_eq!(result, CalendarPageApplied::FreshnessOnly);
        let observed = events(&db, "acct");
        assert_eq!(observed, before, "rows: {observed:?}");
        let sync = db.get_calendar_sync("acct").unwrap().unwrap();
        assert_eq!(sync.sync_token, "new-token", "token: {}", sync.sync_token);
        assert_eq!(sync.provider, "test-provider");
        assert_eq!(sync.horizon_from_ms, 100);
        assert_eq!(sync.horizon_to_ms, 900);
        assert!(
            sync.last_error.is_empty(),
            "last_error: {}",
            sync.last_error
        );
    }

    #[test]
    fn an_empty_snapshot_over_a_cached_account_is_rejected_and_keeps_the_cursor() {
        let db = seeded();
        let result = db
            .apply_calendar_page(
                "acct",
                &CalendarPageWrite::Replace {
                    rows: &[],
                    empty: EmptySnapshot::KeepCachedEvents,
                    cancellations: &[],
                },
                &cursor("new-token"),
            )
            .unwrap();
        assert_eq!(result, CalendarPageApplied::RejectedEmpty);
        let observed = events(&db, "acct");
        assert_eq!(
            observed,
            vec![r#"{"uid":"prior"}"#.to_owned()],
            "rows: {observed:?}"
        );
        let sync = db.get_calendar_sync("acct").unwrap().unwrap();
        assert_eq!(sync.sync_token, "old-token", "token: {}", sync.sync_token);
        assert_eq!(sync.last_error, "provider returned an empty calendar");
    }

    #[test]
    fn an_empty_snapshot_without_cached_rows_is_accepted() {
        let db = Db::open_memory().unwrap();
        let result = db
            .apply_calendar_page(
                "acct",
                &CalendarPageWrite::Replace {
                    rows: &[],
                    empty: EmptySnapshot::KeepCachedEvents,
                    cancellations: &[],
                },
                &cursor("empty-token"),
            )
            .unwrap();
        assert_eq!(
            result,
            CalendarPageApplied::Applied {
                events_changed: false
            }
        );
        let observed = events(&db, "acct");
        assert!(observed.is_empty(), "rows: {observed:?}");
        let sync = db.get_calendar_sync("acct").unwrap().unwrap();
        assert_eq!(sync.sync_token, "empty-token", "token: {}", sync.sync_token);
    }

    #[test]
    fn a_reset_replaces_even_when_empty() {
        let db = seeded();
        let result = db
            .apply_calendar_page(
                "acct",
                &CalendarPageWrite::Replace {
                    rows: &[],
                    empty: EmptySnapshot::Believe,
                    cancellations: &[],
                },
                &cursor("new-token"),
            )
            .unwrap();
        assert_eq!(
            result,
            CalendarPageApplied::Applied {
                events_changed: true
            }
        );
        let observed = events(&db, "acct");
        assert!(observed.is_empty(), "rows: {observed:?}");
        let observed_token = token(&db, "acct");
        assert_eq!(observed_token, "new-token", "token: {observed_token}");
    }

    #[test]
    fn resource_tombstones_delete_every_row_of_the_resource() {
        let db = Db::open_memory().unwrap();
        let source_rows = [
            CalendarRow {
                uid: "resource-a".to_owned(),
                recurrence_key: "rid-a".to_owned(),
                href: Some("/resource".to_owned()),
                ..row("resource-a")
            },
            CalendarRow {
                uid: "resource-b".to_owned(),
                recurrence_key: "rid-b".to_owned(),
                href: Some("/resource".to_owned()),
                ..row("resource-b")
            },
            row("legacy"),
        ];
        db.replace_calendar_account("acct", &source_rows).unwrap();
        let resources = [
            ("/resource".to_owned(), "resource-a".to_owned()),
            ("/legacy-resource".to_owned(), "legacy".to_owned()),
        ];
        let result = db
            .apply_calendar_page(
                "acct",
                &CalendarPageWrite::Delta {
                    rows: &[],
                    tombstones: CalendarTombstones::Resources(&resources),
                },
                &cursor("new-token"),
            )
            .unwrap();
        assert_eq!(
            result,
            CalendarPageApplied::Applied {
                events_changed: true
            }
        );
        let observed = events(&db, "acct");
        assert!(observed.is_empty(), "rows: {observed:?}");
    }

    #[test]
    fn same_series_in_two_resources_keeps_independent_rows_on_update_and_delete() {
        let db = Db::open_memory().unwrap();
        let resource_row = |href: &str, title: &str| CalendarRow {
            uid: "shared-series".into(),
            recurrence_key: "".into(),
            href: Some(href.into()),
            json: format!(r#"{{"uid":"shared-series","title":"{title}"}}"#),
            ..row("shared-series")
        };
        db.put_calendar_events(
            "acct",
            &[
                resource_row("/opaque/one", "one"),
                resource_row("/opaque/two", "two"),
            ],
        )
        .unwrap();
        db.put_calendar_events("acct", &[resource_row("/opaque/one", "one updated")])
            .unwrap();
        db.delete_calendar_events_by_href("acct", &[("/opaque/one".into(), "ignored".into())])
            .unwrap();

        let rows = events(&db, "acct");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].contains("\"title\":\"two\""));
        let href: String = db
            .conn()
            .query_row(
                "SELECT href FROM calendar_events WHERE account = 'acct'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(href, "/opaque/two");
    }

    #[test]
    fn pruning_uses_the_original_slot_for_an_override_moved_earlier() {
        let db = Db::open_memory().unwrap();
        let mut moved = row("series");
        moved.recurrence_key = "20301015T090000Z".into();
        moved.start_ms = 1;
        moved.end_ms = 2;
        db.put_calendar_events("acct", &[moved]).unwrap();

        assert_eq!(db.prune_calendar_events(1_000_000_000_000).unwrap(), 0);
        assert_eq!(events(&db, "acct").len(), 1);
    }

    #[test]
    fn committed_page_and_cursor_survive_an_abrupt_handle_loss() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calendar.sqlite");
        let db = Db::open_at(&path).unwrap();
        let prior_rows = [row("prior")];
        db.replace_calendar_account("acct", &prior_rows).unwrap();
        db.put_calendar_sync("acct", "test-provider", "old-token", 1, 2)
            .unwrap();

        let new_rows = [row("new")];
        let prior_uids = ["prior".to_owned()];
        let result = db
            .apply_calendar_page(
                "acct",
                &CalendarPageWrite::Delta {
                    rows: &new_rows,
                    tombstones: CalendarTombstones::Uids(&prior_uids),
                },
                &cursor("new-token"),
            )
            .unwrap();
        assert_eq!(
            result,
            CalendarPageApplied::Applied {
                events_changed: true
            }
        );

        // no Drop: no close and no WAL checkpoint, as when the process dies right after return
        std::mem::forget(db);

        let reopened = Db::open_at(&path).unwrap();
        assert_eq!(
            events(&reopened, "acct"),
            vec![r#"{"uid":"new"}"#.to_owned()]
        );
        assert_eq!(token(&reopened, "acct"), "new-token");
    }

    #[test]
    fn concurrent_reader_sees_the_old_or_the_complete_new_page() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calendar.sqlite");
        let setup = Db::open_at(&path).unwrap();
        let prior_rows = [row("prior")];
        setup.replace_calendar_account("acct", &prior_rows).unwrap();
        setup
            .put_calendar_sync("acct", "test-provider", "old-token", 1, 2)
            .unwrap();
        drop(setup);

        let done = Arc::new(AtomicBool::new(false));
        let writer_path = path.clone();
        let writer_done = Arc::clone(&done);
        let writer = std::thread::spawn(move || {
            let db = Db::open_at(&writer_path).unwrap();
            for page in 1..=40 {
                let first_uid = format!("p{page}-a");
                let second_uid = format!("p{page}-b");
                let rows = [row(&first_uid), row(&second_uid)];
                let previous_uids = if page == 1 {
                    vec!["prior".to_owned()]
                } else {
                    vec![format!("p{}-a", page - 1), format!("p{}-b", page - 1)]
                };
                let applied = db
                    .apply_calendar_page(
                        "acct",
                        &CalendarPageWrite::Delta {
                            rows: &rows,
                            tombstones: CalendarTombstones::Uids(&previous_uids),
                        },
                        &cursor(&format!("t{page}")),
                    )
                    .unwrap();
                assert_eq!(
                    applied,
                    CalendarPageApplied::Applied {
                        events_changed: true
                    }
                );
            }
            writer_done.store(true, Ordering::Release);
        });

        let reader_path = path.clone();
        let reader_done = Arc::clone(&done);
        let reader = std::thread::spawn(move || {
            let db = Db::open_at(&reader_path).unwrap();
            let mut observations = 0;
            let mut violations = Vec::new();
            let mut saw_done = false;
            let mut last_token = String::new();
            loop {
                db.conn().execute_batch("BEGIN").unwrap();
                let observed_events = events(&db, "acct");
                let observed_token = token(&db, "acct");
                db.conn().execute_batch("COMMIT").unwrap();
                observations += 1;
                last_token.clone_from(&observed_token);

                let valid = if observed_token == "old-token" {
                    observed_events == vec![r#"{"uid":"prior"}"#.to_owned()]
                } else if let Some(page_number) = observed_token
                    .strip_prefix('t')
                    .and_then(|value| value.parse::<usize>().ok())
                    .filter(|page| (1..=40).contains(page))
                {
                    let first_uid = format!("p{page_number}-a");
                    let second_uid = format!("p{page_number}-b");
                    observed_events
                        == vec![
                            format!(r#"{{"uid":"{first_uid}"}}"#),
                            format!(r#"{{"uid":"{second_uid}"}}"#),
                        ]
                } else {
                    false
                };
                if !valid {
                    violations.push(format!(
                        "token {observed_token:?} with events {observed_events:?}"
                    ));
                }

                if saw_done {
                    break;
                }
                if reader_done.load(Ordering::Acquire) {
                    saw_done = true;
                }
            }
            (observations, violations, last_token)
        });

        writer.join().unwrap();
        let (observations, violations, last_token) = reader.join().unwrap();
        assert!(observations > 0, "reader made no observations");
        assert!(
            violations.is_empty(),
            "inconsistent page snapshots: {violations:?}"
        );
        assert_eq!(
            last_token, "t40",
            "reader's final snapshot must include page 40"
        );
    }

    #[test]
    fn reminder_claim_has_one_winner_across_two_connections() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.sqlite");
        let setup = Db::open_at(&path).unwrap();
        drop(setup);
        let barrier = Arc::new(Barrier::new(2));
        let threads = (0..2)
            .map(|_| {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let db = Db::open_at(&path).unwrap();
                    barrier.wait();
                    db.claim_calendar_reminder("cal:acct/series@1000+10", 5_000)
                        .unwrap()
                })
            })
            .collect::<Vec<_>>();
        let winners = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .filter(|won| *won)
            .count();
        assert_eq!(winners, 1);
        let db = Db::open_at(&path).unwrap();
        let claims: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM calendar_reminder_claims WHERE source_ref = ?1",
                ["cal:acct/series@1000+10"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(claims, 1);
    }

    #[test]
    fn reminder_claim_survives_inbox_dismissal() {
        let db = Db::open_memory().unwrap();
        let source_ref = "cal:acct/series@1000+10";
        assert!(db.claim_calendar_reminder(source_ref, 5_000).unwrap());
        let id = db
            .put_notification("calendar_reminder", source_ref, "msg", "")
            .unwrap();
        db.delete_notification(id).unwrap();
        assert!(!db.claim_calendar_reminder(source_ref, 5_001).unwrap());
    }

    #[test]
    fn reminder_claim_keeps_two_lead_times_and_two_occurrences_apart() {
        let db = Db::open_memory().unwrap();
        for (uid, occurrence_start_ms) in [("series-a", 1_000), ("series-b", 2_000)] {
            for trigger_mins in [5, 10] {
                let reminder = crate::calendar::DueReminder {
                    event_id: format!("acct/{uid}"),
                    notification_source: "acct".to_owned(),
                    title: "event".to_owned(),
                    location: String::new(),
                    url: String::new(),
                    occurrence_start_ms,
                    trigger_mins,
                    starts_in_mins: 0,
                };
                assert!(
                    db.claim_calendar_reminder(&reminder.source_ref(), 5_000)
                        .unwrap()
                );
            }
        }
    }

    #[test]
    fn reminder_claim_keeps_account_resource_series_and_recurrence_apart() {
        let db = Db::open_memory().unwrap();
        let identities = [
            "acct-a:resource-a:series",
            "acct-b:resource-a:series",
            "acct-a:resource-b:series",
            "acct-a:resource-a:other-series",
            "acct-a:resource-a:series:recurrence-1",
        ];
        for event_id in identities {
            let reminder = crate::calendar::DueReminder {
                event_id: event_id.to_owned(),
                notification_source: "acct-a".to_owned(),
                title: "event".to_owned(),
                location: String::new(),
                url: String::new(),
                occurrence_start_ms: 1_000,
                trigger_mins: 10,
                starts_in_mins: 0,
            };
            assert!(
                db.claim_calendar_reminder(&reminder.source_ref(), 5_000)
                    .unwrap(),
                "event identity must participate in the reminder key: {event_id}"
            );
        }
    }

    #[test]
    fn reminder_claim_prunes_only_claims_past_retention() {
        let db = Db::open_memory().unwrap();
        let source_ref = "cal:acct/series@1000+10";
        assert!(db.claim_calendar_reminder(source_ref, 1_000).unwrap());
        assert!(
            !db.claim_calendar_reminder(source_ref, 1_000 + REMINDER_CLAIM_RETENTION_MS - 1,)
                .unwrap()
        );
        assert!(
            db.claim_calendar_reminder(source_ref, 1_000 + REMINDER_CLAIM_RETENTION_MS + 1,)
                .unwrap()
        );
    }

    #[test]
    fn reminder_claim_error_is_an_error_not_a_win() {
        let db = Db::open_memory().unwrap();
        assert!(db.claim_calendar_reminder("", 5_000).is_err());
        db.conn()
            .execute_batch("DROP TABLE calendar_reminder_claims")
            .unwrap();
        assert!(
            db.claim_calendar_reminder("cal:acct/series@1000+10", 5_000)
                .is_err()
        );
    }

    #[test]
    fn calendar_diagnostics_round_trip_and_overwrite() {
        let db = Db::open_memory().unwrap();
        db.put_calendar_diagnostics(
            "b",
            &CalendarDiagnosticCounts {
                other: 3,
                ..Default::default()
            },
        )
        .unwrap();
        db.put_calendar_diagnostics(
            "a",
            &CalendarDiagnosticCounts {
                quarantined_events: 1,
                unresolved_zones: 2,
                ..Default::default()
            },
        )
        .unwrap();
        let rows = db.calendar_diagnostics().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].account, "a");
        assert_eq!(
            rows[0].counts,
            CalendarDiagnosticCounts {
                quarantined_events: 1,
                unresolved_zones: 2,
                ..Default::default()
            }
        );
        assert!(rows[0].recorded_at > 0);
        assert_eq!(rows[1].account, "b");
        assert_eq!(rows[1].counts.other, 3);
        db.put_calendar_diagnostics("a", &CalendarDiagnosticCounts::default())
            .unwrap();
        let rows = db.calendar_diagnostics().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].counts, CalendarDiagnosticCounts::default());
    }
}
