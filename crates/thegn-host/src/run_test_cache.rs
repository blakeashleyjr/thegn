//! Loop-local fencing and worker-side reads for per-worktree test cache state.

use crate::panel::{PanelUi, TestCache};
use termwiz::terminal::TerminalWaker;
use tokio::sync::mpsc::UnboundedSender;

/// What a worker-side test cache read delivered to the loop.
#[derive(Debug)]
pub(crate) enum TestCacheLoadResult {
    /// The read ran; `None` means the worktree has no (readable) cache.
    Loaded(Option<Box<TestCache>>),
    /// The best-effort DB queue dropped the read before it ran.
    Dropped,
}

pub(crate) type TestCacheLoadMessage = (String, u64, TestCacheLoadResult);

#[derive(Debug, Default)]
pub(crate) struct TestCacheLoad {
    seq: u64,
    pending: Option<(String, u64)>,
    loaded_for: Option<String>,
    dropped_for: Option<String>,
    live_update_for: Option<String>,
}

impl TestCacheLoad {
    pub(crate) fn begin_switch(&mut self, worktree: &str) -> u64 {
        if self
            .live_update_for
            .as_deref()
            .is_some_and(|live| live != worktree)
        {
            self.live_update_for = None;
        }
        if self
            .dropped_for
            .as_deref()
            .is_some_and(|dropped| dropped != worktree)
        {
            self.dropped_for = None;
        }
        self.seq = self.seq.wrapping_add(1);
        self.pending = Some((worktree.to_owned(), self.seq));
        self.loaded_for = None;
        self.seq
    }

    pub(crate) fn is_pending(&self, worktree: &str) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(pending_worktree, _)| pending_worktree == worktree)
    }

    pub(crate) fn accept(
        &mut self,
        worktree: &str,
        seq: u64,
        current_worktree: &str,
        ui: &mut PanelUi,
        result: TestCacheLoadResult,
    ) -> bool {
        let Some((pending_worktree, pending_seq)) = self.pending.as_ref() else {
            return false;
        };
        if current_worktree != worktree || pending_worktree != worktree || *pending_seq != seq {
            return false;
        }
        self.pending = None;
        match result {
            TestCacheLoadResult::Dropped => self.dropped_for = Some(worktree.to_owned()),
            TestCacheLoadResult::Loaded(cache) => {
                self.loaded_for = Some(worktree.to_owned());
                self.dropped_for = None;
                // Live discovery after a dropped read is newer than this
                // SQLite snapshot and must survive a later successful retry.
                if self.live_update_for.as_deref() != Some(worktree)
                    && let Some(cache) = cache
                {
                    ui.tests.apply_cache(*cache);
                }
            }
        }
        true
    }

    pub(crate) fn mark_live_update(&mut self, worktree: &str) {
        self.live_update_for = Some(worktree.to_owned());
    }

    /// Claim a cache read, optionally retrying a read previously dropped by the
    /// best-effort database queue. A previously applied cache is current enough.
    pub(crate) fn begin_sync(&mut self, worktree: &str, retry_dropped: bool) -> bool {
        if self.is_pending(worktree) {
            return false;
        }
        if self.dropped_for.as_deref() == Some(worktree) && !retry_dropped {
            return false;
        }
        if retry_dropped {
            self.dropped_for = None;
        }
        self.pending = None;
        self.loaded_for.as_deref() != Some(worktree)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutcomeDisposition {
    Apply,
    Defer,
    DropOtherWorktree,
    DropStaleGeneration,
}

impl OutcomeDisposition {
    pub(crate) fn clears_active_latch(self) -> bool {
        matches!(self, Self::Apply | Self::DropStaleGeneration)
    }
}

pub(crate) fn outcome_disposition(
    outcome_worktree: &str,
    outcome_generation: u64,
    active_worktree: &str,
    current_generation: u64,
    cache_pending: bool,
) -> OutcomeDisposition {
    if outcome_worktree != active_worktree {
        OutcomeDisposition::DropOtherWorktree
    } else if outcome_generation != current_generation {
        OutcomeDisposition::DropStaleGeneration
    } else if cache_pending {
        OutcomeDisposition::Defer
    } else {
        OutcomeDisposition::Apply
    }
}

pub(crate) fn spawn_test_cache_load(
    fence: &mut TestCacheLoad,
    worktree: &str,
    tx: &UnboundedSender<TestCacheLoadMessage>,
    waker: &TerminalWaker,
) {
    let seq = fence.begin_switch(worktree);
    let worktree = worktree.to_owned();
    let tx = tx.clone();
    let waker = waker.clone();
    let fallback_worktree = worktree.clone();
    let fallback_tx = tx.clone();
    let fallback_waker = waker.clone();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    crate::db_task::persist(move |db| {
        let cache = load_test_cache(db, &worktree);
        if let Err(error) = tx.send((
            worktree,
            seq,
            TestCacheLoadResult::Loaded(cache.map(Box::new)),
        )) {
            tracing::debug!(target: "thegn::db", %error, "test cache load receiver is gone");
        }
        if let Err(error) = waker.wake() {
            tracing::debug!(target: "thegn::db", %error, "test cache load wake failed");
        }
        if done_tx.send(()).is_err() {
            tracing::debug!(target: "thegn::db", "test cache load completion receiver is gone");
        }
    });
    tokio::spawn(async move {
        if done_rx.await.is_err() {
            if let Err(error) =
                fallback_tx.send((fallback_worktree, seq, TestCacheLoadResult::Dropped))
            {
                tracing::debug!(target: "thegn::db", %error, "test cache load receiver is gone");
            }
            if let Err(error) = fallback_waker.wake() {
                tracing::debug!(target: "thegn::db", %error, "test cache load wake failed");
            }
        }
    });
}

pub(crate) fn load_test_cache(db: &thegn_core::db::Db, worktree: &str) -> Option<TestCache> {
    use thegn_core::store::CacheStore as _;

    db.get_test_cache(worktree)
        .ok()
        .flatten()
        .and_then(|(json, _)| serde_json::from_str(&json).ok())
}
