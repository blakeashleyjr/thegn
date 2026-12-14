//! Last-known `status` / `diff HEAD` / `stash list` reads for the watched
//! worktree, reused while its change print (see `crate::diff_watch`) has not
//! moved (THE-718).
//!
//! Before this, every 5 s model tick re-ran those three reads per hydration
//! (36 forks/min on an idle one-repo session) for an answer that only changes
//! when something under the worktree or its git dir changes. A snapshot is
//! stored only when a live watcher vouched for the path and the status/diff
//! reads succeeded; stash count can be unknown after a stash read failure. It
//! is returned only for the exact print it was taken at. A path
//! without a live watcher (background/warming worktrees, remote locs, failed or
//! incomplete registration) never gets a print, so it never touches the cache
//! and behaves exactly as before.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use thegn_core::semantic::EntitySummary;
use thegn_svc::git::{DiffEntry, FileStatus};

use crate::diff_watch::WatchPrint;

/// What a snapshot is valid for: the watcher's print for the repo AND a hash of
/// the global layer the watcher cannot see (system/global config, global
/// excludes file; see `git_memo::global_git_print`).
pub(crate) type PanelKey = (WatchPrint, u64);

/// The three reads a snapshot stands in for.
#[derive(Clone, Debug, Default)]
pub(crate) struct GitReads {
    pub(crate) diff_entries: Vec<DiffEntry>,
    pub(crate) entities: Option<EntitySummary>,
    pub(crate) status: Vec<FileStatus>,
    pub(crate) stash_count: Option<usize>,
}

/// Snapshots are only ever stored for watched paths (one active worktree, a few
/// across rapid switching); the bound just keeps a pathological session honest.
const CAP: usize = 8;
/// Maximum retained per-worktree Git rows in one snapshot.
const MAX_DIFF_ROWS: usize = 2_000;
const MAX_STATUS_ROWS: usize = 2_000;

/// One stored snapshot plus its last-use stamp, so a full cache evicts the
/// least-recently used worktree rather than whichever key `HashMap` order yields
/// first (which could be the active worktree's snapshot).
struct Entry {
    key: PanelKey,
    reads: GitReads,
    used: u64,
}

#[derive(Default)]
struct Cache {
    map: HashMap<PathBuf, Entry>,
    /// Monotonic use counter; only advanced under the mutex.
    clock: u64,
}

impl Cache {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: std::sync::OnceLock<Mutex<Cache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

/// The stored reads for `path` iff they were taken at exactly `key`. A hit
/// counts as a use for eviction order.
pub(crate) fn get(path: &Path, key: PanelKey) -> Option<GitReads> {
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    get_from_cache(&mut c, path, key)
}

fn get_from_cache(c: &mut Cache, path: &Path, key: PanelKey) -> Option<GitReads> {
    let now = c.tick();
    let entry = c.map.get_mut(path).filter(|e| e.key == key)?;
    entry.used = now;
    Some(entry.reads.clone())
}

/// Store `reads`, taken at `key` (read BEFORE the reads ran).
pub(crate) fn put(path: &Path, key: PanelKey, reads: GitReads) {
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    put_in_cache(&mut c, path, key, reads);
}

fn put_in_cache(c: &mut Cache, path: &Path, key: PanelKey, mut reads: GitReads) {
    reads.diff_entries.truncate(MAX_DIFF_ROWS);
    reads.status.truncate(MAX_STATUS_ROWS);
    if c.map.len() >= CAP
        && !c.map.contains_key(path)
        && let Some(oldest) = c
            .map
            .iter()
            .min_by_key(|(_, e)| e.used)
            .map(|(p, _)| p.clone())
    {
        c.map.remove(&oldest);
    }
    let used = c.tick();
    c.map.insert(path.to_path_buf(), Entry { key, reads, used });
}

/// Drop snapshots for worktrees no longer present in the registry.
pub(crate) fn retain_registered_worktrees(keep: &HashSet<String>) {
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .map
        .retain(|path, _| keep.contains(path.to_string_lossy().as_ref()));
}

/// Evict a snapshot at the worktree's close transition.
pub(crate) fn remove_worktree(path: &Path) {
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .map
        .remove(path);
}

#[cfg(test)]
mod tests {
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    use super::*;

