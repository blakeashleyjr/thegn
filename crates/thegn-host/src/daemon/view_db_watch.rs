//! Cross-process invalidation for the topics whose source is the shared state
//! database (`pipeline`, `shares`).
//!
//! Neither topic has a timer: their bodies are pure functions of database rows
//! (no clock appears in them; a client derives elapsed time from the stamps),
//! so the only thing that can make one stale is a write. Writers fall in two
//! classes:
//!
//! - **This daemon's own.** Every control verb and background pass that
//!   changes a pipeline row pokes the topic directly (`dispatch_put`,
//!   `dispatch_set_status*`, the reaper and retry passes, stage launch), exactly
//!   as `notifications` is poked by its verbs. This class never needs a watcher.
//! - **Another process's:** the TUI, `thegn share`, `thegn forward`,
//!   `thegn dispatch`, which open the database themselves (the ratchet
//!   `test/view-invalidation-ratchet.txt` pins every such source file). For
//!   these the daemon watches the state directory and, when the files settle,
//!   asks SQLite one cheap question: `PRAGMA data_version`, which moves only
//!   when a *different* connection committed. Only a changed version pokes the
//!   topics; the daemon's own commits (which have no effect on it) and
//!   unrelated file churn cost one pragma and no rebuild.
//!
//! # Gating
//!
//! Exactly the discipline of `view_config`: nothing exists until one of the two
//! topics is first built (so with no subscriber there is no thread, no watch
//! and no read), the thread blocks on a channel (no timer, no polling, nothing
//! while the directory is quiet), and it ends when the service is dropped. A
//! daemon whose database is in memory (a test) has no other writer and starts
//! nothing.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex};

use thegn_core::view::TopicId;

use super::service::DaemonService;

/// Services whose watcher was started (at most once each).
static WATCHING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// The topics this watcher invalidates.
pub(crate) const TOPICS: [TopicId; 2] = [TopicId::Pipeline, TopicId::Shares];

/// Start `svc`'s state-database watcher if it is not running. Idempotent and
/// cheap after the first call. Call it from a DB-backed topic's builder.
pub(crate) async fn ensure_watching(svc: &Arc<DaemonService>) {
    let id = svc.daemon_id.clone();
    if !WATCHING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(id.clone())
    {
        return;
    }
    let probe = svc
        .with_db(|db| Ok((db.file_path(), db.data_version()?)))
        .await;
    let (path, baseline) = match probe {
        Ok((Some(path), version)) => (path, version),
        // An in-memory database has no other writer; nothing to watch.
        Ok((None, _)) => return,
        Err(error) => {
            tracing::warn!(target: "thegn::views", %error, "state db watcher not started");
            forget(&id);
            return;
        }
    };
    let Some(dir) = path.parent().map(std::path::Path::to_path_buf) else {
        return;
    };
    let weak = Arc::downgrade(svc);
    let spawned = thegn_core::thread_name::try_spawn_named("thegn-viewdb", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let mut seen = baseline;
        // `catch_up`: a commit between the baseline read above and the watch
        // registration raises no event.
        super::view_config::watch_dir_with(&dir, true, || {
            let Some(svc) = weak.upgrade() else {
                return false;
            };
            if let Some(now) = data_version(&svc)
                && changed(&mut seen, now)
            {
                for topic in &TOPICS {
                    svc.views.poke(topic);
                }
            }
            true
        });
    });
    if let Err(error) = spawned {
        forget(&id);
        tracing::warn!(
            target: "thegn::views",
            %error,
            "state db watcher thread not started; pipeline and shares follow a re-subscribe"
        );
    }
}

fn forget(id: &str) {
    WATCHING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(id);
}

fn data_version(svc: &DaemonService) -> Option<i64> {
    let db = svc.db.lock().unwrap_or_else(|p| p.into_inner());
    match db.data_version() {
        Ok(version) => Some(version),
        Err(error) => {
            tracing::debug!(target: "thegn::views", %error, "data_version unreadable");
            None
        }
    }
}

/// Whether `now` differs from the last seen version, recording it. Pure.
fn changed(seen: &mut i64, now: i64) -> bool {
    if *seen == now {
        return false;
    }
    *seen = now;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_moved_data_version_is_a_change() {
        let mut seen = 4;
        assert!(!changed(&mut seen, 4));
        assert!(changed(&mut seen, 5));
        assert_eq!(seen, 5);
        assert!(!changed(&mut seen, 5));
    }

    #[test]
    fn data_version_moves_for_another_connection_and_not_for_our_own_commits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.db");
        let ours = thegn_core::db::Db::open_at(&path).unwrap();
        let other = thegn_core::db::Db::open_at(&path).unwrap();
        use thegn_core::store::WorktreeAuxStore;
        let before = ours.data_version().unwrap();
        // Our own commit is invisible to our own version.
        ours.upsert_share("/wt/a", 3000, 1, "bore", None, "up")
            .unwrap();
        assert_eq!(ours.data_version().unwrap(), before);
        // Another connection's commit moves it.
        other
            .upsert_share("/wt/b", 3001, 1, "bore", None, "up")
            .unwrap();
        assert_ne!(ours.data_version().unwrap(), before);
    }
}
