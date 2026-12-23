//! NotificationStore state — the embedded-SQLite implementation of the [`NotificationStore`] seam.
//! Sibling `impl` block (via the `conn()` accessor) so the pinned `db.rs`
//! only carries the schema DDL, not these bodies. The DB is a cache; git /
//! the live source is truth. A server backend implements this trait against
//! Postgres for shared, multi-user state.

use crate::db::Db;
use crate::store::NotificationStore;
use crate::util;
use anyhow::Result;
use rusqlite::{OptionalExtension, params, params_from_iter};

/// SQL predicate matching a pending approval request row
/// (`agent_attention` whose source ref starts with
/// [`crate::approval_request::SOURCE_PREFIX`]). Bulk clears exclude it so a
/// "mark all read" can never drop a gate decision (THE-4040). A test pins the
/// literal to `SOURCE_PREFIX`.
const PENDING_APPROVAL_ROW: &str = "(kind='agent_attention' AND issue_id LIKE 'approval:%')";

/// Admission refused because the dispatch roster already contains its maximum
/// number of active rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RosterActiveCeiling {
    pub active: usize,
    pub limit: usize,
}

impl std::fmt::Display for RosterActiveCeiling {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "dispatch roster already holds {} active rows (limit {}): finish, fail or abandon rows before dispatching more",
            self.active, self.limit
        )
    }
}

impl std::error::Error for RosterActiveCeiling {}

/// Decode a stored snake_case notification kind without splicing the stored
/// text into JSON source.
pub(crate) fn decode_notification_kind(kind: &str) -> crate::notification::NotificationKind {
    serde_json::from_value(serde_json::Value::String(kind.to_string()))
        .unwrap_or(crate::notification::NotificationKind::StatusChanged)
}

