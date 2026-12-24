//! `notifications.list` / `notifications.ack` (THE-2172).

use super::approvals::is_request_row;
use super::{JsonResult, decode, encode, feed};
use crate::daemon::service::DaemonService;
use thegn_core::db::Db;
use thegn_core::notification_query::{
    AckTarget, NotificationsAckRequest, NotificationsListRequest, ack_target,
};
use thegn_core::store::{NotificationStore, WorktreeAuxStore};
use thegn_svc::control::ControlError;

fn list_sync(db: &Db, req: &NotificationsListRequest) -> anyhow::Result<serde_json::Value> {
    let (rows, unread_total) = db.list_notifications(
        req.kind.as_deref(),
        req.unread == Some(true),
        req.since,
        req.worktree.as_deref(),
        req.effective_limit(),
    )?;
    let pr_rows = db.list_pr_queue().unwrap_or_default();
    let notifications = rows
        .into_iter()
        .map(|mut n| {
            n.message = thegn_core::notification_query::clip_message(&n.message);
            let code = crate::ci_refresh::ci_autofix::candidate_from_notification(&n).and_then(
                |candidate| {
                    pr_rows
                        .iter()
                        .find(|row| {
                            row.worktree.as_deref() == Some(candidate.worktree.as_str())
                                && row.admission_refusal_head.as_deref()
                                    == Some(candidate.head_sha.as_str())
                                && row.headless_hold_code().is_some()
                        })
                        .and_then(|row| row.headless_hold_code())
                },
            );
            let mut value = serde_json::to_value(n)?;
            value["headless_hold_code"] = serde_json::to_value(code)?;
            Ok(value)
        })
        .collect::<Result<Vec<_>, serde_json::Error>>()?;
    Ok(serde_json::json!({ "notifications": notifications, "unread_total": unread_total }))
}

/// Apply an ack; returns the number of rows that were unread beforehand
/// (best effort). Approval-request rows are never acked through this capability,
/// so neither the Lead nor an "ack all" can hide a request from the owner (THE-3421).
fn ack_sync(db: &Db, target: &AckTarget) -> anyhow::Result<usize> {
    db.transaction_immediate(|db| {
        let ackable: Vec<_> = db
            .get_unread_notifications()?
            .into_iter()
            .filter(|n| !is_request_row(n))
            .filter(|n| match target {
                AckTarget::One(id) => n.id == *id,
                AckTarget::All => true,
                AckTarget::Worktree(w) => n.worktree_path == *w,
            })
            .collect();
        for n in &ackable {
            db.mark_notification_read(n.id)?;
        }
        Ok(ackable.len())
    })
}

/// Answer `notifications.list`.
pub(crate) async fn list(svc: &DaemonService, req: serde_json::Value) -> JsonResult {
    let req: NotificationsListRequest = decode(req)?;
    req.validate().map_err(ControlError::InvalidArgument)?;
    let out = svc.with_db(move |db| list_sync(db, &req)).await?;
    Ok(out)
}

