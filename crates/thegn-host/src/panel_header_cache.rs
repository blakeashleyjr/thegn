//! Last-known-good cache for the diff/PR panel's git header.
//!
//! The header zone (branch, upstream divergence, merge-in-progress banner) is
//! rebuilt from live git reads on every hydration. Those reads can fail
//! transiently — a `.git` mutation racing the scan, or (the failure mode this
//! guards) file-descriptor exhaustion in a long multi-workspace session, which
//! makes every `gix::discover` + CLI fallback fail at once. Without a fallback
//! the header collapses to `branch = "—"` with no divergence and no banner — the
//! "git status glitches to -" symptom.
//!
//! This mirrors the sidebar-glyph pattern (`crate::hydrate::glyph_cache` +
//! `crate::hydrate::merge_glyph_scan`): keep the last successful value per
//! worktree path and, when a read errors, reuse it instead of a placeholder.
//! Only successful reads overwrite the cache, so a worktree whose git reads are
//! failing freezes at its last real header until they recover.
//! The status, log, and merge-incoming lists use a parallel per-worktree cache.
//! Failed list reads retain their last successful rows and expose unavailable flags.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};

use thegn_svc::git::{FileStatus, LogRow, MergeInfo};

/// Each process-global panel cache keeps at most this many worktree entries.
const CACHE_CAPACITY: usize = 64;
/// Bound retained row count inside one worktree entry as well as key count.
const MAX_STATUS_ROWS: usize = 2_000;
const MAX_LOG_ROWS: usize = 500;
const MAX_INCOMING_ROWS: usize = 2_000;

/// One worktree's last-known-good header fields.
#[derive(Clone, Default)]
struct HeaderRow {
    branch: String,
    ahead_behind: Option<(usize, usize)>,
    /// An ahead/behind read has succeeded at least once (even to "no upstream").
    ahead_behind_known: bool,
    merge: Option<MergeInfo>,
}

/// Result of [`merge_header`]: the adopted fields plus the upstream read state.
pub(crate) struct HeaderMerge {
    pub branch: String,
    pub ahead_behind: Option<(usize, usize)>,
    pub upstream: crate::panel::UpstreamRead,
    pub merge: Option<MergeInfo>,
}

/// Process-global last-known-good header cache, keyed by worktree path. Mirrors
/// `crate::hydrate::glyph_cache`'s global-state shape so it needs no threading
/// through hydration's call sites; the `Mutex` covers overlapping hydrations.
struct LruMap<V> {
    entries: HashMap<String, V>,
    lru: VecDeque<String>,
}

impl<V> Default for LruMap<V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            lru: VecDeque::new(),
        }
    }
}

impl<V> LruMap<V> {
    #[cfg(test)]
    fn clear(&mut self) {
        self.entries.clear();
        self.lru.clear();
    }

    fn touch(&mut self, path: &str) {
        self.lru.retain(|entry| entry != path);
        self.lru.push_back(path.to_string());
    }

    fn evict_for(&mut self, path: &str) {
        if !self.entries.contains_key(path)
            && self.entries.len() >= CACHE_CAPACITY
            && let Some(oldest) = self.lru.pop_front()
        {
            self.entries.remove(&oldest);
        }
    }

    fn retain(&mut self, keep: impl FnMut(&String, &mut V) -> bool) {
        self.entries.retain(keep);
        let retained: HashSet<_> = self.entries.keys().cloned().collect();
        self.lru.retain(|path| retained.contains(path));
    }

    fn remove(&mut self, path: &str) {
        self.entries.remove(path);
        self.lru.retain(|entry| entry != path);
    }
}

fn cache() -> &'static Mutex<LruMap<HeaderRow>> {
    static CACHE: OnceLock<Mutex<LruMap<HeaderRow>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LruMap::default()))
}

#[derive(Clone, Default)]
struct ListRow {
    status: Vec<FileStatus>,
    /// Full conflict count of the last successful status read, kept apart
    /// from the bounded `status` rows so a failed re-read cannot shrink it.
    conflicts: usize,
    log: Vec<LogRow>,
    incoming: std::collections::HashSet<String>,
}