impl NotificationStore for Db {
    fn record_usage_alert(
        &self,
        claim_key: &str,
        account_window: &str,
        message: &str,
    ) -> Result<crate::store::UsageAlertWrite> {
        let tx = self.conn().unchecked_transaction()?;
        tx.execute(
            "DELETE FROM usage_alert_claims WHERE claimed_at < ?1",
            [util::now() - 30 * 24 * 3600],
        )?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO usage_alert_claims(claim_key,account_window,notification_id,claimed_at) VALUES(?1,?2,NULL,?3)",
            params![claim_key, account_window, util::now()],
        )?;
        if inserted == 0 {
            let updated = tx.execute(
                "UPDATE notifications SET message=?2 WHERE id=(SELECT notification_id FROM usage_alert_claims WHERE claim_key=?1)",
                params![claim_key, message],
            )?;
            tx.commit()?;
            return Ok(if updated == 1 {
                crate::store::UsageAlertWrite::Updated
            } else {
                crate::store::UsageAlertWrite::Suppressed
            });
        }
        // New periods retire old claims; escalation also retires the prior
        // level's unread row for the same account window.
        tx.execute(
            "UPDATE notifications SET read=1 WHERE id IN (SELECT notification_id FROM usage_alert_claims WHERE account_window=?1 AND claim_key<>?2 AND notification_id IS NOT NULL)",
            params![account_window, claim_key],
        )?;
        tx.execute(
            "DELETE FROM usage_alert_claims WHERE account_window=?1 AND claim_key<>?2",
            params![account_window, claim_key],
        )?;
        tx.execute(
            "INSERT INTO notifications(kind,issue_id,message,created_at_ms,read,worktree_path) VALUES('usage_limit',?1,?2,?3,0,'')",
            params![account_window, message, util::now()],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE usage_alert_claims SET notification_id=?2 WHERE claim_key=?1",
            params![claim_key, id],
        )?;
        tx.commit()?;
        Ok(crate::store::UsageAlertWrite::Inserted(id))
    }

    fn rearm_usage_alerts(&self, account_window: &str, keep_claim_key: Option<&str>) -> Result<()> {
        let tx = self.conn().unchecked_transaction()?;
        match keep_claim_key {
            Some(key) => {
                tx.execute(
                    "UPDATE notifications SET read=1 WHERE id IN (SELECT notification_id FROM usage_alert_claims WHERE account_window=?1 AND claim_key<>?2 AND notification_id IS NOT NULL)",
                    params![account_window, key],
                )?;
                tx.execute(
                    "DELETE FROM usage_alert_claims WHERE account_window=?1 AND claim_key<>?2",
                    params![account_window, key],
                )?;
            }
            None => {
                tx.execute(
                    "UPDATE notifications SET read=1 WHERE id IN (SELECT notification_id FROM usage_alert_claims WHERE account_window=?1 AND notification_id IS NOT NULL)",
                    params![account_window],
                )?;
                tx.execute(
                    "DELETE FROM usage_alert_claims WHERE account_window=?1",
                    params![account_window],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn rearm_usage_alert_period(&self, account_window: &str, ended_period: i64) -> Result<()> {
        let tx = self.conn().unchecked_transaction()?;
        tx.execute(
            r#"UPDATE notifications SET read=1
                WHERE id IN (
                    SELECT notification_id
                    FROM usage_alert_claims
                    WHERE account_window=?1
                      AND substr(claim_key, -length(?2)-1)='#'||?2
                      AND notification_id IS NOT NULL
                )"#,
            params![account_window, ended_period.to_string()],
        )?;
        tx.execute(
            r#"DELETE FROM usage_alert_claims
                WHERE account_window=?1
                  AND substr(claim_key, -length(?2)-1)='#'||?2"#,
            params![account_window, ended_period.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn has_cleanup_dispatch(&self, worktree_path: &str) -> Result<bool> {
        let mut statement = self.conn().prepare(
            "SELECT status, pending_worktree_path FROM agent_dispatches WHERE worktree_path=?1 OR pending_worktree_path=?1",
        )?;
        let mut rows = statement.query([worktree_path])?;
        while let Some(row) = rows.next()? {
            let status: String = row.get(0)?;
            let pending: Option<String> = row.get(1)?;
            let status = crate::issue::AgentDispatchStatus::parse(&status);
            if pending.as_deref() == Some(worktree_path)
                || status == crate::issue::AgentDispatchStatus::Keep
                || !status.is_terminal()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Append a notification.  Returns the new row id.
    fn put_notification(
        &self,
        kind: &str,
        issue_id: &str,
        message: &str,
        worktree_path: &str,
    ) -> Result<i64> {
        self.conn().execute(
            r#"INSERT INTO notifications(kind,issue_id,message,created_at_ms,read,worktree_path)
               VALUES(?1,?2,?3,?4,0,?5)"#,
            params![kind, issue_id, message, util::now(), worktree_path],
        )?;
        Ok(self.conn().last_insert_rowid())
    }

    /// Append a notification only if an identical `(kind, issue_id, message)`
    /// row doesn't already exist — the emit-once primitive for producers that
    /// re-derive the same fact every refresh (overdue, mentions) rather than
    /// diffing old-vs-new state. A changed message (e.g. a moved due date)
    /// re-arms. Returns whether a row was inserted.
    fn put_notification_once(
        &self,
        kind: &str,
        issue_id: &str,
        message: &str,
        worktree_path: &str,
    ) -> Result<bool> {
        let n = self.conn().execute(
            r#"INSERT INTO notifications(kind,issue_id,message,created_at_ms,read,worktree_path)
               SELECT ?1,?2,?3,?4,0,?5
               WHERE NOT EXISTS (
                   SELECT 1 FROM notifications
                   WHERE kind=?1 AND issue_id=?2 AND message=?3
               )"#,
            params![kind, issue_id, message, util::now(), worktree_path],
        )?;
        Ok(n > 0)
    }

    fn update_notification_message_by_source(
        &self,
        kind: &str,
        source_ref: &str,
        message: &str,
        worktree_path: &str,
    ) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE notifications SET message=?3, read=0 WHERE kind=?1 AND issue_id=?2 AND worktree_path=?4 AND message<>?3",
            params![kind, source_ref, message, worktree_path],
        )?)
    }

    fn upsert_notification_by_source(
        &self,
        kind: &str,
        source_ref: &str,
        message: &str,
        worktree_path: &str,
    ) -> Result<()> {
        self.transaction_immediate(|db| {
            let mut stmt = db.conn().prepare(
                "SELECT id, read FROM notifications
                 WHERE kind=?1 AND issue_id=?2 AND worktree_path=?3 ORDER BY id",
            )?;
            let rows = stmt
                .query_map(params![kind, source_ref, worktree_path], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);

            if let Some((keep_id, _)) = rows.first().copied() {
                let read = i64::from(rows.iter().all(|(_, read)| *read != 0));
                db.conn().execute(
                    "UPDATE notifications SET message=?2, read=?3
                     WHERE id=?1 AND (message IS NOT ?2 OR read IS NOT ?3)",
                    params![keep_id, message, read],
                )?;
                if rows.len() > 1 {
                    db.conn().execute(
                        "DELETE FROM notifications
                         WHERE kind=?1 AND issue_id=?2 AND worktree_path=?3 AND id<>?4",
                        params![kind, source_ref, worktree_path, keep_id],
                    )?;
                }
            } else {
                db.conn().execute(
                    "INSERT INTO notifications(kind,issue_id,message,created_at_ms,read,worktree_path)
                     VALUES(?1,?2,?3,?4,0,?5)",
                    params![kind, source_ref, message, util::now(), worktree_path],
                )?;
            }
            Ok(())
        })
    }

    fn put_notification_if_source_absent(
        &self,
        kind: &str,
        source_ref: &str,
        message: &str,
        worktree_path: &str,
    ) -> Result<bool> {
        self.transaction_immediate(|db| {
            let exists: bool = db.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM notifications
                 WHERE kind=?1 AND issue_id=?2 AND worktree_path=?3)",
                params![kind, source_ref, worktree_path],
                |row| row.get(0),
            )?;
            if exists {
                return Ok(false);
            }
            db.conn().execute(
                "INSERT INTO notifications(kind,issue_id,message,created_at_ms,read,worktree_path)
                 VALUES(?1,?2,?3,?4,0,?5)",
                params![kind, source_ref, message, util::now(), worktree_path],
            )?;
            Ok(true)
        })
    }

    fn put_notification_once_id(
        &self,
        kind: &str,
        issue_id: &str,
        message: &str,
        worktree_path: &str,
    ) -> Result<Option<i64>> {
        let inserted = self.put_notification_once(kind, issue_id, message, worktree_path)?;
        Ok(inserted.then(|| self.conn().last_insert_rowid()))
    }

    fn put_notification_if_unread_absent(
        &self,
        kind: &str,
        source_ref: &str,
        message: &str,
        worktree_path: &str,
    ) -> Result<Option<i64>> {
        let inserted = self.conn().execute(
            r#"INSERT INTO notifications(kind,issue_id,message,created_at_ms,read,worktree_path)
               SELECT ?1,?2,?3,?4,0,?5
               WHERE NOT EXISTS (
                   SELECT 1 FROM notifications
                   WHERE kind=?1 AND issue_id=?2 AND message=?3 AND read=0
               )"#,
            params![kind, source_ref, message, util::now(), worktree_path],
        )?;
        Ok((inserted > 0).then(|| self.conn().last_insert_rowid()))
    }

    fn has_notification(&self, kind: &str, issue_id: &str) -> Result<bool> {
        let n: i64 = self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM notifications WHERE kind=?1 AND issue_id=?2)",
            params![kind, issue_id],
            |r| r.get(0),
        )?;
        Ok(n != 0)
    }

    /// All unread notifications, newest first.
    fn get_unread_notifications(&self) -> Result<Vec<crate::notification::Notification>> {
        self.notifications_query(
            "SELECT id,kind,issue_id,message,created_at_ms,read,worktree_path \
             FROM notifications WHERE read=0 ORDER BY created_at_ms DESC, id DESC",
            usize::MAX,
        )
    }

    /// Unread notifications, newest first, capped at `limit`.
    fn get_unread_notifications_limited(
        &self,
        limit: usize,
    ) -> Result<Vec<crate::notification::Notification>> {
        self.notifications_query(
            "SELECT id,kind,issue_id,message,created_at_ms,read,worktree_path \
             FROM notifications WHERE read=0 ORDER BY created_at_ms DESC, id DESC",
            limit,
        )
    }

    /// All notifications (read and unread), newest first, capped at `limit`.
    fn get_all_notifications(
        &self,
        limit: usize,
    ) -> Result<Vec<crate::notification::Notification>> {
        self.notifications_query(
            "SELECT id,kind,issue_id,message,created_at_ms,read,worktree_path \
             FROM notifications ORDER BY created_at_ms DESC, id DESC",
            limit,
        )
    }

    fn get_inbox_item_notifications(
        &self,
        limit: usize,
    ) -> Result<Vec<crate::notification::Notification>> {
        self.notifications_query(
            "SELECT id,kind,issue_id,message,created_at_ms,read,worktree_path \
             FROM notifications WHERE kind='inbox_item' \
             ORDER BY created_at_ms DESC, id DESC",
            limit,
        )
    }

    fn list_notifications(
        &self,
        kind: Option<&str>,
        unread_only: bool,
        since: Option<i64>,
        worktree: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<crate::notification::Notification>, usize)> {
        let tx = self.conn().unchecked_transaction()?;
        let unread_total: i64 = tx.query_row(
            "SELECT COUNT(*) FROM notifications WHERE read=0",
            [],
            |row| row.get(0),
        )?;
        let mut stmt = tx.prepare(
            "SELECT id,kind,issue_id,message,created_at_ms,read,worktree_path \
             FROM notifications \
             WHERE (?1 IS NULL OR kind=?1) \
               AND (?2=0 OR read=0) \
               AND (?3 IS NULL OR created_at_ms>=?3) \
               AND (?4 IS NULL OR worktree_path=?4) \
             ORDER BY created_at_ms DESC, id DESC LIMIT ?5",
        )?;
        let rows = stmt.query_map(
            params![
                kind,
                unread_only,
                since,
                worktree,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |row| {
                let kind = row.get::<_, String>(1)?;
                Ok(crate::notification::Notification {
                    id: row.get(0)?,
                    kind: decode_notification_kind(&kind),
                    source_ref: row.get(2)?,
                    message: row.get(3)?,
                    created_at_ms: row.get(4)?,
                    read: row.get::<_, i64>(5)? != 0,
                    worktree_path: row.get(6)?,
                })
            },
        )?;
        let notifications = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        tx.commit()?;
        Ok((
            notifications,
            usize::try_from(unread_total).unwrap_or(usize::MAX),
        ))
    }

    fn get_latest_notification_by_source(
        &self,
        source_ref: &str,
    ) -> Result<Option<crate::notification::Notification>> {
        let row = self
            .conn()
            .query_row(
                "SELECT id,kind,issue_id,message,created_at_ms,read,worktree_path \
                 FROM notifications WHERE issue_id=?1 \
                 ORDER BY created_at_ms DESC, id DESC LIMIT 1",
                [source_ref],
                |row| {
                    let kind_name = row.get::<_, String>(1)?;
                    let kind = decode_notification_kind(&kind_name);
                    Ok(crate::notification::Notification {
                        id: row.get(0)?,
                        kind,
                        source_ref: row.get(2)?,
                        message: row.get(3)?,
                        created_at_ms: row.get(4)?,
                        read: row.get::<_, i64>(5)? != 0,
                        worktree_path: row.get(6)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Inbox ordering keeps every unread row ahead of read history.
    fn get_inbox_notifications(
        &self,
        limit: usize,
    ) -> Result<Vec<crate::notification::Notification>> {
        self.notifications_query(
            "SELECT id,kind,issue_id,message,created_at_ms,read,worktree_path \
             FROM notifications ORDER BY read ASC, created_at_ms DESC, id DESC",
            limit,
        )
    }

    /// Mark a single notification as read.
    fn mark_notification_read(&self, id: i64) -> Result<usize> {
        Ok(self
            .conn()
            .execute("UPDATE notifications SET read=1 WHERE id=?1", params![id])?)
    }

    fn mark_notification_read_by_source(
        &self,
        kind: &str,
        source_ref: &str,
        worktree_path: &str,
    ) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE notifications SET read=1 WHERE kind=?1 AND issue_id=?2 AND worktree_path=?3 AND read=0",
            params![kind, source_ref, worktree_path],
        )?)
    }

    fn mark_kind_read_for_worktree(&self, kind: &str, worktree_path: &str) -> Result<usize> {
        Ok(self.conn().execute(
            &format!(
                "UPDATE notifications SET read=1 WHERE kind=?1 AND worktree_path=?2 AND read=0 AND NOT {PENDING_APPROVAL_ROW}"
            ),
            params![kind, worktree_path],
        )?)
    }

    fn expire_failures(&self, cutoff: i64) -> Result<usize> {
        Ok(self.conn().execute(
            "UPDATE notifications SET read=1 WHERE read=0 AND kind IN ('process_failed','agent_failed','test_failed') AND created_at_ms < ?1",
            params![cutoff],
        )?)
    }

    /// Mark all notifications as read. A pending approval request
    /// (`agent_attention` with an `approval:` source ref) is never touched: only
    /// `approvals.resolve`/`answer` retire it (THE-4040).
    fn mark_all_notifications_read(&self) -> Result<()> {
        self.conn().execute(
            &format!(
                "UPDATE notifications SET read=1 WHERE read IS NOT 1 AND NOT {PENDING_APPROVAL_ROW}"
            ),
            [],
        )?;
        Ok(())
    }

    /// Repo-scoped clear: one statement carrying the same three arms as
    /// [`crate::notification_scope::shows_in_repo_inbox`], so the clear covers
    /// exactly what the inbox displays (THE-68).
    fn mark_notifications_read_scoped(
        &self,
        repo_paths: &[String],
        all_known: &[String],
    ) -> Result<()> {
        // Placeholder lists built from the slice lengths, mirroring
        // `Db::unread_counts_for_kinds`; SQLite rejects an empty `IN ()`, so
        // each arm is omitted when its slice is empty.
        let mut arms = vec!["worktree_path = ''".to_string()];
        if !repo_paths.is_empty() {
            let ph = std::iter::repeat_n("?", repo_paths.len())
                .collect::<Vec<_>>()
                .join(",");
            arms.push(format!("worktree_path IN ({ph})"));
        }
        // An EMPTY `all_known` means the registry knows nothing, so nothing can
        // be attributed to another repo and the fail-open arm degenerates to
        // "every row" — alarming-looking but correct: dropping the arm entirely
        // leaves the statement marking everything read, which is the same
        // answer the display filter gives.
        if all_known.is_empty() {
            self.mark_all_notifications_read()?;
            return Ok(());
        }
        let ph = std::iter::repeat_n("?", all_known.len())
            .collect::<Vec<_>>()
            .join(",");
        arms.push(format!("worktree_path NOT IN ({ph})"));
        let sql = format!(
            "UPDATE notifications SET read=1 WHERE read IS NOT 1 AND NOT {PENDING_APPROVAL_ROW} AND ({})",
            arms.join("\n    OR ")
        );
        let binds = repo_paths.iter().chain(all_known.iter());
        self.conn()
            .execute(&sql, rusqlite::params_from_iter(binds))?;
        Ok(())
    }

    fn mark_notifications_read_for_worktree(&self, worktree_path: &str) -> Result<()> {
        self.conn().execute(
            &format!(
                "UPDATE notifications SET read=1 WHERE worktree_path=?1 AND read IS NOT 1 AND NOT {PENDING_APPROVAL_ROW}"
            ),
            params![worktree_path],
        )?;
        Ok(())
    }

    /// Get unread notification counts grouped by worktree_path.
    /// Returns a map from worktree_path to count of unread notifications.
    /// Unread notification counts grouped by worktree, restricted to `counted_kinds`
    /// (the config-derived non-`info` kinds). Informational kinds are excluded by
    /// passing only the counted set, so lifecycle events never inflate the badge.
    /// An empty slice yields an empty map.
    fn get_unread_counts_by_worktree(
        &self,
        counted_kinds: &[&str],
    ) -> Result<std::collections::BTreeMap<String, usize>> {
        self.unread_counts_for_kinds(counted_kinds)
    }

    /// Alert counts grouped by worktree, restricted to `alert_kinds` (the
    /// config-derived `alert`-priority kinds). Drives the red ⚑ flag badge. An
    /// empty slice yields an empty map (no flag).
    fn get_alert_counts_by_worktree(
        &self,
        alert_kinds: &[&str],
    ) -> Result<std::collections::BTreeMap<String, usize>> {
        self.unread_counts_for_kinds(alert_kinds)
    }

    /// Delete a single notification row (dismiss).
    fn delete_notification(&self, id: i64) -> Result<usize> {
        Ok(self
            .conn()
            .execute("DELETE FROM notifications WHERE id=?1", params![id])?)
    }

    /// Delete every notification except unread pending approval requests, which
    /// survive (only resolving or granting the approval retires them). Returns
    /// the number of rows deleted.
    fn delete_all_notifications(&self) -> Result<usize> {
        Ok(self.conn().execute(
            &format!(
                "DELETE FROM notifications WHERE NOT ({PENDING_APPROVAL_ROW} AND read IS NOT 1)"
            ),
            [],
        )?)
    }

    fn put_attention_ack(
        &self,
        worktree_path: &str,
        reason: &str,
        since: Option<i64>,
        episode: crate::attention::Episode,
    ) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO attention_acks(worktree_path,reason,since,episode,acked_at)
               VALUES(?1,?2,?3,?4,?5)
               ON CONFLICT(worktree_path,reason) DO UPDATE SET
                 since=excluded.since, episode=excluded.episode, acked_at=excluded.acked_at
               WHERE attention_acks.since IS NOT excluded.since
                  OR attention_acks.episode IS NOT excluded.episode
                  OR (excluded.since IS NULL AND excluded.episode = 0
                      AND attention_acks.acked_at > 0
                      AND ?5 - attention_acks.acked_at > ?6)"#,
            params![
                worktree_path,
                reason,
                since,
                episode as i64,
                util::now(),
                crate::attention::IDENTITYLESS_ACK_TTL_SECS
            ],
        )?;
        Ok(())
    }

    fn list_attention_acks(&self) -> Result<Vec<crate::attention::AttentionAckRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT worktree_path, reason, since, episode, acked_at FROM attention_acks",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(crate::attention::AttentionAckRow {
                    worktree_path: r.get::<_, String>(0)?,
                    reason: r.get::<_, String>(1)?,
                    since: r.get::<_, Option<i64>>(2)?,
                    episode: r.get::<_, i64>(3)? as u64,
                    acked_at: r.get::<_, i64>(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn delete_attention_ack(&self, worktree_path: &str, reason: Option<&str>) -> Result<()> {
        match reason {
            Some(r) => self.conn().execute(
                "DELETE FROM attention_acks WHERE worktree_path=?1 AND reason=?2",
                params![worktree_path, r],
            )?,
            None => self.conn().execute(
                "DELETE FROM attention_acks WHERE worktree_path=?1",
                params![worktree_path],
            )?,
        };
        Ok(())
    }

    fn prune_attention_acks(&self, max_age_secs: i64) -> Result<usize> {
        let cutoff = util::now().saturating_sub(max_age_secs);
        // `acked_at > 0` spares pre-v50 rows migrated with an unknown stamp:
        // they are aged out by `attention::ack_expired`, not deleted blind.
        Ok(self.conn().execute(
            "DELETE FROM attention_acks WHERE acked_at > 0 AND acked_at < ?1",
            params![cutoff],
        )?)
    }

    fn put_session_attention(&self, a: &crate::osc_attention::SessionAttention) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO session_attention(session,worktree_path,title,body,since)
               VALUES(?1,?2,?3,?4,?5)
               ON CONFLICT(session) DO UPDATE SET
                 worktree_path=excluded.worktree_path, title=excluded.title,
                 body=excluded.body, since=excluded.since
               WHERE session_attention.worktree_path IS NOT excluded.worktree_path
                  OR session_attention.title IS NOT excluded.title
                  OR session_attention.body IS NOT excluded.body
                  OR session_attention.since IS NOT excluded.since"#,
            params![a.session, a.worktree_path, a.title, a.body, a.since],
        )?;
        Ok(())
    }

    fn clear_session_attention(&self, session: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM session_attention WHERE session=?1",
            params![session],
        )?;
        Ok(())
    }

    fn clear_session_attention_for_worktree(&self, worktree_path: &str) -> Result<usize> {
        Ok(self.conn().execute(
            "DELETE FROM session_attention WHERE worktree_path=?1",
            params![worktree_path],
        )?)
    }

    fn clear_all_session_attention(&self) -> Result<()> {
        self.conn().execute("DELETE FROM session_attention", [])?;
        Ok(())
    }

    fn list_session_attention(&self) -> Result<Vec<crate::osc_attention::SessionAttention>> {
        let conn = self.conn();
        // Oldest `since` first: the longest-waiting hand leads, matching the
        // attention sort's tie-break.
        let mut stmt = conn.prepare(
            "SELECT session, worktree_path, title, body, since \
             FROM session_attention ORDER BY since ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(crate::osc_attention::SessionAttention {
                    session: r.get::<_, String>(0)?,
                    worktree_path: r.get::<_, String>(1)?,
                    title: r.get::<_, String>(2)?,
                    body: r.get::<_, String>(3)?,
                    since: r.get::<_, i64>(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn prune_session_attention(&self, max_age_secs: i64) -> Result<usize> {
        let cutoff = util::now().saturating_sub(max_age_secs);
        Ok(self.conn().execute(
            "DELETE FROM session_attention WHERE since < ?1",
            params![cutoff],
        )?)
    }

    /// Record a new agent dispatch. Returns the new row id. Admission stops at
    /// [`Db::ROSTER_ACTIVE_LIMIT`] so the active roster remains complete for
    /// safety readers that use the same cap. Callers using an IMMEDIATE
    /// transaction make the count and insert atomic; direct callers can
    /// overshoot only if concurrent writers race between those statements.
    fn put_agent_dispatch(&self, new: crate::issue::NewDispatch<'_>) -> Result<i64> {
        for (field, value) in [
            ("issue_id", Some(new.issue_id)),
            ("worktree_path", Some(new.worktree_path)),
            ("agent_name", Some(new.agent_name)),
            ("stage", new.stage),
            ("session_id", new.session_id),
            ("artifact_path", new.artifact_path),
            ("chunk_path", new.chunk_path),
        ] {
            if let Some(value) = value {
                crate::pipeline_report::dispatch_text_field(field, value)
                    .map_err(anyhow::Error::new)?;
            }
        }
        use crate::issue::AgentDispatchStatus as S;

        let active_statuses = [
            S::Queued,
            S::Spawning,
            S::Running,
            S::WaitingHuman,
            S::PrOpen,
        ];
        let statuses = active_statuses
            .iter()
            .map(|status| status.as_str().to_string())
            .collect::<Vec<_>>();
        let placeholders = (1..=statuses.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let active: i64 = self.conn().query_row(
            &format!("SELECT COUNT(*) FROM agent_dispatches WHERE status IN ({placeholders})"),
            params_from_iter(statuses.iter()),
            |row| row.get(0),
        )?;
        let active = usize::try_from(active)?;
        if active >= Db::ROSTER_ACTIVE_LIMIT {
            return Err(anyhow::Error::new(RosterActiveCeiling {
                active,
                limit: Db::ROSTER_ACTIVE_LIMIT,
            }));
        }
        // The typed trust class (v110): a stage row can never be mistaken for
        // a plain dispatch by a later NULL-inferring reader.
        let kind = if new.stage.is_some_and(|s| !s.trim().is_empty()) {
            "stage"
        } else {
            "plain"
        };
        // The default handoff path contains the allocated row id. Keep its
        // assignment in the same savepoint as insertion so every caller,
        // including low-level daemon/API paths, creates a publishable stage
        // identity rather than a permanently artifactless stage row. This
        // savepoint also composes with callers that already own a transaction.
        self.conn()
            .execute_batch("SAVEPOINT put_dispatch_artifact")?;
        let inserted = (|| -> Result<i64> {
            self.conn().execute(
                r#"INSERT INTO agent_dispatches
                     (issue_id,worktree_path,agent_name,dispatched_at_ms,status,
                      stage,parent_id,session_id,artifact_path,chunk_path,dispatch_kind)
                   VALUES(?1,?2,?3,?4,'queued',?5,?6,?7,?8,?9,?10)"#,
                params![
                    new.issue_id,
                    new.worktree_path,
                    new.agent_name,
                    // MILLISECONDS: the column is `dispatched_at_ms` and every
                    // reader treats it as such (the board's age, the sidebar's
                    // blocked-since). `util::now()` here stored seconds, which made
                    // a fresh row read as dispatched in 1970.
                    util::now_ms(),
                    new.stage,
                    new.parent_id,
                    new.session_id,
                    new.artifact_path,
                    new.chunk_path,
                    kind,
                ],
            )?;
            let id = self.conn().last_insert_rowid();
            if let Some(stage) = new.stage
                && new.artifact_path.is_none()
            {
                let artifact = crate::pipeline_run::artifact_path(new.issue_id, stage, id);
                self.conn().execute(
                    "UPDATE agent_dispatches SET artifact_path=?1 WHERE id=?2",
                    params![artifact, id],
                )?;
            }
            Ok(id)
        })();
        match inserted {
            Ok(id) => {
                self.conn().execute_batch("RELEASE put_dispatch_artifact")?;
                Ok(id)
            }
            Err(error) => {
                self.conn().execute_batch(
                    "ROLLBACK TO put_dispatch_artifact; RELEASE put_dispatch_artifact",
                )?;
                Err(error)
            }
        }
    }

    /// Update the status of a dispatch. Stores the typed status's canonical
    /// `as_str()` form, so the column can never drift to a value
    /// [`AgentDispatchStatus::parse`](crate::issue::AgentDispatchStatus::parse)
    /// does not round-trip.
    fn update_dispatch_status(
        &self,
        id: i64,
        status: crate::issue::AgentDispatchStatus,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE agent_dispatches SET status=?1 WHERE id=?2",
            params![status.as_str(), id],
        )?;
        Ok(())
    }

    /// Stamp a dispatched row with the session running it and the artifact it
    /// will produce. A zero-row UPDATE (a stale id) is `Ok(())`, not an error:
    /// the caller has already read the row to decide what to stamp, so a miss
    /// means the row vanished between read and stamp — the roster is a
    /// cache-side ledger, and there is nothing to surface for it.
    fn stamp_dispatch_run(&self, id: i64, session_id: &str, artifact_path: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE agent_dispatches SET session_id=?1, artifact_path=?2, \
             run_gen=run_gen+1, exit_code=NULL, exited_at_ms=NULL, native_session_id=NULL, \
             daemon_epoch=CASE WHEN session_id=?1 THEN daemon_epoch END WHERE id=?3",
            params![session_id, artifact_path, id],
        )?;
        Ok(())
    }

    /// Append (read-modify-write) a note on a dispatch row — the daemon's
    /// transport-retry observer's ledger (THE-86). Replaces rather than
    /// appends when the row had no note; multi-line when a relaunch failure
    /// rides under a prior attempt note. Like [`Self::stamp_dispatch_run`], a
    /// zero-row UPDATE is `Ok(())`: the row was read to decide what to write,
    /// so a miss means it vanished between read and write.
    fn stamp_dispatch_note(&self, id: i64, note: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE agent_dispatches SET note=?1 WHERE id=?2",
            params![note, id],
        )?;
        Ok(())
    }

    fn set_dispatch_autonomy(&self, id: i64, autonomy: &str) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE agent_dispatches SET autonomy=?1 WHERE id=?2",
            params![autonomy, id],
        )?;
        Ok(changed > 0)
    }

    fn set_dispatch_automation(&self, id: i64, autonomy: &str, rule_id: &str) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE agent_dispatches SET autonomy=?1, automation_rule=?2 WHERE id=?3",
            params![autonomy, rule_id, id],
        )?;
        Ok(changed > 0)
    }

    fn dispatch_automation(&self, id: i64) -> Result<(Option<String>, Option<String>)> {
        Ok(self
            .conn()
            .query_row(
                "SELECT autonomy, automation_rule FROM agent_dispatches WHERE id=?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or((None, None)))
    }

    fn dispatch_autonomy(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT autonomy FROM agent_dispatches WHERE id=?1",
                params![id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// The dispatch row currently (or most recently) run by a daemon session —
    /// the transport-retry observer's row resolution (THE-86). Same rule as
    /// [`Self::dispatch_for_worktree`]: newest stamp wins; `session_id` is
    /// unique per launch, so in practice the match is exact.
    fn dispatch_by_session(&self, session_id: &str) -> Result<Option<crate::issue::AgentDispatch>> {
        Ok(self
            .conn()
            .query_row(
                &format!(
                    "SELECT {DISPATCH_COLS} FROM agent_dispatches WHERE session_id=?1 \
                     ORDER BY dispatched_at_ms DESC, id DESC LIMIT 1"
                ),
                params![session_id],
                map_dispatch,
            )
            .optional()?)
    }

    /// The whole roster, newest first, with stored status strings coerced
    /// through [`AgentDispatchStatus::parse`](crate::issue::AgentDispatchStatus::parse)
    /// (unknown → `Unknown`, never an error).
    fn list_dispatches(&self) -> Result<Vec<crate::issue::AgentDispatch>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {DISPATCH_COLS} FROM agent_dispatches ORDER BY dispatched_at_ms DESC, id DESC"
        ))?;
        let rows = stmt
            .query_map([], map_dispatch)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// One dispatch row by id (typed), coerced like [`Self::list_dispatches`].
    fn get_dispatch(&self, id: i64) -> Result<Option<crate::issue::AgentDispatch>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {DISPATCH_COLS} FROM agent_dispatches WHERE id=?1"),
                params![id],
                map_dispatch,
            )
            .optional()?)
    }

    /// Find the dispatch id for a worktree path (most recent, if any).
    fn dispatch_for_worktree(&self, worktree_path: &str) -> Result<Option<i64>> {
        Ok(self.conn()
            .query_row(
                "SELECT id FROM agent_dispatches WHERE worktree_path=?1 ORDER BY dispatched_at_ms DESC, id DESC LIMIT 1",
                params![worktree_path],
                |r| r.get::<_, i64>(0),
            )
            .optional()?)
    }

    /// The dispatch timestamp (`dispatched_at_ms`) of a worktree's most recent
    /// agent dispatch, if any. Read at resurrection to age a persisted
    /// running/active agent signal through [`crate::activity::coerce_stale`], so a
    /// phantom forever-running dot from a session killed mid-run is downgraded.
    /// Wrapped in [`crate::issue::normalize_dispatch_ms`] like every other read
    /// of this column — this row never passes through `map_dispatch`, and
    /// a seconds stamp must age nowhere as milliseconds.
    fn dispatch_dispatched_at_ms(&self, worktree_path: &str) -> Result<Option<i64>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT dispatched_at_ms FROM agent_dispatches WHERE worktree_path=?1 \
                 ORDER BY dispatched_at_ms DESC, id DESC LIMIT 1",
                params![worktree_path],
                |r| Ok(crate::issue::normalize_dispatch_ms(r.get(0)?)),
            )
            .optional()?)
    }

    /// Find the dispatch id and originating issue id for a worktree path.
    fn dispatch_info_for_worktree(&self, worktree_path: &str) -> Result<Option<(i64, String)>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id, issue_id FROM agent_dispatches WHERE worktree_path=?1 \
                 ORDER BY dispatched_at_ms DESC, id DESC LIMIT 1",
                params![worktree_path],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?)
    }

    fn dispatch_for_exit(
        &self,
        worktree_path: &str,
        session_id: Option<&str>,
    ) -> Result<crate::issue::ExitAttribution> {
        use crate::issue::{DispatchRunRef, ExitAttribution};
        // Rule 1 — identity, fail closed. Matched on its own, NOT scoped to the
        // worktree: a daemon session id is unique per launch, and the pane's
        // path can legitimately differ from the recorded one (symlinked /
        // non-canonical checkout). A miss is Stale, never a path fallback.
        if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
            let hit = self
                .conn()
                .query_row(
                    "SELECT id, issue_id, run_gen FROM agent_dispatches WHERE session_id=?1 \
                     ORDER BY dispatched_at_ms DESC, id DESC LIMIT 1",
                    params![sid],
                    |r| {
                        Ok(DispatchRunRef {
                            id: r.get(0)?,
                            issue_id: r.get(1)?,
                            session_id: sid.to_string(),
                            run_gen: r.get(2)?,
                        })
                    },
                )
                .optional()?;
            if let Some(run) = hit {
                return Ok(ExitAttribution::Exact(run));
            }
        }
        // A non-empty session id that matches no row is Stale, full stop
        // (THE-733): in daemon mode EVERY pane has a session id, so letting a
        // miss fall back to "the worktree's one session-less active row" let
        // a plain shell's exit stamp the agent's row. UI tracker dispatches
        // bind their pane's session to the row before attributing instead
        // (`bind_dispatch_session`).
        if session_id.is_some_and(|s| !s.is_empty()) {
            return Ok(ExitAttribution::Stale);
        }
        // Rule 2 — identity-less: exactly one ACTIVE row for the worktree. The
        // active test runs through the typed status (never a SQL string list),
        // so `Unknown` is neither active nor terminal and a corrupt row can't
        // steal the stamp either.
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, issue_id, status, COALESCE(session_id,''), run_gen \
             FROM agent_dispatches WHERE worktree_path=?1 \
             ORDER BY dispatched_at_ms DESC, id DESC",
        )?;
        let mut rows = stmt.query(params![worktree_path])?;
        let mut found: Option<DispatchRunRef> = None;
        while let Some(r) = rows.next()? {
            let status = crate::issue::AgentDispatchStatus::parse(&r.get::<_, String>(2)?);
            if !status.is_active() {
                continue;
            }
            let row_sid: String = r.get(3)?;
            if found.is_some() {
                return Ok(ExitAttribution::Ambiguous);
            }
            found = Some(DispatchRunRef {
                id: r.get(0)?,
                issue_id: r.get(1)?,
                session_id: row_sid,
                run_gen: r.get(4)?,
            });
        }
        Ok(match found {
            Some(run) => ExitAttribution::Legacy(run),
            None => ExitAttribution::NoRow,
        })
    }
}