/// Answer `notifications.ack`; exactly one of `id`, `all`, `worktree`.
pub(crate) async fn ack(svc: &DaemonService, req: serde_json::Value) -> JsonResult {
    let req: NotificationsAckRequest = decode(req)?;
    let target = ack_target(&req).map_err(ControlError::InvalidArgument)?;
    let t = target.clone();
    let acked = svc.with_db(move |db| ack_sync(db, &t)).await?;
    if let AckTarget::One(id) = target {
        feed::notification(&svc.events, id);
    }
    encode(&thegn_core::notification_query::NotificationsAckReply { acked })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(db: &Db, worktree: &str) -> i64 {
        let source = thegn_core::approval_request::source_ref(
            "linear:THE-1",
            "code",
            "4babb0901f2c3d4e5f60718293a4b5c6d7e8f901",
        );
        db.put_notification("agent_attention", &source, "Approval requested", worktree)
            .unwrap()
    }

    fn unread_ids(db: &Db) -> Vec<i64> {
        db.get_unread_notifications()
            .unwrap()
            .iter()
            .map(|n| n.id)
            .collect()
    }

    #[test]
    fn ack_never_retires_an_approval_request() {
        // THE-3421: only approvals.resolve / redeem may retire a request.
        let db = Db::open_memory().unwrap();
        let req = ask(&db, "/a");
        let other = db.put_notification("agent_done", "i", "m", "/a").unwrap();

        assert_eq!(ack_sync(&db, &AckTarget::One(req)).unwrap(), 0);
        assert_eq!(unread_ids(&db), vec![other, req]);

        assert_eq!(ack_sync(&db, &AckTarget::Worktree("/a".into())).unwrap(), 1);
        assert_eq!(unread_ids(&db), vec![req]);

        db.put_notification("agent_done", "i", "m", "/b").unwrap();
        assert_eq!(ack_sync(&db, &AckTarget::All).unwrap(), 1);
        assert_eq!(unread_ids(&db), vec![req]);
    }

    #[test]
    fn ack_still_retires_a_malformed_approval_ref() {
        let db = Db::open_memory().unwrap();
        let forged = db
            .put_notification("agent_attention", "approval:garbage", "x", "")
            .unwrap();
        assert_eq!(ack_sync(&db, &AckTarget::One(forged)).unwrap(), 1);
        assert!(unread_ids(&db).is_empty());
    }

    #[test]
    fn ack_rolls_back_the_batch_when_a_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notifications.sqlite");
        let db = Db::open_at(&path).unwrap();
        let failing = db
            .put_notification("agent_done", "first", "x", "/a")
            .unwrap();
        let first_written = db
            .put_notification("agent_done", "second", "x", "/a")
            .unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER fail_notification_ack BEFORE UPDATE OF read ON notifications \
                 WHEN OLD.id = {failing} AND NEW.read = 1 BEGIN \
                 SELECT RAISE(ABORT, 'injected notification ack failure'); END;"
            ))
            .unwrap();

        assert!(ack_sync(&db, &AckTarget::All).is_err());
        let unread = unread_ids(&db);
        assert_eq!(unread.len(), 2);
        assert!(unread.contains(&first_written));
        assert!(unread.contains(&failing));
    }

    #[test]
    fn list_and_ack_against_an_isolated_db() {
        let db = Db::open_memory().unwrap();
        let a = db.put_notification("agent_done", "i", "m1", "/a").unwrap();
        let _b = db.put_notification("test_failed", "i", "m2", "/b").unwrap();
        let req = NotificationsListRequest {
            unread: Some(true),
            ..Default::default()
        };
        let out = list_sync(&db, &req).unwrap();
        assert_eq!(out["unread_total"], 2);
        assert_eq!(out["notifications"].as_array().unwrap().len(), 2);

        assert_eq!(ack_sync(&db, &AckTarget::One(a)).unwrap(), 1);
        assert_eq!(ack_sync(&db, &AckTarget::Worktree("/b".into())).unwrap(), 1);
        let out = list_sync(&db, &req).unwrap();
        assert_eq!(out["unread_total"], 0);
        assert!(out["notifications"].as_array().unwrap().is_empty());
        assert_eq!(ack_sync(&db, &AckTarget::All).unwrap(), 0);
    }

    #[test]
    fn list_projects_only_a_trusted_ci_hold_code_as_structured_data() {
        let db = Db::open_memory().unwrap();
        let worktree = "/repo/wt";
        db.enqueue_bound_pr(
            "/repo",
            7,
            Some(worktree),
            "feature",
            "main",
            "github",
            "https://github.com/acme/repo/pull/7",
        )
        .unwrap();
        let key = db.list_pr_queue().unwrap().remove(0).key;
        // Only a blocked row projects a typed headless hold code.
        db.update_pr_status(&key, "blocked_ci", Some("ci"), None, None)
            .unwrap();
        db.record_pr_agent_refusal(
            &key,
            None,
            Some("head-7"),
            &thegn_core::pr_queue::AgentAdmissionRefusal::UnsupportedHeadlessPlatform {
                kind: thegn_core::agent_task::TaskKind::PrCiFailure,
            },
        )
        .unwrap();
        db.put_notification(
            "pr_queue_needs_human",
            &format!("ci-autofix:{worktree}:run:job:head-7"),
            "CI job [thegn-headless-hold:v1:unsupported_headless_platform] failed",
            worktree,
        )
        .unwrap();
        db.put_notification(
            "pr_queue_needs_human",
            "ci-autofix:/repo/wt:run:other:head-8",
            "CI job [thegn-headless-hold:v1:unsupported_headless_platform] failed",
            worktree,
        )
        .unwrap();

        let reply = list_sync(&db, &NotificationsListRequest::default()).unwrap();
        let rows = reply["notifications"].as_array().unwrap();
        let real = rows
            .iter()
            .find(|row| row["issue_id"].as_str().unwrap().ends_with("head-7"))
            .unwrap();
        let forged = rows
            .iter()
            .find(|row| row["issue_id"].as_str().unwrap().ends_with("head-8"))
            .unwrap();
        assert_eq!(real["headless_hold_code"], "unsupported_headless_platform");
        assert!(forged["headless_hold_code"].is_null());
    }

    #[test]
    fn unread_rows_below_a_deep_read_history_are_listed_and_counted() {
        let db = Db::open_memory().unwrap();
        let old = db
            .put_notification("agent_attention", "i", "old but unread", "/a")
            .unwrap();
        // More read history above it than any list window reads.
        for n in 0..600 {
            let id = db
                .put_notification("agent_done", &format!("r{n}"), "seen", "/b")
                .unwrap();
            db.mark_notification_read(id).unwrap();
        }
        let req = NotificationsListRequest {
            unread: Some(true),
            ..Default::default()
        };
        let out = list_sync(&db, &req).unwrap();
        assert_eq!(out["unread_total"], 1);
        let listed = out["notifications"].as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], old);
        // An unfiltered list still reports the true unread total.
        let all = list_sync(&db, &NotificationsListRequest::default()).unwrap();
        assert_eq!(all["unread_total"], 1);
    }

    #[test]
    fn filtered_request_without_unread_returns_matching_rows_beyond_old_window() {
        let db = Db::open_memory().unwrap();
        db.put_notification("inbox_item", "old", "matching", "/a")
            .unwrap();
        for n in 0..600 {
            db.put_notification("agent_done", &format!("new-{n}"), "other", "/b")
                .unwrap();
        }
        let req = NotificationsListRequest {
            kind: Some("inbox_item".into()),
            limit: Some(1),
            ..Default::default()
        };

        let out = list_sync(&db, &req).unwrap();
        assert_eq!(out["unread_total"], 601);
        let rows = out["notifications"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["issue_id"], "old");
    }
}