fn list_cache() -> &'static Mutex<LruMap<ListRow>> {
    static CACHE: OnceLock<Mutex<LruMap<ListRow>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LruMap::default()))
}

/// Discard cached panel state for worktrees removed from the registry.
pub(crate) fn retain_registered_worktrees(keep: &HashSet<String>) {
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|path, _| keep.contains(path));
    list_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|path, _| keep.contains(path));
}

/// Evict the last-known panel values synchronously when a worktree closes.
pub(crate) fn remove_worktree(path: &str) {
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(path);
    list_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(path);
}

pub(crate) struct MergedLists {
    pub status: Vec<FileStatus>,
    pub status_unavailable: bool,
    /// Conflicts in the live status read, or the last-known full count when
    /// that read failed (never derived from the bounded retained rows).
    pub conflicts: usize,
    pub log: Vec<LogRow>,
    pub log_unavailable: bool,
    pub incoming: std::collections::HashSet<String>,
    pub incoming_unavailable: bool,
}

/// Adopt successful list reads and retain each prior list independently on error.
/// A log read omitted for this pass is deliberately empty and leaves its cache alone.
pub(crate) fn merge_lists(
    path: &str,
    status: Result<Vec<FileStatus>, ()>,
    log: Option<Result<Vec<LogRow>, ()>>,
    incoming: Result<std::collections::HashSet<String>, ()>,
) -> MergedLists {
    let mut map = list_cache().lock().unwrap_or_else(|e| e.into_inner());
    let prior = map.entries.get(path).cloned().unwrap_or_default();
    if map.entries.contains_key(path) {
        map.touch(path);
    }
    let any_success =
        status.is_ok() || log.as_ref().is_some_and(|result| result.is_ok()) || incoming.is_ok();
    let log_requested = log.is_some();
    let (status, status_unavailable, conflicts) = match status {
        Ok(value) => {
            let count = thegn_svc::git::conflict_count(&value);
            (value, false, count)
        }
        Err(()) => (prior.status.clone(), true, prior.conflicts),
    };
    let (log, log_unavailable) = match log {
        Some(Ok(value)) => (value, false),
        Some(Err(())) => (prior.log.clone(), true),
        None => (Vec::new(), false),
    };
    let (incoming, incoming_unavailable) = match incoming {
        Ok(value) => (value, false),
        Err(()) => (prior.incoming.clone(), true),
    };
    if any_success {
        map.evict_for(path);
    }
    if any_success {
        // The row bounds apply to the RETAINED copy only: a successful live
        // read is returned whole, so a large worktree's change list, conflict
        // count and incoming tags are never silently cut.
        {
            let row = map.entries.entry(path.to_string()).or_default();
            if !status_unavailable {
                row.status = status.iter().take(MAX_STATUS_ROWS).cloned().collect();
                row.conflicts = conflicts;
            }
            if log_requested && !log_unavailable {
                row.log = log.iter().take(MAX_LOG_ROWS).cloned().collect();
            }
            if !incoming_unavailable {
                row.incoming = incoming.iter().take(MAX_INCOMING_ROWS).cloned().collect();
            }
        }
        map.touch(path);
    }
    MergedLists {
        status,
        status_unavailable,
        conflicts,
        log,
        log_unavailable,
        incoming,
        incoming_unavailable,
    }
}

