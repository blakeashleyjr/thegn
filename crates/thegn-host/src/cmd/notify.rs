//! `thegn notify` — plugin/script API for the notification tray.
//!
//! These subcommands write to the shared SQLite DB, which the running
//! thegn host picks up on its next 2s hydration tick.

#![allow(clippy::disallowed_macros)]

use clap::Subcommand;
use std::fmt::Write as _;
use thegn_core::store::NotificationStore;

#[derive(Subcommand, Clone)]
pub enum Action {
    /// Push a new notification into the tray.
    Push {
        /// Notification kind — one of the built-in kinds (listed in
        /// `--help`, each with its default priority) or any custom string.
        #[arg(long, default_value = "agent_done", long_help = kind_help())]
        kind: String,
        /// Opaque source reference (issue id, PR ref, worktree path, etc.).
        #[arg(long, default_value = "")]
        source: String,
        /// Human-readable message shown in the inbox.
        message: String,
        /// Worktree path this notification is most relevant to.
        #[arg(long, default_value = "")]
        worktree: String,
    },
    /// List current notifications (default: unread only).
    List {
        /// Include already-read notifications.
        #[arg(long, short = 'a')]
        all: bool,
        /// Output as JSON (one object per line).
        #[arg(long)]
        json: bool,
        /// Max number of notifications to return.
        #[arg(long, default_value = "50")]
        limit: usize,
    },
    /// Mark a notification as read.
    Read {
        /// Notification id (from `notify list`).
        id: i64,
    },
    /// Mark all notifications as read (pending approval requests stay unread).
    ReadAll,
    /// Delete a notification.
    Dismiss {
        /// Notification id (from `notify list`).
        id: i64,
    },
    /// Delete all notifications (pending approval requests are kept).
    DismissAll,
}

pub fn run(action: Action) -> anyhow::Result<()> {
    let db = thegn_core::db::Db::open()?;
    run_with(&db, action)
}

fn run_with(db: &thegn_core::db::Db, action: Action) -> anyhow::Result<()> {
    match action {
        Action::Push {
            kind,
            source,
            message,
            worktree,
        } => {
            let id = crate::automation_events::emit(db, &kind, &source, &message, &worktree)?;
            println!("{id}");
        }
        Action::List { all, json, limit } => {
            let filtered = list_rows(db, all, limit)?;
            if json {
                for n in filtered {
                    println!("{}", super::serialize_terminal_json(&n)?);
                }
            } else {
                for n in filtered {
                    let read_tag = if n.read { "[read] " } else { "" };
                    println!(
                        "{:>6}  {}  {read_tag}{}  ({})",
                        n.id,
                        thegn_core::pipeline_report::display_fit(&n.source_ref, 16),
                        thegn_core::terminal_text::display_text(&n.message),
                        thegn_core::terminal_text::display_text(&n.worktree_path),
                    );
                }
            }
        }
        Action::Read { id } => {
            // A missing id is reported (exit 3) rather than silently accepted,
            // so scripts can tell "marked read" from "nothing there".
            if db.mark_notification_read(id)? == 0 {
                return Err(not_found(id));
            }
        }
        Action::ReadAll => {
            db.mark_all_notifications_read()?;
        }
        Action::Dismiss { id } => {
            if db.delete_notification(id)? == 0 {
                return Err(not_found(id));
            }
        }
        Action::DismissAll => {
            // Delete all notifications except unread pending approval
            // requests, which only an approval decision retires (no
            // confirmation — non-interactive context) in ONE statement: a row-by-row loop let concurrently
            // pushed rows survive and left a partial dismissal on error.
            db.delete_all_notifications()?;
        }
    }
    Ok(())
}

fn not_found(id: i64) -> anyhow::Error {
    let message = format!("no notification with id {id}");
    crate::public_refusal(message.clone()).context(super::NotFound(message))
}

/// The rows `notify list` prints: newest first, at most `limit`. The unread
/// filter runs in the query, before the cap — capping all rows first and then
/// dropping read ones hid older unread notifications behind newer read ones.
fn list_rows(
    db: &thegn_core::db::Db,
    all: bool,
    limit: usize,
) -> anyhow::Result<Vec<thegn_core::notification::Notification>> {
    if all {
        return db.get_all_notifications(limit);
    }
    db.get_unread_notifications_limited(limit)
}

