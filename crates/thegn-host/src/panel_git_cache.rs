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

use std::collections::{HashMap, HashSet, VecDeque};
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
/// Maximum per-worktree Git rows a snapshot may hold; larger reads are not
/// cached at all.
const MAX_DIFF_ROWS: usize = 2_000;
const MAX_STATUS_ROWS: usize = 2_000;

#[derive(Default)]
struct CacheState {
    entries: HashMap<PathBuf, (PanelKey, GitReads)>,
    lru: VecDeque<PathBuf>,
}

impl CacheState {
    fn get(&mut self, path: &Path, key: PanelKey) -> Option<GitReads> {
        let result = self
            .entries
            .get(path)
            .filter(|(cached_key, _)| *cached_key == key)
            .map(|(_, reads)| reads.clone());
        if result.is_some() {
            self.touch(path);
        }
        result
    }

    fn put(&mut self, path: &Path, key: PanelKey, reads: GitReads) {
        // A reused snapshot must be identical to the reads it stands in for:
        // an oversized answer is not stored (truncating it would make every
        // cache hit drop rows a fresh read shows). Any older snapshot for the
        // path is dropped too, so it cannot outlive the newer reads.
        if reads.diff_entries.len() > MAX_DIFF_ROWS || reads.status.len() > MAX_STATUS_ROWS {
            self.entries.remove(path);
            self.lru.retain(|entry| entry != path);
            return;
        }
        if self.entries.len() >= CAP
            && !self.entries.contains_key(path)
            && let Some(oldest) = self.lru.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(path.to_path_buf(), (key, reads));
        self.touch(path);
    }

    fn touch(&mut self, path: &Path) {
        self.lru.retain(|entry| entry != path);
        self.lru.push_back(path.to_path_buf());
    }
}

fn cache() -> &'static Mutex<CacheState> {
    static CACHE: std::sync::OnceLock<Mutex<CacheState>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(CacheState::default()))
}

/// The stored reads for `path` iff they were taken at exactly `key`.
pub(crate) fn get(path: &Path, key: PanelKey) -> Option<GitReads> {
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path, key)
}

/// Store `reads`, taken at `key` (read BEFORE the reads ran).
pub(crate) fn put(path: &Path, key: PanelKey, reads: GitReads) {
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(path, key, reads);
}

/// Drop snapshots for worktrees no longer present in the registry.
pub(crate) fn retain_registered_worktrees(keep: &HashSet<String>) {
    let mut cache = cache().lock().unwrap_or_else(|e| e.into_inner());
    cache
        .entries
        .retain(|path, _| keep.contains(path.to_string_lossy().as_ref()));
    let registered: HashSet<_> = cache.entries.keys().cloned().collect();
    cache.lru.retain(|path| registered.contains(path));
}

/// Evict a snapshot at the worktree's close transition.
pub(crate) fn remove_worktree(path: &Path) {
    let mut cache = cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.entries.remove(path);
    cache.lru.retain(|entry| entry != path);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn isolated_cache() -> std::sync::MutexGuard<'static, ()> {
        static TEST_LOCK: Mutex<()> = Mutex::new(());
        let guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cache = cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.entries.clear();
        cache.lru.clear();
        guard
    }

    fn reads(n: usize) -> GitReads {
        GitReads {
            stash_count: Some(n),
            ..Default::default()
        }
    }

    #[test]
    fn a_snapshot_is_returned_only_for_the_exact_print() {
        let _guard = isolated_cache();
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
        let _guard = isolated_cache();
        for i in 0..(CAP + 3) {
            put(
                Path::new(&format!("/tmp/tg-panel-git-cache/bound{i}")),
                (WatchPrint::for_test(9, 9), 0),
                reads(i),
            );
        }
        let n = cache().lock().unwrap().entries.len();
        assert!(n <= CAP, "{n} entries");
    }

    #[test]
    fn cache_evicts_the_least_recently_used_snapshot() {
        let mut cache = CacheState::default();
        let key = (WatchPrint::for_test(9, 9), 0);
        let paths: Vec<_> = (0..CAP)
            .map(|index| PathBuf::from(format!("/tmp/tg-panel-git-cache/lru{index}")))
            .collect();
        for (index, path) in paths.iter().enumerate() {
            cache.put(path, key, reads(index));
        }
        let hash_selected = cache
            .entries
            .keys()
            .next()
            .cloned()
            .unwrap();
        assert!(cache.get(&hash_selected, key).is_some());
        let oldest = cache.lru.front().cloned().unwrap();
        let newest = PathBuf::from("/tmp/tg-panel-git-cache/lru-new");
        cache.put(&newest, key, reads(CAP));

        assert!(
            cache.get(&hash_selected, key).is_some(),
            "promoted entry was evicted"
        );
        assert!(
            cache.get(&oldest, key).is_none(),
            "least-recently used entry survived"
        );
    }

    #[test]
    fn an_oversized_snapshot_is_never_served_truncated() {
        let mut cache = CacheState::default();
        let path = Path::new("/tmp/tg-panel-git-cache/oversized");
        let old_key = (WatchPrint::for_test(1, 1), 0);
        let key = (WatchPrint::for_test(2, 1), 0);
        cache.put(path, old_key, reads(1));
        let big = GitReads {
            status: (0..MAX_STATUS_ROWS + 1)
                .map(|index| FileStatus {
                    path: format!("src/f{index}.rs"),
                    staged: ' ',
                    unstaged: 'M',
                })
                .collect(),
            ..Default::default()
        };
        cache.put(path, key, big);
        assert!(
            cache.get(path, key).is_none(),
            "a hit would drop rows the fresh read showed"
        );
        assert!(
            cache.get(path, old_key).is_none(),
            "stale snapshot survived"
        );
        assert!(cache.lru.is_empty());
    }

    #[test]
    fn registry_cleanup_evicts_closed_worktree_snapshots() {
        let _guard = isolated_cache();
        let kept = Path::new("/tmp/tg-panel-git-cache/registered");
        let closed = Path::new("/tmp/tg-panel-git-cache/closed");
        let key = (WatchPrint::for_test(1, 1), 0);
        put(kept, key, reads(1));
        put(closed, key, reads(2));

        retain_registered_worktrees(&HashSet::from([kept.to_string_lossy().into_owned()]));

        assert!(get(kept, key).is_some());
        assert!(get(closed, key).is_none());
    }
}