/// A reap candidate, its run identity, and its latest daemon park note id.
pub type ReapDispatchSnapshot = (
    crate::issue::AgentDispatch,
    crate::issue::DispatchRunRef,
    Option<i64>,
);

impl Db {
    /// Mark every id in `ids` read inside one transaction (one commit instead
    /// of one autocommit per id). Unknown ids are skipped.
    pub fn mark_notifications_read_many(&self, ids: &[i64]) -> Result<()> {
        self.transaction(|db| {
            for id in ids {
                db.mark_notification_read(*id)?;
            }
            Ok(())
        })
    }

    /// Quiet a batch of worktrees inside one transaction: for each
    /// `(worktree_path, reason, since, episode)` put the attention ack, mark the
    /// worktree's inbox rows read and lower its live session hands.
    pub fn ack_attention_many(
        &self,
        targets: &[(String, String, Option<i64>, crate::attention::Episode)],
    ) -> Result<()> {
        self.transaction(|db| {
            for (path, reason, since, episode) in targets {
                db.put_attention_ack(path, reason, *since, *episode)?;
                db.mark_notifications_read_for_worktree(path)?;
                db.clear_session_attention_for_worktree(path)?;
            }
            Ok(())
        })
    }
}

impl Db {
    /// List the unbounded dispatch roster for tests and non-display callers.
    /// Display paths should use [`Self::list_dispatch_roster_window`]. This
    /// projection never reads or decodes note and report bodies.
    pub fn list_dispatch_roster(&self) -> Result<Vec<crate::issue::AgentDispatch>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {ROSTER_DISPATCH_COLS} FROM agent_dispatches \
             ORDER BY dispatched_at_ms DESC, id DESC"
        ))?;
        let rows = stmt
            .query_map([], map_roster_dispatch)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Maximum active roster rows read for display safety derivations.
    pub const ROSTER_ACTIVE_LIMIT: usize = 4096;
    /// Maximum newest finished roster rows retained in display snapshots.
    pub const ROSTER_HISTORY_LIMIT: usize = 2048;

    /// Read every active row up to the safety cap plus the newest finished
    /// history window. The returned flag is true when either part overflowed.
    /// A zero limit disables that part; it never means unbounded.
    pub fn list_dispatch_roster_window(
        &self,
        active_limit: usize,
        history_limit: usize,
    ) -> Result<(Vec<crate::issue::AgentDispatch>, bool)> {
        use crate::issue::AgentDispatchStatus as S;

        let active = [
            S::Queued,
            S::Spawning,
            S::Running,
            S::WaitingHuman,
            S::PrOpen,
        ];
        let statuses = active
            .iter()
            .map(|status| status.as_str().to_string())
            .collect::<Vec<_>>();
        let placeholders = (1..=statuses.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let (mut active_rows, mut history_rows) = {
            let read_part = |exclude_active: bool,
                             limit: usize|
             -> Result<Vec<crate::issue::AgentDispatch>> {
                if limit == 0 {
                    return Ok(Vec::new());
                }
                let operator = if exclude_active { "NOT IN" } else { "IN" };
                let limit_index = statuses.len() + 1;
                let sql = format!(
                    "SELECT {ROSTER_DISPATCH_COLS} FROM agent_dispatches \
                 WHERE status {operator} ({placeholders}) \
                 ORDER BY dispatched_at_ms DESC, id DESC LIMIT ?{limit_index}"
                );
                let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
                let mut values = statuses
                    .iter()
                    .map(|status| status as &dyn rusqlite::ToSql)
                    .collect::<Vec<_>>();
                values.push(&fetch_limit);
                let mut statement = tx.prepare(&sql)?;
                let rows = statement.query_map(params_from_iter(values), map_roster_dispatch)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            };
            (
                read_part(false, active_limit)?,
                read_part(true, history_limit)?,
            )
        };
        tx.commit()?;
        let truncated = active_rows.len() > active_limit || history_rows.len() > history_limit;
        active_rows.truncate(active_limit);
        history_rows.truncate(history_limit);
        active_rows.append(&mut history_rows);
        active_rows.sort_by(|left, right| {
            right
                .dispatched_at_ms
                .cmp(&left.dispatched_at_ms)
                .then_with(|| right.id.cmp(&left.id))
        });
        active_rows.dedup_by_key(|row| row.id);
        Ok((active_rows, truncated))
    }

    /// List the oldest rows matching the requested statuses, plus whether
    /// additional matches were omitted. The status index keeps this bounded
    /// query independent of terminal roster history.
    pub fn list_dispatches_with_status(
        &self,
        statuses: &[crate::issue::AgentDispatchStatus],
        limit: usize,
    ) -> Result<(Vec<crate::issue::AgentDispatch>, bool)> {
        self.dispatches_with_status_ordered(statuses, limit, false, false)
    }

    /// List bounded dispatch status rows without reading report or note bodies.
    /// The truncation flag is part of the safety contract: consumers that need
    /// the complete active set must refuse or report an incomplete result.
    /// Rows come oldest first, so reconcile and stage consumers drain in
    /// dispatch order.
    pub fn list_roster_dispatches_with_status(
        &self,
        statuses: &[crate::issue::AgentDispatchStatus],
        limit: usize,
    ) -> Result<(Vec<crate::issue::AgentDispatch>, bool)> {
        self.dispatches_with_status_ordered(statuses, limit, false, true)
    }

    /// `list_roster_dispatches_with_status`, newest first: the bounded roster
    /// views (Lead status, overview) show the most recent dispatches when the
    /// active set is truncated.
    pub fn list_roster_dispatches_newest_first(
        &self,
        statuses: &[crate::issue::AgentDispatchStatus],
        limit: usize,
    ) -> Result<(Vec<crate::issue::AgentDispatch>, bool)> {
        self.dispatches_with_status_ordered(statuses, limit, true, true)
    }

    /// List bounded reaper candidates with the daemon-park note and report
    /// prefix needed for classification. Reports accepted by the write path
    /// are capped at `REPORT_MAX_CHARS`; applying the same cap in SQL also
    /// bounds legacy or manually-written rows.
    pub fn reap_dispatches_with_status(
        &self,
        statuses: &[crate::issue::AgentDispatchStatus],
        limit: usize,
    ) -> Result<(Vec<crate::issue::AgentDispatch>, bool)> {
        let (snapshots, truncated) = self.reap_dispatch_snapshots_with_status(statuses, limit)?;
        Ok((
            snapshots
                .into_iter()
                .map(|(dispatch, _, _)| dispatch)
                .collect(),
            truncated,
        ))
    }

    /// Read each reap candidate, its run identity, and the latest daemon park
    /// note id in one SQLite statement. A parked row qualifies only when its
    /// newest note is the daemon's park note; older daemon notes cannot make a
    /// later human or worker note look daemon-owned.
    pub fn reap_dispatch_snapshots_with_status(
        &self,
        statuses: &[crate::issue::AgentDispatchStatus],
        limit: usize,
    ) -> Result<(Vec<ReapDispatchSnapshot>, bool)> {
        if statuses.is_empty() {
            return Ok((Vec::new(), false));
        }
        let status_params = statuses
            .iter()
            .map(|status| status.as_str())
            .collect::<Vec<_>>();
        let placeholders = (1..=statuses.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let limit_placeholder = statuses.len() + 1;
        let sql = format!(
            "SELECT d.id, d.issue_id, d.worktree_path, d.agent_name, d.dispatched_at_ms, d.status, \
             d.stage, d.parent_id, d.session_id, d.artifact_path, \
             CASE WHEN d.status='waiting_human' THEN latest.text ELSE d.note END, \
             d.chunk_path, substr(d.report, 1, {}), d.exit_code, d.exited_at_ms, d.run_gen, \
             CASE WHEN d.status='waiting_human' THEN latest.id ELSE NULL END \
             FROM agent_dispatches d LEFT JOIN agent_dispatch_notes latest \
             ON latest.id=(SELECT id FROM agent_dispatch_notes \
             WHERE dispatch_id=d.id ORDER BY id DESC LIMIT 1) \
             WHERE d.status IN ({placeholders}) \
             AND (d.status <> 'waiting_human' OR latest.text LIKE 'reaped (daemon): %') \
             ORDER BY d.dispatched_at_ms ASC, d.id ASC LIMIT ?{limit_placeholder}",
            crate::pipeline_report::REPORT_MAX_CHARS
        );
        let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let mut values = status_params
            .iter()
            .map(|status| status as &dyn rusqlite::ToSql)
            .collect::<Vec<_>>();
        values.push(&fetch_limit);
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt
            .query_map(params_from_iter(values), |row| {
                let dispatch = map_reap_dispatch(row)?;
                let run = crate::issue::DispatchRunRef {
                    id: dispatch.id,
                    issue_id: dispatch.issue_id.clone(),
                    session_id: dispatch.session_id.clone().unwrap_or_default(),
                    run_gen: row.get(15)?,
                };
                Ok((dispatch, run, row.get(16)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let truncated = rows.len() > limit;
        rows.truncate(limit);
        Ok((rows, truncated))
    }

    /// Whether any dispatch row exists for `issue_id` at `stage`. An indexed
    /// existence probe (the `issue_id` prefix of
    /// `idx_agent_dispatches_issue_worktree`), so callers that ask per row
    /// never scan the roster or decode note and report bodies.
    pub fn has_dispatch_for_issue_stage(&self, issue_id: &str, stage: &str) -> Result<bool> {
        Ok(self.conn().query_row(
            HAS_DISPATCH_FOR_ISSUE_STAGE_SQL,
            params![issue_id, stage],
            |row| row.get::<_, bool>(0),
        )?)
    }

    /// The newest plain (stage-less) dispatch for `worktree` by `agent`, read
    /// through a scoped query instead of a whole-roster scan. Blank stages are
    /// matched with Rust's Unicode-aware trim; typed pipeline rows never fall
    /// back to plain even when their stored stage text is blank.
    pub fn latest_plain_dispatch_for_worktree_agent(
        &self,
        worktree: &str,
        agent: &str,
    ) -> Result<Option<crate::issue::AgentDispatch>> {
        let conn = self.conn();
        let sql = format!(
            "SELECT {DISPATCH_COLS} FROM agent_dispatches \
             WHERE worktree_path = ?1 AND agent_name = ?2 \
             AND (dispatch_kind IS NULL OR dispatch_kind = 'plain') \
             ORDER BY id DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![worktree, agent], map_dispatch)?;
        for row in rows {
            let dispatch = row?;
            if dispatch
                .stage
                .as_deref()
                .is_none_or(|stage| stage.trim().is_empty())
            {
                return Ok(Some(dispatch));
            }
        }
        Ok(None)
    }

    /// The newest active dispatch (Queued, Spawning, Running, WaitingHuman or
    /// PrOpen) for `worktree`. `AgentDispatchStatus::parse` has no legacy alias
    /// that coerces to an active status, so the canonical strings are complete.
    pub fn latest_active_dispatch_for_worktree(
        &self,
        worktree: &str,
    ) -> Result<Option<crate::issue::AgentDispatch>> {
        let conn = self.conn();
        let sql = format!(
            "SELECT {DISPATCH_COLS} FROM agent_dispatches \
             WHERE worktree_path = ?1 \
             AND status IN ('queued', 'spawning', 'running', 'waiting_human', 'pr_open') \
             ORDER BY id DESC LIMIT 1"
        );
        Ok(conn
            .query_row(&sql, params![worktree], map_dispatch)
            .optional()?)
    }

    /// List the newest rows matching the requested statuses, plus whether
    /// additional matches were omitted. The status index keeps this bounded
    /// query independent of terminal roster history.
    ///
    /// When limit is zero, the query still fetches one matching row to report
    /// whether the empty page is truncated.
    pub fn newest_dispatches_with_status(
        &self,
        statuses: &[crate::issue::AgentDispatchStatus],
        limit: usize,
    ) -> Result<(Vec<crate::issue::AgentDispatch>, bool)> {
        self.dispatches_with_status_ordered(statuses, limit, true, false)
    }

    fn dispatches_with_status_ordered(
        &self,
        statuses: &[crate::issue::AgentDispatchStatus],
        limit: usize,
        newest_first: bool,
        roster_projection: bool,
    ) -> Result<(Vec<crate::issue::AgentDispatch>, bool)> {
        if statuses.is_empty() {
            return Ok((Vec::new(), false));
        }

        let status_params = statuses
            .iter()
            .map(|status| status.as_str())
            .collect::<Vec<_>>();
        let placeholders = (1..=statuses.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let limit_placeholder = statuses.len() + 1;
        let ordering = if newest_first {
            "dispatched_at_ms DESC, id DESC"
        } else {
            "dispatched_at_ms ASC, id ASC"
        };
        let columns = if roster_projection {
            ROSTER_DISPATCH_COLS.to_owned()
        } else {
            DISPATCH_COLS.to_owned()
        };
        let mapper: fn(&rusqlite::Row<'_>) -> rusqlite::Result<crate::issue::AgentDispatch> =
            if roster_projection {
                map_roster_dispatch
            } else {
                map_dispatch
            };
        let sql = format!(
            "SELECT {columns} FROM agent_dispatches \
             WHERE status IN ({placeholders}) \
             ORDER BY {ordering} LIMIT ?{limit_placeholder}"
        );
        let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let mut values = status_params
            .iter()
            .map(|status| status as &dyn rusqlite::ToSql)
            .collect::<Vec<_>>();
        values.push(&fetch_limit);
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt
            .query_map(params_from_iter(values), mapper)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let truncated = rows.len() > limit;
        rows.truncate(limit);
        Ok((rows, truncated))
    }

    /// Read one keyset page of the roster in its display order. `before` is
    /// the last row id from the preceding page.
    pub fn dispatch_history_page(
        &self,
        before: Option<i64>,
        limit: usize,
    ) -> Result<(Vec<crate::issue::AgentDispatch>, bool)> {
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let cursor_stamp = if let Some(id) = before {
            Some(
                tx.query_row(
                    "SELECT dispatched_at_ms FROM agent_dispatches WHERE id=?1",
                    params![id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .ok_or_else(|| anyhow::anyhow!("no dispatch with id {id} (the --before cursor)"))?,
            )
        } else {
            None
        };
        let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let mut rows = if let (Some(id), Some(stamp)) = (before, cursor_stamp) {
            let mut statement = tx.prepare(&Self::dispatch_history_sql(true))?;
            statement
                .query_map(params![stamp, id, fetch_limit], map_dispatch)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let mut statement = tx.prepare(&Self::dispatch_history_sql(false))?;
            statement
                .query_map(params![fetch_limit], map_dispatch)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.commit()?;
        let truncated = rows.len() > limit;
        rows.truncate(limit);
        Ok((rows, truncated))
    }

    fn dispatch_history_sql(after_cursor: bool) -> String {
        let cursor = if after_cursor {
            "WHERE (dispatched_at_ms, id) < (?1, ?2) "
        } else {
            ""
        };
        let limit = if after_cursor { "?3" } else { "?1" };
        format!(
            "SELECT {DISPATCH_COLS} FROM agent_dispatches {cursor}ORDER BY dispatched_at_ms DESC, id DESC LIMIT {limit}"
        )
    }

    /// Return child stage names for the whole roster. This narrow query is
    /// deliberately unbounded: child stages decide whether a lane may advance,
    /// so they must never be inferred from a bounded dispatch window.
    pub fn dispatch_child_stages(&self) -> Result<std::collections::BTreeMap<i64, Vec<String>>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT parent_id, stage, dispatch_kind FROM agent_dispatches \
             WHERE parent_id IS NOT NULL AND stage IS NOT NULL ORDER BY id",
        )?;
        let mut children = std::collections::BTreeMap::<i64, Vec<String>>::new();
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        for child in rows {
            let (parent, stage, kind) = child?;
            if stage.trim().is_empty() || kind.as_deref() == Some("plain") {
                continue;
            }
            children.entry(parent).or_default().push(stage);
        }
        Ok(children)
    }

    /// Pipeline rows for either spelling of a worktree path, newest first.
    /// Plain dispatch rows are excluded because they have no pipeline gate.
    /// Typed pipeline rows stay included even when their stage or artifact
    /// identity is incomplete, so they cannot fall back to the plain class.
    pub fn pipeline_rows_for_worktree(
        &self,
        raw: &str,
        canonical: &str,
    ) -> Result<Vec<crate::issue::AgentDispatch>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {DISPATCH_COLS} FROM agent_dispatches \
             WHERE worktree_path IN (?1, ?2) AND ( \
               (stage IS NOT NULL AND TRIM(stage) <> '') \
               OR (dispatch_kind IS NOT NULL AND TRIM(dispatch_kind) <> '' \
                   AND dispatch_kind <> 'plain') \
             ) ORDER BY id DESC"
        ))?;
        Ok(stmt
            .query_map([raw, canonical], map_dispatch)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// List pipeline worktree spellings without a bound: merge admission must
    /// never infer that a worktree has no pipeline rows from a bounded window.
    pub fn pipeline_worktree_paths(&self) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT worktree_path FROM agent_dispatches \
             WHERE (stage IS NOT NULL AND TRIM(stage) <> '') \
               OR (dispatch_kind IS NOT NULL AND TRIM(dispatch_kind) <> '' \
                   AND dispatch_kind <> 'plain') \
             ORDER BY worktree_path",
        )?;
        Ok(stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Pipeline rows under any supplied spelling, newest first. Typed pipeline
    /// history (including legacy-held rows with a missing artifact) stays in
    /// the roster even when its stage identity is incomplete.
    pub fn pipeline_rows_for_worktree_paths(
        &self,
        paths: &[&str],
    ) -> Result<Vec<crate::issue::AgentDispatch>> {
        let unique_paths = paths
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        if unique_paths.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = (1..=unique_paths.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT {DISPATCH_COLS} FROM agent_dispatches \
             WHERE worktree_path IN ({placeholders}) AND ( \
               (stage IS NOT NULL AND TRIM(stage) <> '') \
               OR (dispatch_kind IS NOT NULL AND TRIM(dispatch_kind) <> '' \
                   AND dispatch_kind <> 'plain') \
             ) ORDER BY id DESC"
        );
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        Ok(stmt
            .query_map(params_from_iter(unique_paths.iter().copied()), map_dispatch)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

impl Db {
    /// Once-keyed notification for one create/revision event. The revision is
    /// included in the bounded message, so the same revision is idempotent and
    /// a later comment re-arms the audit row.
    pub fn put_review_task_queued_notification(
        &self,
        event: &crate::pr_review_tasks::ReviewTaskEvent,
        revised: bool,
    ) -> Result<bool> {
        let message = crate::notification::review_task_queued_message(event, revised);
        self.put_notification_once(
            crate::notification::NotificationKind::PrReviewTaskQueued.as_str(),
            &event.source_key,
            &message,
            &event.worktree_path,
        )
    }

    /// Once-keyed resolution audit. Provider success can be observed more than
    /// once during refresh; only one durable inbox row is retained per source
    /// and resolved head/message.
    pub fn put_review_thread_resolved_notification(
        &self,
        transition: &crate::pr_review_tasks::ReviewTaskResolution,
    ) -> Result<bool> {
        let message = crate::notification::review_thread_resolved_message(transition);
        self.put_notification_once(
            crate::notification::NotificationKind::PrReviewThreadResolved.as_str(),
            &transition.source_key,
            &message,
            &transition.worktree_path,
        )
    }

    /// One-time boot sweep (THE-2732): mark read every unread `agent_attention`
    /// row whose cause went away while thegn was down, so an old backlog clears
    /// on upgrade. A row's worktree counts as gone only when no worktree row
    /// is registered for the path and the directory is missing, so a remote
    /// worktree with no local tree keeps its rows. `session_live` decides the
    /// session-raised rows; a boot with an empty session map passes `|_| false`.
    /// Blocking: call it off the render loop. Returns how many rows resolved.
    pub fn resolve_orphan_attention(&self, session_live: impl Fn(&str) -> bool) -> Result<usize> {
        use crate::store::WorkspaceStore;
        let registered: std::collections::HashSet<String> =
            self.worktrees()?.into_iter().map(|w| w.worktree).collect();
        let mut resolved_ids = Vec::new();
        for n in self.get_unread_notifications()? {
            if n.kind != crate::notification::NotificationKind::AgentAttention {
                continue;
            }
            let gone = !n.worktree_path.is_empty()
                && !registered.contains(&n.worktree_path)
                && !std::path::Path::new(&n.worktree_path).exists();
            if n.orphaned(gone, &session_live) {
                resolved_ids.push(n.id);
            }
        }
        if resolved_ids.is_empty() {
            return Ok(0);
        }
        self.transaction_immediate(|db| -> Result<()> {
            let mut update = db
                .conn()
                .prepare("UPDATE notifications SET read=1 WHERE id=?1 AND read=0")?;
            for id in &resolved_ids {
                update.execute(params![*id])?;
            }
            Ok(())
        })?;
        Ok(resolved_ids.len())
    }
}

/// The explicit column list every `AgentDispatch` read selects, paired with
/// [`map_dispatch`]. One definition so the list and the row mapper cannot drift
/// apart when the roster gains a column (v56 added four at once; v59 added
/// `note`; v60 added `chunk_path`; v61 added `report`; v63 added the exit pair).
const DISPATCH_COLS: &str = "id, issue_id, worktree_path, agent_name, dispatched_at_ms, status, \
     stage, parent_id, session_id, artifact_path, note, chunk_path, report, exit_code, \
     exited_at_ms";

/// Existence probe behind `Db::has_dispatch_for_issue_stage`.
const HAS_DISPATCH_FOR_ISSUE_STAGE_SQL: &str = "SELECT EXISTS(SELECT 1 FROM agent_dispatches \
     WHERE issue_id = ?1 AND stage = ?2)";

/// The text-free dispatch columns used by display and summary readers.
const ROSTER_DISPATCH_COLS: &str = "id, issue_id, worktree_path, agent_name, dispatched_at_ms, status, \
     stage, parent_id, session_id, artifact_path, chunk_path, exit_code, exited_at_ms";

/// Map one [`DISPATCH_COLS`] row. The stored status string is coerced through
/// [`AgentDispatchStatus::parse`](crate::issue::AgentDispatchStatus::parse), so
/// a legacy or corrupt value reads as `Unknown` instead of failing the row; the
/// timestamp goes through
/// [`normalize_dispatch_ms`](crate::issue::normalize_dispatch_ms), so a legacy
/// SECONDS row the v58 migration never saw still reads as an age, not as two
/// decades. This is the ONE seam every roster read passes through — never
/// re-apply the guard at a display site.
fn map_dispatch(r: &rusqlite::Row<'_>) -> rusqlite::Result<crate::issue::AgentDispatch> {
    let mut dispatch = map_dispatch_base(r)?;
    dispatch.note = r.get(10)?;
    dispatch.chunk_path = r.get(11)?;
    dispatch.report = r.get(12)?;
    dispatch.exit_code = r.get(13)?;
    dispatch.exited_at_ms = r.get(14)?;
    Ok(dispatch)
}

fn map_roster_dispatch(r: &rusqlite::Row<'_>) -> rusqlite::Result<crate::issue::AgentDispatch> {
    let mut dispatch = map_dispatch_base(r)?;
    dispatch.chunk_path = r.get(10)?;
    dispatch.exit_code = r.get(11)?;
    dispatch.exited_at_ms = r.get(12)?;
    Ok(dispatch)
}

fn map_reap_dispatch(r: &rusqlite::Row<'_>) -> rusqlite::Result<crate::issue::AgentDispatch> {
    let mut dispatch = map_dispatch_base(r)?;
    dispatch.note = r.get(10)?;
    dispatch.chunk_path = r.get(11)?;
    dispatch.report = r.get(12)?;
    dispatch.exit_code = r.get(13)?;
    dispatch.exited_at_ms = r.get(14)?;
    Ok(dispatch)
}

fn map_dispatch_base(r: &rusqlite::Row<'_>) -> rusqlite::Result<crate::issue::AgentDispatch> {
    Ok(crate::issue::AgentDispatch {
        id: r.get(0)?,
        issue_id: r.get(1)?,
        worktree_path: r.get(2)?,
        agent_name: r.get(3)?,
        dispatched_at_ms: crate::issue::normalize_dispatch_ms(r.get(4)?),
        status: crate::issue::AgentDispatchStatus::parse(&r.get::<_, String>(5)?),
        stage: r.get(6)?,
        parent_id: r.get(7)?,
        session_id: r.get(8)?,
        artifact_path: r.get(9)?,
        note: None,
        chunk_path: None,
        report: None,
        exit_code: None,
        exited_at_ms: None,
    })
}

/// Split a collapsed-repeat message `"<base> (×N)"` into `(base, N)`; a plain
/// message is `(message, 1)`.
pub fn split_repeat_count(message: &str) -> (&str, u32) {
    if let Some(stripped) = message.strip_suffix(')')
        && let Some(idx) = stripped.rfind(" (\u{d7}")
        && let Ok(n) = stripped[idx + " (\u{d7}".len()..].parse::<u32>()
    {
        return (&stripped[..idx], n.max(1));
    }
    (message, 1)
}

/// Render a message with its repeat count (`count <= 1` is the bare message).
pub fn with_repeat_count(base: &str, count: u32) -> String {
    if count <= 1 {
        base.to_string()
    } else {
        format!("{base} (\u{d7}{count})")
    }
}

impl Db {
    /// Collapse a repeated identical notification into the newest unread row of
    /// the same `(kind, worktree_path)`: when that row's base message equals
    /// `message`, bump its `(×N)` count, refresh its time and return its id.
    /// `None` means no such row exists and the caller should insert normally.
    pub fn collapse_repeat_notification(
        &self,
        kind: &str,
        worktree_path: &str,
        message: &str,
    ) -> Result<Option<i64>> {
        self.transaction_immediate(|db| {
            let newest: Option<(i64, String)> = db
                .conn()
                .query_row(
                    "SELECT id,message FROM notifications \
                     WHERE kind=?1 AND worktree_path=?2 AND read=0 \
                     ORDER BY created_at_ms DESC, id DESC LIMIT 1",
                    params![kind, worktree_path],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((id, existing)) = newest else {
                return Ok(None);
            };
            let (base, count) = split_repeat_count(&existing);
            let (incoming_base, _) = split_repeat_count(message);
            if base != incoming_base {
                return Ok(None);
            }
            let changed = db.conn().execute(
                "UPDATE notifications SET message=?2, created_at_ms=?3 \
                 WHERE id=?1 AND read=0",
                // Saturating: the count is parsed from stored text, so a message
                // already reading `(×4294967295)` must not overflow (a debug panic,
                // and in release a wrap to 0 that silently drops the count).
                params![
                    id,
                    with_repeat_count(base, count.saturating_add(1)),
                    util::now()
                ],
            )?;
            Ok((changed == 1).then_some(id))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::NotificationStore;

    #[test]
    fn unchanged_attention_state_does_not_rewrite_rows() {
        let db = Db::open_memory().unwrap();
        db.put_attention_ack("/wt/a", "ci", Some(10), 7).unwrap();
        db.put_session_attention(&crate::osc_attention::SessionAttention {
            session: "session-a".into(),
            worktree_path: "/wt/a".into(),
            title: "Need input".into(),
            body: "Choose a deploy target".into(),
            since: 10,
        })
        .unwrap();
        db.conn()
            .execute("UPDATE attention_acks SET acked_at=-123", [])
            .unwrap();
        db.conn()
            .execute("UPDATE session_attention SET since=10", [])
            .unwrap();

        db.put_attention_ack("/wt/a", "ci", Some(10), 7).unwrap();
        let changes_before: i64 = db
            .conn()
            .query_row("SELECT total_changes()", [], |row| row.get(0))
            .unwrap();
        db.put_session_attention(&crate::osc_attention::SessionAttention {
            session: "session-a".into(),
            worktree_path: "/wt/a".into(),
            title: "Need input".into(),
            body: "Choose a deploy target".into(),
            since: 10,
        })
        .unwrap();
        let changes_after: i64 = db
            .conn()
            .query_row("SELECT total_changes()", [], |row| row.get(0))
            .unwrap();
        assert_eq!(changes_after, changes_before);

        db.put_session_attention(&crate::osc_attention::SessionAttention {
            session: "session-a".into(),
            worktree_path: "/wt/a".into(),
            title: "Need input".into(),
            body: "Choose a deploy target".into(),
            since: 11,
        })
        .unwrap();

        let acked_at: i64 = db
            .conn()
            .query_row("SELECT acked_at FROM attention_acks", [], |row| row.get(0))
            .unwrap();
        let since: i64 = db
            .conn()
            .query_row("SELECT since FROM session_attention", [], |row| row.get(0))
            .unwrap();
        assert_eq!(acked_at, -123);
        assert_eq!(since, 11);
    }

    #[test]
    fn upsert_notification_by_source_does_not_rewrite_unchanged_row() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut db = Db::open_memory().unwrap();
        let deletes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&deletes);
        db.conn_mut()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Delete {
                    table_name: "notifications",
                } = ctx.action
                {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                Authorization::Allow
            }))
            .unwrap();
        db.upsert_notification_by_source("ci_run_failed", "ci-run:1", "first", "/wt/a")
            .unwrap();
        let before = db.conn().total_changes();
        db.upsert_notification_by_source("ci_run_failed", "ci-run:1", "first", "/wt/a")
            .unwrap();
        assert_eq!(
            db.conn().total_changes(),
            before,
            "an unchanged source notification must not be rewritten"
        );

        let id = db.get_all_notifications(10).unwrap()[0].id;
        db.mark_notification_read(id).unwrap();
        db.upsert_notification_by_source("ci_run_failed", "ci-run:1", "second", "/wt/a")
            .unwrap();
        let rows = db.get_all_notifications(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].message, "second");
        assert!(rows[0].read, "read state is preserved");
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "a single source row must not prepare a duplicate delete"
        );
    }

    #[test]
    fn mark_read_operations_do_not_rewrite_already_read_rows() {
        let db = Db::open_memory().unwrap();
        db.put_notification("status_changed", "THE-1", "a", "/wt/a")
            .unwrap();
        db.put_notification("status_changed", "THE-2", "b", "/wt/b")
            .unwrap();
        db.put_notification("status_changed", "THE-3", "c", "")
            .unwrap();
        db.mark_all_notifications_read().unwrap();
        let before = db.conn().total_changes();

        db.mark_all_notifications_read().unwrap();
        db.mark_notifications_read_for_worktree("/wt/a").unwrap();
        db.mark_notifications_read_scoped(
            &["/wt/a".to_string()],
            &["/wt/a".to_string(), "/wt/b".to_string()],
        )
        .unwrap();
        db.mark_notifications_read_scoped(&[], &[]).unwrap();

        assert_eq!(
            db.conn().total_changes(),
            before,
            "marking already-read rows must not write them again"
        );
    }

    #[test]
    fn pending_approval_predicate_matches_the_request_prefix() {
        assert!(
            PENDING_APPROVAL_ROW.contains(&format!(
                "'{}%'",
                crate::approval_request::SOURCE_PREFIX
            ))
        );
    }

    #[test]
    fn granting_an_approval_retires_its_request_row_only() {
        let db = Db::open_memory().unwrap();
        let sha = "a".repeat(40);
        let other = "b".repeat(40);
        let mine = format!("approval:linear:THE-1:land@{sha}");
        let theirs = format!("approval:linear:THE-1:land@{other}");
        db.put_notification("agent_attention", &mine, "approve?", "/wt/a")
            .unwrap();
        db.put_notification("agent_attention", &theirs, "approve?", "/wt/a")
            .unwrap();
        // An abbreviated, upper-case sha still names the first request.
        db.grant_approval(&crate::pipeline_approval::Approval {
            issue_id: "linear:THE-1".into(),
            stage: "land".into(),
            commit_sha: "AAAAAAAA".into(),
            approver: "me".into(),
            note: None,
            granted_at_ms: 1,
            expires_at_ms: None,
            revoked_at_ms: None,
        })
        .unwrap();
        let unread: Vec<String> = db
            .get_unread_notifications()
            .unwrap()
            .into_iter()
            .map(|n| n.source_ref)
            .collect();
        assert_eq!(unread, vec![theirs]);
    }

    #[test]
    fn bulk_clears_leave_a_pending_approval_unread() {
        let db = Db::open_memory().unwrap();
        let sha = "a".repeat(40);
        let source = format!("approval:linear:THE-1:land@{sha}");
        db.put_notification("agent_attention", &source, "approve?", "/wt/a")
            .unwrap();
        db.put_notification("status_changed", "THE-2", "b", "/wt/a")
            .unwrap();
        let pending = |db: &Db| {
            db.get_unread_notifications()
                .unwrap()
                .into_iter()
                .filter(|n| n.source_ref == source)
                .count()
        };

        db.mark_all_notifications_read().unwrap();
        assert_eq!(pending(&db), 1);
        db.mark_notifications_read_for_worktree("/wt/a").unwrap();
        assert_eq!(pending(&db), 1);
        db.mark_kind_read_for_worktree("agent_attention", "/wt/a")
            .unwrap();
        assert_eq!(pending(&db), 1);
        db.mark_notifications_read_scoped(&[], &[]).unwrap();
        assert_eq!(pending(&db), 1);
        db.mark_notifications_read_scoped(&["/wt/a".to_string()], &["/wt/a".to_string()])
            .unwrap();
        assert_eq!(pending(&db), 1);
        // Non-empty `all_known` that excludes `/wt/a`: exercises the NOT IN arm.
        db.mark_notifications_read_scoped(&[], &["/wt/other".to_string()])
            .unwrap();
        assert_eq!(pending(&db), 1);
        db.delete_all_notifications().unwrap();
        assert_eq!(pending(&db), 1);
        assert_eq!(db.get_unread_notifications().unwrap().len(), 1);
    }

    #[test]
    fn mark_read_operations_normalize_noncanonical_flags_within_scope() {
        let db = Db::open_memory().unwrap();
        db.put_notification("status_changed", "THE-1", "a", "/wt/a")
            .unwrap();
        db.put_notification("status_changed", "THE-2", "b", "/wt/b")
            .unwrap();
        db.put_notification("status_changed", "THE-3", "c", "")
            .unwrap();
        let set_read = |issue: &str, value: &str| {
            db.conn()
                .execute(
                    &format!("UPDATE notifications SET read={value} WHERE issue_id=?1"),
                    params![issue],
                )
                .unwrap();
        };
        let read_of = |issue: &str| -> (String, String) {
            db.conn()
                .query_row(
                    "SELECT typeof(read), CAST(read AS TEXT) FROM notifications \
                     WHERE issue_id=?1",
                    params![issue],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
        };
        let assert_read = |issue: &str, expected: &str| {
            assert_eq!(
                read_of(issue),
                ("integer".to_string(), expected.to_string()),
                "{issue} read flag should be the canonical integer {expected}"
            );
        };

        set_read("THE-1", "2");
        set_read("THE-2", "2");
        db.mark_notifications_read_for_worktree("/wt/a").unwrap();
        assert_read("THE-1", "1");
        assert_read("THE-2", "2");
        assert_read("THE-3", "0");

        set_read("THE-1", "2");
        set_read("THE-3", "'corrupt'");
        db.mark_notifications_read_scoped(
            &["/wt/a".to_string()],
            &["/wt/a".to_string(), "/wt/b".to_string()],
        )
        .unwrap();
        assert_read("THE-1", "1");
        assert_read("THE-3", "1");
        assert_read("THE-2", "2");

        let before = db.conn().total_changes();
        db.mark_notifications_read_for_worktree("/wt/a").unwrap();
        db.mark_notifications_read_scoped(
            &["/wt/a".to_string()],
            &["/wt/a".to_string(), "/wt/b".to_string()],
        )
        .unwrap();
        assert_eq!(
            db.conn().total_changes(),
            before,
            "repeating a scoped acknowledgement must not write again"
        );

        set_read("THE-2", "'corrupt'");
        set_read("THE-3", "2");
        db.mark_all_notifications_read().unwrap();
        assert_read("THE-2", "1");
        assert_read("THE-3", "1");
        let before = db.conn().total_changes();
        db.mark_all_notifications_read().unwrap();
        assert_eq!(
            db.conn().total_changes(),
            before,
            "repeating mark-all must not write already-normalized rows"
        );
    }

    #[test]
    fn resolve_orphan_attention_prepares_one_update() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut db = Db::open_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone").to_string_lossy().into_owned();
        for index in 0..3 {
            db.put_notification(
                "agent_attention",
                &format!("orphan-{index}"),
                "lost",
                &gone,
            )
            .unwrap();
        }
        db.put_notification("agent_failed", "", "boom", &gone)
            .unwrap();

        let updates = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&updates);
        db.conn_mut()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Update {
                    table_name: "notifications",
                    column_name: "read",
                } = ctx.action
                {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                Authorization::Allow
            }))
            .unwrap();

        let commits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&commits);
        db.conn_mut()
            .commit_hook(Some(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                false
            }))
            .unwrap();

        assert_eq!(db.resolve_orphan_attention(|_| false).unwrap(), 3);
        assert_eq!(
            updates.load(Ordering::SeqCst),
            1,
            "orphan resolution should prepare one batched update statement"
        );
        assert_eq!(
            commits.load(Ordering::SeqCst),
            1,
            "orphan resolution should commit the batch once"
        );
    }

    #[test]
    fn direct_notification_store_put_assigns_stage_artifact_identity() {
        let db = Db::open_memory().unwrap();
        let stage = db
            .put_agent_dispatch(crate::issue::NewDispatch {
                stage: Some("code"),
                ..crate::issue::NewDispatch::new("linear:LOW-LEVEL", "/wt/stage", "coder")
            })
            .unwrap();
        let plain = db
            .put_agent_dispatch(crate::issue::NewDispatch::new(
                "linear:LOW-LEVEL-PLAIN",
                "/wt/plain",
                "coder",
            ))
            .unwrap();
        let expected = crate::pipeline_run::artifact_path("linear:LOW-LEVEL", "code", stage);

        assert_eq!(
            db.get_dispatch(stage)
                .unwrap()
                .unwrap()
                .artifact_path
                .as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(db.dispatch_kind(stage).unwrap().as_deref(), Some("stage"));
        assert_eq!(db.get_dispatch(plain).unwrap().unwrap().artifact_path, None);
        assert_eq!(db.dispatch_kind(plain).unwrap().as_deref(), Some("plain"));
    }

    #[test]
    fn repeated_identical_notification_collapses_with_count() {
        let db = Db::open_memory().unwrap();
        assert_eq!(
            db.collapse_repeat_notification("process_failed", "/wt", "boom")
                .unwrap(),
            None
        );
        let id = db
            .put_notification("process_failed", "p", "boom", "/wt")
            .unwrap();
        for _ in 0..2 {
            assert_eq!(
                db.collapse_repeat_notification("process_failed", "/wt", "boom")
                    .unwrap(),
                Some(id)
            );
        }
        let rows = db.get_all_notifications(10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].message, "boom (\u{d7}3)");
        // A different message, or a read row, does not collapse.
        assert_eq!(
            db.collapse_repeat_notification("process_failed", "/wt", "other")
                .unwrap(),
            None
        );
        db.mark_notification_read(id).unwrap();
        assert_eq!(
            db.collapse_repeat_notification("process_failed", "/wt", "boom")
                .unwrap(),
            None
        );
        assert_eq!(split_repeat_count("a (\u{d7}4)"), ("a", 4));
        assert_eq!(split_repeat_count("a"), ("a", 1));
    }

    #[test]
    fn repeat_count_at_u32_max_saturates_instead_of_overflowing() {
        let db = Db::open_memory().unwrap();
        let full = format!("boom (\u{d7}{})", u32::MAX);
        let id = db
            .put_notification("process_failed", "p", &full, "/wt")
            .unwrap();
        assert_eq!(
            db.collapse_repeat_notification("process_failed", "/wt", "boom")
                .unwrap(),
            Some(id)
        );
        let rows = db.get_all_notifications(10).unwrap();
        assert_eq!(rows[0].message, full, "the count stays pinned at the max");
    }

    #[test]
    fn collapse_repeat_notification_rechecks_unread_after_waiting_for_writer() {
        use std::sync::atomic::{AtomicBool, Ordering};

        static BUSY_SEEN: AtomicBool = AtomicBool::new(false);
        fn note_busy(_: i32) -> bool {
            BUSY_SEEN.store(true, Ordering::Release);
            true
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("collapse-race.sqlite");
        let mut db = Db::open_at(&path).unwrap();
        let id = db
            .put_notification("process_failed", "p", "boom", "/wt")
            .unwrap();

        let lock_owner = rusqlite::Connection::open(&path).unwrap();
        lock_owner.execute_batch("BEGIN IMMEDIATE").unwrap();
        lock_owner
            .execute(
                "UPDATE notifications SET read=1 WHERE id=?1",
                params![id],
            )
            .unwrap();
        BUSY_SEEN.store(false, Ordering::Release);
        db.conn_mut().busy_handler(Some(note_busy)).unwrap();
        let collapse = std::thread::spawn(move || {
            db.collapse_repeat_notification("process_failed", "/wt", "boom")
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !BUSY_SEEN.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            BUSY_SEEN.load(Ordering::Acquire),
            "collapse never contended for the write lock"
        );
        lock_owner.execute_batch("COMMIT").unwrap();
        assert_eq!(collapse.join().unwrap().unwrap(), None);
        let (message, read): (String, i64) = lock_owner
            .query_row(
                "SELECT message, read FROM notifications WHERE id=?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(message, "boom", "a read row must not be updated");
        assert_eq!(read, 1);
    }

    #[test]
    fn usage_alert_claim_updates_without_unreading_and_suppresses_deleted_rows() {
        let db = Db::open_memory().unwrap();
        let claim = "usage:claude:a#weekly#warn#1700000100";
        let window = "claude:a#weekly";
        let crate::store::UsageAlertWrite::Inserted(id) = db
            .record_usage_alert(claim, window, "weekly at 80%")
            .unwrap()
        else {
            panic!("first claim inserts a notification row");
        };
        let original = db.get_all_notifications(10).unwrap().remove(0);
        db.mark_notification_read(id).unwrap();
        assert_eq!(
            db.record_usage_alert(claim, window, "weekly at 85%")
                .unwrap(),
            crate::store::UsageAlertWrite::Updated
        );
        let updated = db.get_all_notifications(10).unwrap().remove(0);
        assert_eq!(updated.id, id);
        assert_eq!(updated.created_at_ms, original.created_at_ms);
        assert!(updated.read);
        assert_eq!(updated.message, "weekly at 85%");

        db.rearm_usage_alerts(window, Some(claim)).unwrap();
        assert_eq!(
            db.record_usage_alert(claim, window, "weekly at 86%")
                .unwrap(),
            crate::store::UsageAlertWrite::Updated
        );

        db.delete_notification(id).unwrap();
        assert_eq!(
            db.record_usage_alert(claim, window, "weekly at 90%")
                .unwrap(),
            crate::store::UsageAlertWrite::Suppressed
        );
        assert!(db.get_all_notifications(10).unwrap().is_empty());
        db.rearm_usage_alerts(window, None).unwrap();
        assert!(matches!(
            db.record_usage_alert(claim, window, "weekly at 90%")
                .unwrap(),
            crate::store::UsageAlertWrite::Inserted(_)
        ));
    }

    #[test]
    fn expire_failures_marks_old_unread_failures_read() {
        let db = Db::open_memory().unwrap();
        let cutoff = 10_000;
        let old = db
            .put_notification("process_failed", "cargo", "old", "/wt")
            .unwrap();
        let recent = db
            .put_notification("process_failed", "cargo", "recent", "/wt")
            .unwrap();
        let other = db
            .put_notification("usage_limit", "weekly", "other", "/wt")
            .unwrap();
        db.conn()
            .execute(
                "UPDATE notifications SET created_at_ms=?1 WHERE id=?2",
                params![cutoff - 1, old],
            )
            .unwrap();
        db.conn()
            .execute(
                "UPDATE notifications SET created_at_ms=?1 WHERE id=?2",
                params![cutoff, recent],
            )
            .unwrap();
        db.conn()
            .execute(
                "UPDATE notifications SET created_at_ms=?1 WHERE id=?2",
                params![cutoff - 1, other],
            )
            .unwrap();

        assert_eq!(db.expire_failures(cutoff).unwrap(), 1);
        let rows = db.get_all_notifications(10).unwrap();
        assert!(
            rows.iter().find(|n| n.id == old).unwrap().read,
            "old failure must expire"
        );
        assert!(
            !rows.iter().find(|n| n.id == recent).unwrap().read,
            "cutoff is exclusive"
        );
        assert!(
            !rows.iter().find(|n| n.id == other).unwrap().read,
            "non-failure kinds are retained"
        );
    }

    #[test]
    fn equal_timestamps_list_newest_id_first() {
        let db = Db::open_memory().unwrap();
        for i in 0..5 {
            db.put_notification("assigned", &format!("THE-{i}"), "row", "")
                .unwrap();
        }
        db.conn()
            .execute("UPDATE notifications SET created_at_ms=1000", [])
            .unwrap();

        for rows in [
            db.get_all_notifications(100).unwrap(),
            db.get_unread_notifications().unwrap(),
        ] {
            assert!(rows.windows(2).all(|pair| pair[0].id > pair[1].id));
        }
    }

    #[test]
    fn dispatch_text_field_refuses_hostile_identities_without_a_row() {
        let db = Db::open_memory().unwrap();
        for field in [
            "issue_id",
            "worktree_path",
            "agent_name",
            "stage",
            "session_id",
            "artifact_path",
            "chunk_path",
        ] {
            for hostile in ["x\x1b]52;c;AAAA\x07", "x\u{202e}"] {
                let issue_id = if field == "issue_id" {
                    hostile
                } else {
                    "linear:A-1"
                };
                let worktree_path = if field == "worktree_path" {
                    hostile
                } else {
                    "/wt/a"
                };
                let agent_name = if field == "agent_name" {
                    hostile
                } else {
                    "claude"
                };
                let stage = if field == "stage" {
                    Some(hostile)
                } else {
                    None
                };
                let session_id = if field == "session_id" {
                    Some(hostile)
                } else {
                    None
                };
                let artifact_path = if field == "artifact_path" {
                    Some(hostile)
                } else {
                    None
                };
                let chunk_path = if field == "chunk_path" {
                    Some(hostile)
                } else {
                    None
                };
                let result = db.put_agent_dispatch(crate::issue::NewDispatch {
                    issue_id,
                    worktree_path,
                    agent_name,
                    stage,
                    parent_id: None,
                    session_id,
                    artifact_path,
                    chunk_path,
                });
                assert!(matches!(
                    result,
                    Err(ref error)
                        if error.downcast_ref::<crate::pipeline_report::DispatchTextRejected>()
                            .is_some_and(|error| error.field == field)
                ));
                assert!(db.list_dispatches().unwrap().is_empty());
            }
        }
    }

    #[test]
    fn stored_kind_is_decoded_as_data_not_json_source() {
        let db = Db::open_memory().unwrap();
        db.put_notification("agent_done", "normal", "msg", "/wt")
            .unwrap();
        db.put_notification("inbox\\u005fitem", "escaped", "msg", "/wt")
            .unwrap();
        db.put_notification("inbox_item", "inbox", "msg", "/wt")
            .unwrap();

        let (rows, _) = db
            .list_notifications(None, false, None, None, 10)
            .unwrap();
        let kind_for = |rows: &[crate::notification::Notification], source: &str| {
            rows.iter()
                .find(|row| row.source_ref == source)
                .map(|row| row.kind)
        };
        assert_eq!(
            kind_for(&rows, "normal"),
            Some(crate::notification::NotificationKind::AgentDone)
        );
        assert_eq!(
            kind_for(&rows, "escaped"),
            Some(crate::notification::NotificationKind::StatusChanged),
            "a JSON escape in the stored text must not select another kind"
        );
        assert_eq!(
            db.get_latest_notification_by_source("escaped")
                .unwrap()
                .map(|row| row.kind),
            Some(crate::notification::NotificationKind::StatusChanged)
        );
        let inbox_items = db.get_inbox_item_notifications(10).unwrap();
        assert_eq!(
            kind_for(&inbox_items, "inbox"),
            Some(crate::notification::NotificationKind::InboxItem)
        );
        for (label, rows) in [
            ("unread", db.get_unread_notifications().unwrap()),
            (
                "unread limited",
                db.get_unread_notifications_limited(10).unwrap(),
            ),
            ("all", db.get_all_notifications(10).unwrap()),
            ("inbox", db.get_inbox_notifications(10).unwrap()),
        ] {
            assert_eq!(
                kind_for(&rows, "normal"),
                Some(crate::notification::NotificationKind::AgentDone),
                "{label}: normal kind decodes"
            );
            assert_eq!(
                kind_for(&rows, "escaped"),
                Some(crate::notification::NotificationKind::StatusChanged),
                "{label}: a JSON escape in the stored text must not select another kind"
            );
        }
    }

    #[test]
    fn inbox_query_puts_unread_first() {
        let db = Db::open_memory().unwrap();
        let mut ids = Vec::new();
        for i in 0..3 {
            ids.push(
                db.put_notification("assigned", &format!("U-{i}"), "u", "")
                    .unwrap(),
            );
        }
        for i in 0..5 {
            ids.push(
                db.put_notification("assigned", &format!("R-{i}"), "r", "")
                    .unwrap(),
            );
        }
        for (index, id) in ids.iter().enumerate() {
            db.conn()
                .execute(
                    "UPDATE notifications SET created_at_ms=?1, read=?2 WHERE id=?3",
                    rusqlite::params![
                        if index < 3 {
                            index as i64 + 1
                        } else {
                            index as i64 + 97
                        },
                        if index >= 3 { 1i64 } else { 0i64 },
                        id
                    ],
                )
                .unwrap();
        }

        let rows = db.get_inbox_notifications(4).unwrap();
        assert_eq!(rows.len(), 4);
        assert!(rows[..3].iter().all(|row| !row.read));
        assert_eq!(rows[3].id, ids[7]);
        assert!(
            rows.windows(2)
                .take(2)
                .all(|pair| pair[0].created_at_ms > pair[1].created_at_ms)
        );
    }

    #[test]
    fn dispatch_autonomy_roundtrips_and_misses_cleanly() {
        let db = Db::open_memory().unwrap();
        let id = db
            .put_agent_dispatch(crate::issue::NewDispatch {
                issue_id: "THE-2195",
                worktree_path: "/wt/auto",
                agent_name: "codex",
                stage: None,
                parent_id: None,
                session_id: None,
                artifact_path: None,
                chunk_path: None,
            })
            .unwrap();
        assert_eq!(db.dispatch_autonomy(id).unwrap(), None);
        assert!(db.set_dispatch_autonomy(id, "review").unwrap());
        assert_eq!(db.dispatch_autonomy(id).unwrap().as_deref(), Some("review"));
        assert!(!db.set_dispatch_autonomy(id + 1_000, "merge").unwrap());
        assert_eq!(db.dispatch_autonomy(id + 1_000).unwrap(), None);
        assert_eq!(
            db.dispatch_automation(id).unwrap(),
            (Some("review".into()), None)
        );
        assert!(db.set_dispatch_automation(id, "merge", "cfg-rule").unwrap());
        assert_eq!(
            db.dispatch_automation(id).unwrap(),
            (Some("merge".into()), Some("cfg-rule".into()))
        );
        assert_eq!(db.dispatch_autonomy(id).unwrap().as_deref(), Some("merge"));
        assert!(
            !db.set_dispatch_automation(id + 1_000, "merge", "x")
                .unwrap()
        );
        assert_eq!(db.dispatch_automation(id + 1_000).unwrap(), (None, None));
    }

    #[test]
    fn dispatch_roster_matches_typed_fields_without_loading_text_bodies() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("roster.db")).unwrap();
        let older = db
            .put_agent_dispatch(crate::issue::NewDispatch {
                issue_id: "THE-259",
                worktree_path: "/wt/older",
                agent_name: "codex",
                stage: Some("review"),
                parent_id: None,
                session_id: Some("session-older"),
                artifact_path: Some("handoff.md"),
                chunk_path: Some("chunk.md"),
            })
            .unwrap();
        let newer = db
            .put_agent_dispatch(crate::issue::NewDispatch {
                issue_id: "THE-260",
                worktree_path: "/wt/newer",
                agent_name: "codex",
                stage: Some("code"),
                parent_id: Some(older),
                session_id: Some("session-newer"),
                artifact_path: None,
                chunk_path: None,
            })
            .unwrap();
        db.set_dispatch_report(newer, &"r".repeat(crate::pipeline_report::REPORT_MAX_CHARS))
            .unwrap();
        db.stamp_dispatch_note(newer, "progress note").unwrap();
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET status='  legacy-padded  ', exit_code=7, exited_at_ms=123 WHERE id=?1",
                [newer],
            )
            .unwrap();

        let full = db.list_dispatches().unwrap();
        let roster = db.list_dispatch_roster().unwrap();
        assert_eq!(full[0].note.as_deref(), Some("progress note"));
        assert!(full[0].report.is_some());
        assert_eq!(
            roster.iter().map(|row| row.id).collect::<Vec<_>>(),
            full.iter().map(|row| row.id).collect::<Vec<_>>()
        );
        assert_eq!(
            roster,
            full.iter()
                .cloned()
                .map(|mut row| {
                    row.note = None;
                    row.report = None;
                    row
                })
                .collect::<Vec<_>>()
        );
        assert_eq!(roster[0].status, crate::issue::AgentDispatchStatus::Unknown);
        assert_eq!(roster[0].stage.as_deref(), Some("code"));
        assert_eq!(roster[0].parent_id, Some(older));
        assert_eq!(roster[0].session_id.as_deref(), Some("session-newer"));
        assert_eq!(roster[0].exit_code, Some(7));
        assert_eq!(roster[0].exited_at_ms, Some(123));
        assert!(
            roster
                .iter()
                .all(|row| row.note.is_none() && row.report.is_none())
        );
        assert_eq!(roster[1].chunk_path.as_deref(), Some("chunk.md"));
    }

    #[test]
    fn status_projection_filters_orders_carries_text_and_reports_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("status-roster.db")).unwrap();
        let oldest = db
            .put_agent_dispatch(crate::issue::NewDispatch {
                issue_id: "THE-259",
                worktree_path: "/wt/oldest",
                agent_name: "codex",
                stage: Some("code"),
                parent_id: None,
                session_id: Some("oldest-session"),
                artifact_path: Some("oldest.md"),
                chunk_path: None,
            })
            .unwrap();
        let terminal = db
            .put_agent_dispatch(crate::issue::NewDispatch {
                issue_id: "THE-259",
                worktree_path: "/wt/terminal",
                agent_name: "codex",
                stage: Some("code"),
                parent_id: None,
                session_id: Some("terminal-session"),
                artifact_path: Some("terminal.md"),
                chunk_path: None,
            })
            .unwrap();
        let newest = db
            .put_agent_dispatch(crate::issue::NewDispatch {
                issue_id: "THE-259",
                worktree_path: "/wt/newest",
                agent_name: "codex",
                stage: Some("code"),
                parent_id: None,
                session_id: Some("newest-session"),
                artifact_path: Some("newest.md"),
                chunk_path: None,
            })
            .unwrap();
        db.update_dispatch_status(oldest, crate::issue::AgentDispatchStatus::Running)
            .unwrap();
        db.update_dispatch_status(terminal, crate::issue::AgentDispatchStatus::Done)
            .unwrap();
        db.update_dispatch_status(newest, crate::issue::AgentDispatchStatus::Running)
            .unwrap();
        db.set_dispatch_report(oldest, "old report").unwrap();
        db.stamp_dispatch_note(oldest, "old note").unwrap();
        db.set_dispatch_report(newest, "new report").unwrap();
        db.stamp_dispatch_note(newest, "new note").unwrap();

        let statuses = [crate::issue::AgentDispatchStatus::Running];
        let (limited, truncated) = db.list_dispatches_with_status(&statuses, 1).unwrap();
        assert!(truncated);
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].id, oldest);
        assert_eq!(limited[0].report.as_deref(), Some("old report"));
        assert_eq!(limited[0].note.as_deref(), Some("old note"));

        let (all, truncated) = db.list_dispatches_with_status(&statuses, 2).unwrap();
        assert!(!truncated);
        assert_eq!(
            all.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![oldest, newest]
        );
        assert!(
            all.iter()
                .all(|row| row.status == crate::issue::AgentDispatchStatus::Running)
        );
        assert_eq!(all[1].report.as_deref(), Some("new report"));
        assert_eq!(all[1].note.as_deref(), Some("new note"));

        let (unbounded, truncated) = db
            .list_dispatches_with_status(&statuses, usize::MAX)
            .unwrap();
        assert!(!truncated);
        assert_eq!(unbounded.len(), 2);

        let (empty, truncated) = db.list_dispatches_with_status(&[], 1).unwrap();
        assert!(empty.is_empty());
        assert!(!truncated);
    }

    #[test]
    fn roster_status_projection_is_bounded_and_omits_report_and_note() {
        use crate::issue::{AgentDispatchStatus as S, NewDispatch};

        let db = Db::open_memory().unwrap();
        let mut ids = Vec::new();
        for path in ["/wt/old", "/wt/new"] {
            let id = db
                .put_agent_dispatch(NewDispatch {
                    issue_id: "THE-259",
                    worktree_path: path,
                    agent_name: "codex",
                    stage: Some("code"),
                    parent_id: None,
                    session_id: Some(path),
                    artifact_path: None,
                    chunk_path: None,
                })
                .unwrap();
            db.update_dispatch_status(id, S::Running).unwrap();
            db.set_dispatch_report(id, "wide report").unwrap();
            db.stamp_dispatch_note(id, "wide note").unwrap();
            ids.push(id);
        }
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET dispatched_at_ms=100 WHERE id IN (?1, ?2)",
                params![ids[0], ids[1]],
            )
            .unwrap();

        let (rows, truncated) = db
            .list_roster_dispatches_with_status(&[S::Running], 1)
            .unwrap();
        assert!(truncated);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, ids[0], "the shared roster read is oldest first");

        let (rows, truncated) = db
            .list_roster_dispatches_newest_first(&[S::Running], 1)
            .unwrap();
        assert!(truncated);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, ids[1]);
        assert_eq!(rows[0].session_id.as_deref(), Some("/wt/new"));
        assert!(rows[0].report.is_none());
        assert!(rows[0].note.is_none());

        let (rows, truncated) = db
            .list_roster_dispatches_with_status(&[S::Running], 2)
            .unwrap();
        assert!(!truncated);
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .all(|row| row.report.is_none() && row.note.is_none())
        );
    }

    #[test]
    fn reaper_status_projection_caps_legacy_report_and_includes_note() {
        use crate::issue::{AgentDispatchStatus as S, NewDispatch};

        let db = Db::open_memory().unwrap();
        let id = db
            .put_agent_dispatch(NewDispatch {
                issue_id: "THE-259",
                worktree_path: "/wt/reaper",
                agent_name: "codex",
                stage: Some("code"),
                parent_id: None,
                session_id: Some("reaper-session"),
                artifact_path: Some("handoff.md"),
                chunk_path: None,
            })
            .unwrap();
        db.update_dispatch_status(id, S::Running).unwrap();
        let oversized = format!(
            "PASS\n{}",
            "é".repeat(crate::pipeline_report::REPORT_MAX_CHARS)
        );
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET report=?1, note=?2 WHERE id=?3",
                rusqlite::params![oversized, "unneeded note", id],
            )
            .unwrap();

        let (rows, truncated) = db.reap_dispatches_with_status(&[S::Running], 1).unwrap();
        assert!(!truncated);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].status, S::Running);
        assert_eq!(rows[0].note.as_deref(), Some("unneeded note"));
        let report = rows[0].report.as_deref().unwrap();
        assert_eq!(
            report.chars().count(),
            crate::pipeline_report::REPORT_MAX_CHARS
        );
        assert_eq!(
            crate::pipeline_report::verdict_of(Some(report)),
            crate::pipeline_report::Verdict::Pass
        );
    }

    #[test]
    fn reaper_query_does_not_spend_its_limit_on_ordinary_human_parked_rows() {
        use crate::issue::{AgentDispatchStatus as S, NewDispatch};

        let db = Db::open_memory().unwrap();
        let insert_parked = |issue_id, worktree_path, note| {
            let id = db
                .put_agent_dispatch(NewDispatch {
                    issue_id,
                    worktree_path,
                    agent_name: "codex",
                    stage: Some("code"),
                    parent_id: None,
                    session_id: Some(worktree_path),
                    artifact_path: Some("handoff.md"),
                    chunk_path: None,
                })
                .unwrap();
            db.update_dispatch_status(id, S::WaitingHuman).unwrap();
            db.append_dispatch_note(id, note).unwrap();
            id
        };
        let _ordinary = insert_parked("linear:THE-3688-a", "/wt/ordinary", "waiting for approval");
        let daemon_parked = insert_parked(
            "linear:THE-3688-b",
            "/wt/daemon-parked",
            "reaped (daemon): worker exited; parked for a supervisor",
        );
        let old_daemon_park = insert_parked(
            "linear:THE-3688-c",
            "/wt-old-park",
            "reaped (daemon): an earlier run parked for a supervisor",
        );
        db.append_dispatch_note(old_daemon_park, "operator kept the replacement parked")
            .unwrap();

        let (rows, truncated) = db
            .reap_dispatches_with_status(&[S::WaitingHuman], 1)
            .unwrap();
        assert!(!truncated);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, daemon_parked);
        assert!(
            rows[0]
                .note
                .as_deref()
                .is_some_and(|note| note.starts_with("reaped (daemon): "))
        );
    }

    #[test]
    fn roster_window_keeps_every_active_row_and_caps_history() {
        use crate::issue::{AgentDispatchStatus as S, NewDispatch};

        let db = Db::open_memory().unwrap();
        let mut finished = Vec::new();
        for (index, status) in [S::Merged, S::Done, S::Failed, S::Abandoned, S::Done]
            .into_iter()
            .enumerate()
        {
            let id = db
                .put_agent_dispatch(NewDispatch {
                    issue_id: "THE-259",
                    worktree_path: "/wt/finished",
                    agent_name: "codex",
                    stage: Some("code"),
                    parent_id: None,
                    session_id: None,
                    artifact_path: None,
                    chunk_path: None,
                })
                .unwrap();
            db.update_dispatch_status(id, status).unwrap();
            db.conn()
                .execute(
                    "UPDATE agent_dispatches SET dispatched_at_ms=?1 WHERE id=?2",
                    rusqlite::params![100 + index as i64, id],
                )
                .unwrap();
            if index == 4 {
                db.set_dispatch_report(id, "not projected").unwrap();
                db.stamp_dispatch_note(id, "not projected").unwrap();
            }
            finished.push(id);
        }
        for (index, status) in [S::WaitingHuman, S::Running].into_iter().enumerate() {
            let id = db
                .put_agent_dispatch(NewDispatch {
                    issue_id: "THE-259",
                    worktree_path: "/wt/active",
                    agent_name: "codex",
                    stage: Some("review"),
                    parent_id: None,
                    session_id: None,
                    artifact_path: None,
                    chunk_path: None,
                })
                .unwrap();
            db.update_dispatch_status(id, status).unwrap();
            db.conn()
                .execute(
                    "UPDATE agent_dispatches SET dispatched_at_ms=?1 WHERE id=?2",
                    rusqlite::params![index as i64 + 1, id],
                )
                .unwrap();
        }

        let (window, truncated) = db.list_dispatch_roster_window(10, 3).unwrap();
        assert!(truncated);
        assert_eq!(window.len(), 5);
        assert_eq!(
            window[..3].iter().map(|row| row.id).collect::<Vec<_>>(),
            finished[2..].iter().rev().copied().collect::<Vec<_>>()
        );
        assert_eq!(
            window[3..]
                .iter()
                .filter(|row| row.status.is_active())
                .count(),
            2
        );
        assert!(window.windows(2).all(|pair| {
            (pair[0].dispatched_at_ms, pair[0].id) > (pair[1].dispatched_at_ms, pair[1].id)
        }));
        assert!(
            window
                .iter()
                .all(|row| row.note.is_none() && row.report.is_none())
        );

        let (all, truncated) = db.list_dispatch_roster_window(10, 10).unwrap();
        assert!(!truncated);
        assert_eq!(all.len(), 7);
        let (active_overflow, truncated) = db.list_dispatch_roster_window(1, 10).unwrap();
        assert!(truncated);
        assert_eq!(
            active_overflow
                .iter()
                .filter(|row| row.status.is_active())
                .count(),
            1
        );
        let (empty, truncated) = db.list_dispatch_roster_window(0, 0).unwrap();
        assert!(empty.is_empty());
        assert!(!truncated);
    }

    #[test]
    fn newest_dispatches_with_status_returns_newest_first_and_flags_truncation() {
        use crate::issue::{AgentDispatchStatus as S, NewDispatch};

        let db = Db::open_memory().unwrap();
        let mut ids = Vec::new();
        for index in 0..3 {
            let id = db
                .put_agent_dispatch(NewDispatch {
                    issue_id: "THE-1182",
                    worktree_path: "/wt/history",
                    agent_name: "codex",
                    stage: Some("code"),
                    parent_id: None,
                    session_id: None,
                    artifact_path: None,
                    chunk_path: None,
                })
                .unwrap();
            db.update_dispatch_status(id, S::Done).unwrap();
            db.conn()
                .execute(
                    "UPDATE agent_dispatches SET dispatched_at_ms=?1 WHERE id=?2",
                    rusqlite::params![i64::from(index), id],
                )
                .unwrap();
            ids.push(id);
        }

        let (newest, truncated) = db.newest_dispatches_with_status(&[S::Done], 2).unwrap();
        assert!(truncated);
        assert_eq!(
            newest.iter().map(|row| row.id).collect::<Vec<_>>(),
            ids[1..].iter().rev().copied().collect::<Vec<_>>()
        );
        let (empty, truncated) = db.newest_dispatches_with_status(&[], 2).unwrap();
        assert!(empty.is_empty());
        assert!(!truncated);
    }

    #[test]
    fn dispatch_child_stages_maps_every_parent() {
        use crate::issue::NewDispatch;

        let db = Db::open_memory().unwrap();
        let parent = db
            .put_agent_dispatch(NewDispatch {
                issue_id: "THE-1182",
                worktree_path: "/wt/parent",
                agent_name: "codex",
                stage: Some("parent"),
                parent_id: None,
                session_id: None,
                artifact_path: None,
                chunk_path: None,
            })
            .unwrap();
        for stage in ["test", "review"] {
            db.put_agent_dispatch(NewDispatch {
                issue_id: "THE-1182",
                worktree_path: "/wt/child",
                agent_name: "codex",
                stage: Some(stage),
                parent_id: Some(parent),
                session_id: None,
                artifact_path: None,
                chunk_path: None,
            })
            .unwrap();
        }

        assert_eq!(
            db.dispatch_child_stages().unwrap()[&parent],
            vec![String::from("test"), String::from("review")]
        );
    }

    #[test]
    fn blank_stage_dispatches_are_plain_not_pipeline_children() {
        use crate::issue::{AgentDispatchStatus as S, NewDispatch};

        let db = Db::open_memory().unwrap();
        let parent = db
            .put_agent_dispatch(NewDispatch {
                issue_id: "THE-259",
                worktree_path: "/wt/parent",
                agent_name: "codex",
                stage: Some("code"),
                parent_id: None,
                session_id: None,
                artifact_path: None,
                chunk_path: None,
            })
            .unwrap();
        let blank = db
            .put_agent_dispatch(NewDispatch {
                issue_id: "THE-259",
                worktree_path: "/wt/blank",
                agent_name: "codex",
                stage: Some("   "),
                parent_id: Some(parent),
                session_id: None,
                artifact_path: None,
                chunk_path: None,
            })
            .unwrap();
        let unicode_blank = db
            .put_agent_dispatch(NewDispatch {
                issue_id: "THE-259",
                worktree_path: "/wt/unicode-blank",
                agent_name: "codex",
                stage: Some("\u{00a0}"),
                parent_id: Some(parent),
                session_id: None,
                artifact_path: None,
                chunk_path: None,
            })
            .unwrap();
        let typed = db
            .put_agent_dispatch(NewDispatch {
                issue_id: "THE-259",
                worktree_path: "/wt/typed",
                agent_name: "codex",
                stage: Some("\u{00a0}"),
                parent_id: None,
                session_id: None,
                artifact_path: None,
                chunk_path: None,
            })
            .unwrap();
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET dispatch_kind='stage' WHERE id=?1",
                params![typed],
            )
            .unwrap();
        db.update_dispatch_status(blank, S::Running).unwrap();
        db.update_dispatch_status(unicode_blank, S::Running)
            .unwrap();
        db.update_dispatch_status(typed, S::Running).unwrap();
        assert_eq!(db.dispatch_kind(blank).unwrap().as_deref(), Some("plain"));
        assert_eq!(
            db.dispatch_kind(unicode_blank).unwrap().as_deref(),
            Some("plain")
        );
        assert_eq!(
            db.latest_plain_dispatch_for_worktree_agent("/wt/blank", "codex")
                .unwrap()
                .map(|row| row.id),
            Some(blank)
        );
        assert_eq!(
            db.latest_plain_dispatch_for_worktree_agent("/wt/unicode-blank", "codex")
                .unwrap()
                .map(|row| row.id),
            Some(unicode_blank)
        );
        assert!(
            db.latest_plain_dispatch_for_worktree_agent("/wt/typed", "codex")
                .unwrap()
                .is_none(),
            "a typed pipeline row must not fall back to plain"
        );
        assert!(
            !db.dispatch_child_stages()
                .unwrap()
                .get(&parent)
                .is_some_and(|stages| stages.iter().any(|stage| stage.trim().is_empty())),
            "blank stages are plain, not pipeline children"
        );
    }

    #[test]
    fn dispatch_history_page_walks_the_roster_without_gap_or_overlap() {
        use crate::issue::NewDispatch;

        let db = Db::open_memory().unwrap();
        let mut ids = Vec::new();
        for index in 0..5 {
            ids.push(
                db.put_agent_dispatch(NewDispatch::new(
                    &format!("THE-{index}"),
                    "/wt/history-page",
                    "codex",
                ))
                .unwrap(),
            );
        }
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET dispatched_at_ms=100 WHERE id IN (?1, ?2)",
                params![ids[0], ids[1]],
            )
            .unwrap();
        let expected = db
            .list_dispatches()
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>();
        let (first, first_truncated) = db.dispatch_history_page(None, 2).unwrap();
        let (second, second_truncated) = db
            .dispatch_history_page(first.last().map(|row| row.id), 2)
            .unwrap();
        let (third, third_truncated) = db
            .dispatch_history_page(second.last().map(|row| row.id), 2)
            .unwrap();
        let actual = first
            .into_iter()
            .chain(second)
            .chain(third)
            .map(|row| row.id)
            .collect::<Vec<_>>();

        assert!(first_truncated);
        assert!(second_truncated);
        assert!(!third_truncated);
        assert_eq!(actual, expected);
    }

    #[test]
    fn dispatch_history_page_refuses_an_unknown_cursor() {
        let db = Db::open_memory().unwrap();
        let error = db.dispatch_history_page(Some(999), 2).unwrap_err();

        assert!(error.to_string().contains("999"));
    }

    #[test]
    fn dispatch_history_page_queries_use_the_order_index() {
        let db = Db::open_memory().unwrap();
        let head_sql = format!("EXPLAIN QUERY PLAN {}", Db::dispatch_history_sql(false));
        let mut head_statement = db.conn().prepare(&head_sql).unwrap();
        let head_plan = head_statement
            .query_map(params![10_i64], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let head_details = head_plan.join("\n");
        assert!(
            head_details.contains("idx_agent_dispatches_dispatched"),
            "head query must use the roster order index; plan:\n{head_details}"
        );
        assert!(
            !head_details.contains("TEMP B-TREE"),
            "head query must avoid a temporary sort; plan:\n{head_details}"
        );

        let cursor_sql = format!("EXPLAIN QUERY PLAN {}", Db::dispatch_history_sql(true));
        let mut cursor_statement = db.conn().prepare(&cursor_sql).unwrap();
        let cursor_plan = cursor_statement
            .query_map(params![100_i64, 1_i64, 10_i64], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let cursor_details = cursor_plan.join("\n");
        assert!(
            cursor_details.contains("idx_agent_dispatches_dispatched"),
            "cursor query must use the roster order index; plan:\n{cursor_details}"
        );
        assert!(
            !cursor_details.contains("TEMP B-TREE"),
            "cursor query must avoid a temporary sort; plan:\n{cursor_details}"
        );
    }

    #[test]
    fn has_dispatch_for_issue_stage_probes_the_issue_index() {
        let db = Db::open_memory().unwrap();
        // 500 rows of an unrelated issue, so the probe has to skip them all.
        seed_dispatch_rows(&db, 500, "done");
        db.put_agent_dispatch(crate::issue::NewDispatch {
            issue_id: "linear:THE-1",
            worktree_path: "/wt/lane",
            agent_name: "codex",
            stage: Some("coder"),
            parent_id: None,
            session_id: None,
            artifact_path: None,
            chunk_path: None,
        })
        .unwrap();
        assert!(
            db.has_dispatch_for_issue_stage("linear:THE-1", "coder")
                .unwrap()
        );
        assert!(
            !db.has_dispatch_for_issue_stage("linear:THE-1", "review")
                .unwrap()
        );
        assert!(
            !db.has_dispatch_for_issue_stage("linear:THE-2", "coder")
                .unwrap()
        );
        // A stage-less row never matches a named stage.
        assert!(
            !db.has_dispatch_for_issue_stage("linear:CAP", "coder")
                .unwrap()
        );

        let sql = format!("EXPLAIN QUERY PLAN {HAS_DISPATCH_FOR_ISSUE_STAGE_SQL}");
        let mut statement = db.conn().prepare(&sql).unwrap();
        let plan = statement
            .query_map(params!["linear:THE-1", "coder"], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n");
        assert!(
            plan.contains("idx_agent_dispatches_issue_worktree"),
            "the probe must seek the issue index, not scan the roster; plan:\n{plan}"
        );
        assert!(
            !plan.contains("SCAN agent_dispatches"),
            "the probe must not scan the roster; plan:\n{plan}"
        );
    }

    fn seed_dispatch_rows(db: &Db, count: usize, status: &str) {
        db.conn()
            .execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1) \
                 INSERT INTO agent_dispatches \
                 (issue_id, worktree_path, agent_name, dispatched_at_ms, status) \
                 SELECT 'linear:CAP', '/wt/cap', 'a', i, ?2 FROM n",
                params![count as i64, status],
            )
            .unwrap();
    }

    fn dispatch_row_count(db: &Db) -> i64 {
        db.conn()
            .query_row("SELECT COUNT(*) FROM agent_dispatches", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[test]
    fn roster_active_ceiling_refuses_the_row_readers_could_not_see() {
        let db = Db::open_memory().unwrap();
        seed_dispatch_rows(&db, Db::ROSTER_ACTIVE_LIMIT - 1, "queued");

        db.put_agent_dispatch(crate::issue::NewDispatch::new("linear:CAP", "/wt/cap", "a"))
            .unwrap();
        let error = db
            .put_agent_dispatch(crate::issue::NewDispatch::new("linear:CAP", "/wt/cap", "a"))
            .unwrap_err();

        assert_eq!(
            error.downcast_ref::<RosterActiveCeiling>(),
            Some(&RosterActiveCeiling {
                active: Db::ROSTER_ACTIVE_LIMIT,
                limit: Db::ROSTER_ACTIVE_LIMIT,
            })
        );
        assert_eq!(dispatch_row_count(&db), Db::ROSTER_ACTIVE_LIMIT as i64);
    }

    #[test]
    fn roster_active_ceiling_frees_a_slot_when_a_row_finishes() {
        let db = Db::open_memory().unwrap();
        seed_dispatch_rows(&db, Db::ROSTER_ACTIVE_LIMIT, "queued");
        let first_id: i64 = db
            .conn()
            .query_row("SELECT id FROM agent_dispatches LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();

        db.update_dispatch_status(first_id, crate::issue::AgentDispatchStatus::Done)
            .unwrap();
        // Positive control: a terminal transition releases one admission slot.
        db.put_agent_dispatch(crate::issue::NewDispatch::new("linear:CAP", "/wt/cap", "a"))
            .unwrap();
        assert_eq!(dispatch_row_count(&db), Db::ROSTER_ACTIVE_LIMIT as i64 + 1);
    }

    #[test]
    fn roster_active_ceiling_ignores_terminal_rows() {
        let db = Db::open_memory().unwrap();
        seed_dispatch_rows(&db, 5000, "done");

        db.put_agent_dispatch(crate::issue::NewDispatch::new("linear:CAP", "/wt/cap", "a"))
            .unwrap();
        assert_eq!(dispatch_row_count(&db), 5001);
    }

    #[test]
    fn roster_active_ceiling_refusal_through_checked_put_writes_nothing() {
        let db = Db::open_memory().unwrap();
        seed_dispatch_rows(&db, Db::ROSTER_ACTIVE_LIMIT, "queued");

        let error = db
            .put_dispatch_with_parent_check(crate::issue::NewDispatch::new(
                "linear:CAP",
                "/wt/cap",
                "a",
            ))
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<RosterActiveCeiling>(),
            Some(&RosterActiveCeiling {
                active: Db::ROSTER_ACTIVE_LIMIT,
                limit: Db::ROSTER_ACTIVE_LIMIT,
            })
        );
        assert_eq!(dispatch_row_count(&db), Db::ROSTER_ACTIVE_LIMIT as i64);
    }

    #[test]
    fn scoped_worktree_dispatch_queries_match_the_in_rust_roster_scan() {
        use crate::issue::{AgentDispatchStatus as S, NewDispatch};
        let db = Db::open_memory().unwrap();
        let put = |wt: &'static str, agent: &'static str, stage: Option<&'static str>, st: S| {
            let mut new = NewDispatch::new("linear:EQ-1", wt, agent);
            new.stage = stage;
            let id = db.put_agent_dispatch(new).unwrap();
            db.update_dispatch_status(id, st).unwrap();
            id
        };
        put("/wt/a", "land", None, S::Done);
        put("/wt/a", "land", None, S::Failed);
        put("/wt/a", "coder", None, S::Running);
        put("/wt/a", "land", Some("code"), S::Running);
        put("/wt/b", "land", None, S::Running);
        put("/wt/a", "land", None, S::Done);
        put("/wt/a", "coder", None, S::Merged);
        for wt in ["/wt/a", "/wt/b", "/wt/none"] {
            for agent in ["land", "coder", "other"] {
                let mut rows = db.list_dispatches().unwrap();
                rows.sort_by_key(|row| row.id);
                let old = rows
                    .iter()
                    .rev()
                    .find(|r| r.worktree_path == wt && r.stage.is_none() && r.agent_name == agent)
                    .map(|r| r.id);
                let new = db
                    .latest_plain_dispatch_for_worktree_agent(wt, agent)
                    .unwrap()
                    .map(|r| r.id);
                assert_eq!(new, old, "plain {wt} {agent}");
            }
            let mut rows = db.list_dispatches().unwrap();
            rows.sort_by_key(|row| row.id);
            let old = rows
                .iter()
                .rev()
                .find(|r| r.worktree_path == wt && r.status.is_active())
                .map(|r| r.id);
            let new = db
                .latest_active_dispatch_for_worktree(wt)
                .unwrap()
                .map(|r| r.id);
            assert_eq!(new, old, "active {wt}");
        }
        let active = db
            .latest_active_dispatch_for_worktree("/wt/a")
            .unwrap()
            .unwrap();
        assert_eq!(active.stage.as_deref(), Some("code"));
        assert!(
            db.latest_active_dispatch_for_worktree("/wt/none")
                .unwrap()
                .is_none()
        );
    }
}