/// The `--kind` long help, generated from `NotificationKind::ALL` so the CLI
/// can never list a stale subset of the kinds (the single source is the enum;
/// `config.toml.example`'s prose is pinned to it by a core test).
fn kind_help() -> String {
    use thegn_core::notification::NotificationKind;
    let mut out = String::from(
        "Notification kind. Built-in kinds (default priority in brackets) — any \
         other string is accepted as a custom kind:\n",
    );
    for k in NotificationKind::ALL {
        writeln!(
            out,
            "  {:<22} [{}]",
            k.as_str(),
            k.default_priority().as_str()
        )
        .expect("writing to String cannot fail");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::db::Db;
    use thegn_core::store::NotificationStore;

    fn push(db: &Db, source: &str) -> i64 {
        db.put_notification("agent_done", source, "done", "/wt")
            .unwrap()
    }

    fn is_not_found(error: &anyhow::Error) -> bool {
        error.downcast_ref::<super::super::NotFound>().is_some()
    }

    #[test]
    fn read_and_dismiss_of_a_missing_id_fail_as_not_found() {
        let db = Db::open_memory().unwrap();
        let id = push(&db, "linear:A-1");

        let error = run_with(&db, Action::Read { id: id + 999_999 }).unwrap_err();
        assert!(is_not_found(&error), "{error:#}");
        let error = run_with(&db, Action::Dismiss { id: id + 999_999 }).unwrap_err();
        assert!(is_not_found(&error), "{error:#}");

        run_with(&db, Action::Read { id }).unwrap();
        assert!(db.get_all_notifications(10).unwrap()[0].read);
        run_with(&db, Action::Dismiss { id }).unwrap();
        // A second dismiss of the same id now has nothing to delete.
        let error = run_with(&db, Action::Dismiss { id }).unwrap_err();
        assert!(is_not_found(&error), "{error:#}");
    }

    #[test]
    fn dismiss_all_clears_the_tray_and_succeeds_when_empty() {
        let db = Db::open_memory().unwrap();
        push(&db, "linear:A-1");
        push(&db, "linear:A-2");
        run_with(&db, Action::DismissAll).unwrap();
        assert!(db.get_all_notifications(10).unwrap().is_empty());
        run_with(&db, Action::DismissAll).unwrap();
    }

    /// THE-4040: `read-all` and `dismiss-all` leave a pending approval request
    /// in `approvals.list` and the Lead bar's approval count.
    #[test]
    fn read_all_and_dismiss_all_keep_a_pending_approval_listed() {
        let db = Db::open_memory().unwrap();
        let source =
            thegn_core::approval_request::source_ref("linear:THE-1", "land", &"a".repeat(40));
        db.put_notification("agent_attention", &source, "approve?", "/wt")
            .unwrap();
        push(&db, "linear:A-1");
        let listed = |db: &Db| {
            crate::daemon::lead_caps::approvals::pending_with_ttl(
                db,
                thegn_core::util::now_ms(),
                0,
                50,
                None,
            )
            .unwrap()
            .len()
        };
        assert_eq!(listed(&db), 1);
        run_with(&db, Action::ReadAll).unwrap();
        assert_eq!(listed(&db), 1);
        run_with(&db, Action::DismissAll).unwrap();
        assert_eq!(listed(&db), 1);
        // Only the unrelated row went.
        assert_eq!(db.get_all_notifications(10).unwrap().len(), 1);
    }

    #[test]
    fn dismiss_all_rolls_back_when_one_delete_is_rejected() {
        let _state = crate::testenv::IsolatedState::new();
        let db = Db::open().unwrap();
        push(&db, "linear:THE-1");
        push(&db, "linear:THE-2");

        let conn = rusqlite::Connection::open(thegn_core::db::state_db_path()).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_oldest_notification_delete
             BEFORE DELETE ON notifications
             WHEN OLD.id = (SELECT MIN(id) FROM notifications)
             BEGIN SELECT RAISE(ABORT, 'injected oldest-row failure'); END;",
        )
        .unwrap();

        assert!(run_with(&db, Action::DismissAll).is_err());
        let rows = db.get_all_notifications(10).unwrap();
        assert_eq!(
            rows.len(),
            2,
            "a failed single-statement delete rolls back all rows"
        );
    }

    #[test]
    fn unread_list_caps_after_filtering_so_older_unread_rows_still_show() {
        let db = Db::open_memory().unwrap();
        db.put_notification("agent_done", "ref:old", "old unread", "/wt")
            .unwrap();
        let mut newest_unread = Vec::new();
        for i in 0..3 {
            let id = db
                .put_notification("agent_done", &format!("ref:{i}"), "newer", "/wt")
                .unwrap();
            if i == 1 {
                newest_unread.push(id);
            } else {
                db.mark_notification_read(id).unwrap();
            }
        }
        let newest = db
            .put_notification("agent_done", "ref:newest", "newest unread", "/wt")
            .unwrap();
        newest_unread.push(newest);
        let rows = list_rows(&db, false, 2).unwrap();
        assert_eq!(
            rows.iter().map(|n| n.id).collect::<Vec<_>>(),
            newest_unread.into_iter().rev().collect::<Vec<_>>(),
            "the newest unread rows must be listed even behind newer read rows"
        );
        assert!(list_rows(&db, false, 0).unwrap().is_empty());
        let all = list_rows(&db, true, 2).unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|n| n.read), "--all includes read rows");
    }
}