    fn reads(n: usize) -> GitReads {
        GitReads {
            stash_count: Some(n),
            ..Default::default()
        }
    }

    #[test]
    fn a_snapshot_is_returned_only_for_the_exact_print() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let p = Path::new("/tmp/tg-panel-git-cache/a");
        let print = (WatchPrint::for_test(1, 1), 7);
        assert!(get(p, print).is_none());
        put(p, print, reads(3));
        assert_eq!(get(p, print).map(|r| r.stash_count), Some(Some(3)));
        assert!(
            get(p, (WatchPrint::for_test(2, 1), 7)).is_none(),
            "generation moved"
        );
        assert!(
            get(p, (WatchPrint::for_test(1, 2), 7)).is_none(),
            "in-app write"
        );
        assert!(
            get(p, (WatchPrint::for_test(1, 1), 8)).is_none(),
            "the global layer (config / excludes) changed"
        );
        assert!(get(Path::new("/tmp/tg-panel-git-cache/b"), print).is_none());
        put(p, (WatchPrint::for_test(2, 1), 7), reads(4));
        assert!(get(p, print).is_none(), "overwritten by the newer print");
    }

    #[test]
    fn the_cache_is_bounded() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        for i in 0..(CAP + 3) {
            put(
                Path::new(&format!("/tmp/tg-panel-git-cache/bound{i}")),
                (WatchPrint::for_test(9, 9), 0),
                reads(i),
            );
        }
        let n = cache().lock().unwrap().map.len();
        assert!(n <= CAP, "{n} entries");
    }

    #[test]
    fn registry_cleanup_evicts_closed_worktree_snapshots() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let kept = Path::new("/tmp/tg-panel-git-cache/registered");
        let closed = Path::new("/tmp/tg-panel-git-cache/closed");
        let key = (WatchPrint::for_test(1, 1), 0);
        put(kept, key, reads(1));
        put(closed, key, reads(2));

        retain_registered_worktrees(&HashSet::from([kept.to_string_lossy().into_owned()]));

        assert!(get(kept, key).is_some());
        assert!(get(closed, key).is_none());
    }

    /// Regression: at capacity the victim was `keys().next()` (arbitrary
    /// `HashMap` order), so the active worktree's snapshot could be dropped
    /// while stale ones survived. Eviction must take the least-recently used.
    #[test]
    fn a_full_cache_evicts_the_least_recently_used_snapshot() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut cache = Cache::default();
        let key = (WatchPrint::for_test(3, 3), 0);
        let path = |i: usize| PathBuf::from(format!("/tmp/tg-panel-git-cache/lru{i}"));
        for i in 0..CAP {
            put_in_cache(&mut cache, &path(i), key, reads(i));
        }
        // Touch the actual first key just before each overflow, independent of
        // HashMap iteration order; the oldest untouched entry must be evicted.
        for extra in 0..4 {
            let next = CAP + extra;
            let active = cache
                .map
                .keys()
                .next()
                .cloned()
                .expect("full cache has a first key");
            let victim = cache
                .map
                .iter()
                .filter(|(candidate, _)| candidate.as_path() != active.as_path())
                .min_by_key(|(_, entry)| entry.used)
                .map(|(candidate, _)| candidate.clone())
                .expect("full cache has an untouched key");
            assert!(get_from_cache(&mut cache, &active, key).is_some());
            put_in_cache(&mut cache, &path(next), key, reads(next));
            assert!(
                cache.map.contains_key(&active),
                "the touched key was evicted"
            );
            assert!(
                !cache.map.contains_key(&victim),
                "{victim:?} was the least-recently used"
            );
        }
    }
}