/// Merge freshly-read header fields against the last-known-good row for `path`.
///
/// Each field's input is `Ok(v)` when the live read succeeded (adopt `v` and
/// refresh the cache) or `Err(())` when it failed (reuse the prior cached
/// value). A genuine `Ok(None)` — e.g. no upstream configured, or no merge in
/// progress — is a real "absent" state and clears the field, distinct from a
/// failed read. The first-ever failure with no prior falls back to `"—"` /
/// `None`, matching the old behavior. Modelled with `()` as the error so the
/// helper stays free of the git backend's error type, exactly like
/// `crate::hydrate::merge_glyph_scan`.
pub(crate) fn merge_header(
    path: &str,
    branch: Result<String, ()>,
    ahead_behind: Result<Option<(usize, usize)>, ()>,
    merge: Result<Option<MergeInfo>, ()>,
) -> HeaderMerge {
    use crate::panel::UpstreamRead;
    let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
    let prior = map.entries.get(path).cloned().unwrap_or_default();
    if map.entries.contains_key(path) {
        map.touch(path);
    }
    let any_success = branch.is_ok() || ahead_behind.is_ok() || merge.is_ok();

    let branch = match branch {
        Ok(b) => b,
        Err(()) if !prior.branch.is_empty() => prior.branch.clone(),
        Err(()) => "—".to_string(),
    };
    let (ahead_behind, upstream, known) = match ahead_behind {
        Ok(v) => (v, UpstreamRead::Fresh, true),
        Err(()) if prior.ahead_behind_known => (prior.ahead_behind, UpstreamRead::Stale, true),
        Err(()) => (None, UpstreamRead::Unavailable, false),
    };
    let merge = match merge {
        Ok(v) => v,
        Err(()) => prior.merge.clone(),
    };

    if any_success {
        map.evict_for(path);
    }
    if any_success {
        map.entries.insert(
            path.to_string(),
            HeaderRow {
                branch: branch.clone(),
                ahead_behind,
                ahead_behind_known: known,
                merge: merge.clone(),
            },
        );
        map.touch(path);
    }
    HeaderMerge {
        branch,
        ahead_behind,
        upstream,
        merge,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn isolated_caches() -> std::sync::MutexGuard<'static, ()> {
        static TEST_LOCK: Mutex<()> = Mutex::new(());
        let guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        cache().lock().unwrap_or_else(|e| e.into_inner()).clear();
        list_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        guard
    }
    use thegn_svc::git::MergeKind;

    fn merging(onto: &str) -> MergeInfo {
        MergeInfo {
            kind: MergeKind::Merge,
            onto: onto.to_string(),
        }
    }

    #[test]
    fn successful_read_is_adopted_and_cached() {
        let _guard = isolated_caches();
        let p = "/wt/adopt";
        let HeaderMerge {
            branch: b,
            ahead_behind: ab,
            merge: m,
            ..
        } = merge_header(
            p,
            Ok("feature".into()),
            Ok(Some((2, 1))),
            Ok(Some(merging("main"))),
        );
        assert_eq!(b, "feature");
        assert_eq!(ab, Some((2, 1)));
        assert_eq!(m.map(|m| m.onto), Some("main".to_string()));
    }

    #[test]
    fn transient_failure_reuses_last_known_good() {
        let _guard = isolated_caches();
        let p = "/wt/retain";
        // Prime the cache with a good read.
        merge_header(p, Ok("main".into()), Ok(Some((0, 3))), Ok(None));
        // A failing tick must not blank the header — it reuses the prior values.
        let HeaderMerge {
            branch: b,
            ahead_behind: ab,
            merge: m,
            ..
        } = merge_header(p, Err(()), Err(()), Err(()));
        assert_eq!(b, "main", "branch must not collapse to em-dash");
        assert_eq!(ab, Some((0, 3)));
        assert!(m.is_none());
    }

    #[test]
    fn invalidated_panel_header_uses_the_new_header() {
        let _guard = isolated_caches();
        let path = "/wt/panel-header-invalidation";
        merge_header(path, Ok("old-branch".into()), Ok(None), Ok(None));
        remove_worktree(path);

        let cold = merge_header(path, Err(()), Err(()), Err(()));
        assert_eq!(
            cold.branch, "—",
            "an invalidated entry must not survive a failed read"
        );

        merge_header(path, Ok("new-branch".into()), Ok(None), Ok(None));
        let header = merge_header(path, Err(()), Err(()), Err(()));

        assert_eq!(header.branch, "new-branch");
    }

    #[test]
    fn first_failure_with_no_prior_falls_back_to_dash() {
        let _guard = isolated_caches();
        let HeaderMerge {
            branch: b,
            ahead_behind: ab,
            merge: m,
            ..
        } = merge_header("/wt/cold", Err(()), Err(()), Err(()));
        assert_eq!(b, "—");
        assert_eq!(ab, None);
        assert!(m.is_none());
    }

    #[test]
    fn ok_none_is_a_real_absent_state_not_a_failure() {
        let _guard = isolated_caches();
        let p = "/wt/clear";
        // Establish divergence + a live merge.
        merge_header(p, Ok("x".into()), Ok(Some((1, 1))), Ok(Some(merging("y"))));
        // A later *successful* read with no upstream / no merge clears them —
        // this is real, distinct from a failed read reusing the prior.
        let HeaderMerge {
            ahead_behind: ab,
            merge: m,
            ..
        } = merge_header(p, Ok("x".into()), Ok(None), Ok(None));
        assert_eq!(ab, None);
        assert!(m.is_none());
    }

    #[test]
    fn per_field_independence_mixes_fresh_and_prior() {
        let _guard = isolated_caches();
        let p = "/wt/mixed";
        merge_header(p, Ok("main".into()), Ok(Some((5, 0))), Ok(None));
        // Branch reads fine, but divergence read fails: keep the prior arrows,
        // adopt the fresh branch.
        let HeaderMerge {
            branch: b,
            ahead_behind: ab,
            ..
        } = merge_header(p, Ok("main".into()), Err(()), Ok(None));
        assert_eq!(b, "main");
        assert_eq!(ab, Some((5, 0)));
    }

    #[test]
    fn upstream_state_fresh_stale_unavailable() {
        let _guard = isolated_caches();
        use crate::panel::UpstreamRead;
        let p = "/wt/upstream-states";
        let cold = merge_header(p, Ok("m".into()), Err(()), Ok(None));
        assert_eq!(cold.upstream, UpstreamRead::Unavailable);
        assert_eq!(cold.ahead_behind, None);
        let fresh = merge_header(p, Ok("m".into()), Ok(Some((1, 2))), Ok(None));
        assert_eq!(fresh.upstream, UpstreamRead::Fresh);
        let stale = merge_header(p, Ok("m".into()), Err(()), Ok(None));
        assert_eq!(stale.upstream, UpstreamRead::Stale);
        assert_eq!(stale.ahead_behind, Some((1, 2)));
    }

    #[test]
    fn err_after_ok_none_is_stale_not_unavailable() {
        let _guard = isolated_caches();
        use crate::panel::UpstreamRead;
        let p = "/wt/upstream-known-none";
        merge_header(p, Ok("m".into()), Ok(None), Ok(None));
        let r = merge_header(p, Ok("m".into()), Err(()), Ok(None));
        assert_eq!(r.upstream, UpstreamRead::Stale);
        assert_eq!(r.ahead_behind, None);
    }

    fn status(path: &str) -> FileStatus {
        FileStatus {
            path: path.to_string(),
            staged: ' ',
            unstaged: 'M',
        }
    }

    fn log_row(subject: &str) -> LogRow {
        LogRow {
            graph: "* ".to_string(),
            sha: "abc1234".to_string(),
            subject: subject.to_string(),
            refs: String::new(),
        }
    }

    #[test]
    fn lists_status_failure_keeps_last_known_rows() {
        let _guard = isolated_caches();
        let p = "lists_status_failure_keeps_last_known_rows";
        let first = merge_lists(
            p,
            Ok(vec![status("src/a.rs"), status("src/b.rs")]),
            None,
            Ok(Default::default()),
        );
        assert!(!first.status_unavailable);

        let failed = merge_lists(p, Err(()), None, Ok(Default::default()));
        assert_eq!(
            failed
                .status
                .iter()
                .map(|row| row.path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/a.rs", "src/b.rs"]
        );
        assert!(failed.status_unavailable);

        let clean = merge_lists(p, Ok(Vec::new()), None, Ok(Default::default()));
        assert!(clean.status.is_empty());
        assert!(!clean.status_unavailable);
    }

    #[test]
    fn lists_first_failure_is_empty_and_flagged() {
        let _guard = isolated_caches();
        let failed = merge_lists(
            "lists_first_failure_is_empty_and_flagged",
            Err(()),
            None,
            Err(()),
        );
        assert!(failed.status.is_empty());
        assert!(failed.status_unavailable);
        assert!(failed.incoming.is_empty());
        assert!(failed.incoming_unavailable);
    }

    #[test]
    fn lists_log_not_requested_keeps_cache_untouched() {
        let _guard = isolated_caches();
        let p = "lists_log_not_requested_keeps_cache_untouched";
        let first = merge_lists(
            p,
            Ok(Vec::new()),
            Some(Ok(vec![log_row("known")])),
            Ok(Default::default()),
        );
        assert_eq!(first.log.len(), 1);

        let skipped = merge_lists(p, Ok(Vec::new()), None, Ok(Default::default()));
        assert!(skipped.log.is_empty());
        assert!(!skipped.log_unavailable);

        let failed = merge_lists(p, Ok(Vec::new()), Some(Err(())), Ok(Default::default()));
        assert_eq!(failed.log, vec![log_row("known")]);
        assert!(failed.log_unavailable);
    }

    #[test]
    fn lists_incoming_failure_reuses_prior() {
        let _guard = isolated_caches();
        let p = "lists_incoming_failure_reuses_prior";
        let mut incoming = std::collections::HashSet::new();
        incoming.insert("src/incoming.rs".to_string());
        let first = merge_lists(p, Ok(Vec::new()), None, Ok(incoming));
        assert!(!first.incoming_unavailable);

        let failed = merge_lists(p, Ok(Vec::new()), None, Err(()));
        assert!(failed.incoming.contains("src/incoming.rs"));
        assert!(failed.incoming_unavailable);
    }

    #[test]
    fn successful_large_list_reads_are_returned_whole_and_retained_bounded() {
        let _guard = isolated_caches();
        let p = "successful_large_list_reads_are_returned_whole_and_retained_bounded";
        let rows: Vec<FileStatus> = (0..MAX_STATUS_ROWS + 5)
            .map(|index| status(&format!("src/f{index}.rs")))
            .collect();
        let incoming: HashSet<String> = (0..MAX_INCOMING_ROWS + 5)
            .map(|index| format!("src/in{index}.rs"))
            .collect();
        let merged = merge_lists(p, Ok(rows.clone()), None, Ok(incoming.clone()));
        assert_eq!(merged.status.len(), rows.len(), "live status rows were cut");
        assert_eq!(merged.incoming, incoming, "live incoming tags were cut");

        let map = list_cache().lock().unwrap_or_else(|e| e.into_inner());
        let retained = &map.entries[p];
        assert_eq!(retained.status.len(), MAX_STATUS_ROWS);
        assert_eq!(retained.incoming.len(), MAX_INCOMING_ROWS);
    }

    #[test]
    fn failed_status_read_keeps_the_full_last_known_conflict_count() {
        let _guard = isolated_caches();
        let p = "failed_status_read_keeps_the_full_last_known_conflict_count";
        let mut rows: Vec<FileStatus> = (0..MAX_STATUS_ROWS)
            .map(|index| status(&format!("src/f{index}.rs")))
            .collect();
        rows.extend((0..5).map(|index| FileStatus {
            path: format!("src/conflict{index}.rs"),
            staged: 'U',
            unstaged: 'U',
        }));
        let live = merge_lists(p, Ok(rows), None, Ok(Default::default()));
        assert_eq!(live.conflicts, 5);

        let failed = merge_lists(p, Err(()), None, Ok(Default::default()));
        assert!(failed.status_unavailable);
        assert!(failed.status.len() <= MAX_STATUS_ROWS, "row bound kept");
        assert_eq!(
            failed.conflicts, 5,
            "failed read must not report resolved conflicts"
        );
    }

    #[test]
    fn panel_caches_are_bounded_and_registry_cleanup_evicts_removed_worktrees() {
        let _guard = isolated_caches();
        for index in 0..(CACHE_CAPACITY + 1) {
            let path = format!("/panel-cache-bound/{index}");
            merge_header(&path, Ok("main".into()), Ok(None), Ok(None));
            merge_lists(&path, Ok(Vec::new()), None, Ok(Default::default()));
        }
        assert!(cache().lock().unwrap().entries.len() <= CACHE_CAPACITY);
        assert!(list_cache().lock().unwrap().entries.len() <= CACHE_CAPACITY);
    }

    #[test]
    fn panel_caches_evict_the_least_recently_used_worktree() {
        fn evicts_lru(cache: &mut LruMap<usize>, prefix: &str) {
            for index in 0..CACHE_CAPACITY {
                let path = format!("{prefix}/{index}");
                cache.entries.insert(path.clone(), index);
                cache.touch(&path);
            }
            let hash_selected = cache.entries.keys().next().cloned().unwrap();
            cache.touch(&hash_selected);
            let oldest = cache.lru.front().cloned().unwrap();
            cache.evict_for(&format!("{prefix}/new"));
            cache
                .entries
                .insert(format!("{prefix}/new"), CACHE_CAPACITY);
            cache.touch(&format!("{prefix}/new"));

            assert!(cache.entries.contains_key(&hash_selected));
            assert!(!cache.entries.contains_key(&oldest));
        }

        // Fresh instances keep this regression independent of other tests and
        // production callers that share the process-global caches.
        evicts_lru(&mut LruMap::default(), "/header-lru");
        evicts_lru(&mut LruMap::default(), "/list-lru");
    }

    #[test]
    fn registry_cleanup_keeps_and_removes_entries_below_capacity() {
        let _guard = isolated_caches();
        cache().lock().unwrap().clear();
        list_cache().lock().unwrap().clear();
        merge_header(
            "/panel-registry/kept",
            Ok("main".into()),
            Ok(None),
            Ok(None),
        );
        merge_lists(
            "/panel-registry/kept",
            Ok(Vec::new()),
            None,
            Ok(Default::default()),
        );
        merge_header(
            "/panel-registry/closed",
            Ok("topic".into()),
            Ok(None),
            Ok(None),
        );
        merge_lists(
            "/panel-registry/closed",
            Ok(Vec::new()),
            None,
            Ok(Default::default()),
        );

        retain_registered_worktrees(&HashSet::from(["/panel-registry/kept".to_string()]));

        assert!(
            cache()
                .lock()
                .unwrap()
                .entries
                .contains_key("/panel-registry/kept")
        );
        assert!(
            !cache()
                .lock()
                .unwrap()
                .entries
                .contains_key("/panel-registry/closed")
        );
        assert!(
            list_cache()
                .lock()
                .unwrap()
                .entries
                .contains_key("/panel-registry/kept")
        );
        assert!(
            !list_cache()
                .lock()
                .unwrap()
                .entries
                .contains_key("/panel-registry/closed")
        );
    }

    #[test]
    fn failed_new_path_at_capacity_does_not_evict_last_known_header() {
        let _guard = isolated_caches();
        cache().lock().unwrap().clear();
        for index in 0..CACHE_CAPACITY {
            let path = format!("/panel-overflow/{index}");
            merge_header(&path, Ok(format!("branch-{index}")), Ok(None), Ok(None));
        }
        let kept = cache()
            .lock()
            .unwrap()
            .entries
            .keys()
            .next()
            .cloned()
            .unwrap();
        let stale = merge_header(&kept, Err(()), Err(()), Err(()));
        assert_eq!(stale.branch, cache().lock().unwrap().entries[&kept].branch);
        let before = cache().lock().unwrap().entries.len();
        merge_header("/panel-overflow/failed", Err(()), Err(()), Err(()));
        assert_eq!(cache().lock().unwrap().entries.len(), before);
    }
}
