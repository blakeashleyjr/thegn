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

use std::collections::HashMap;
use std::collections::HashSet;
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
    /// Last-use stamp from `tick`; the full cache evicts the smallest.
    used: u64,
}

/// Monotonic use counter shared by both caches. A full cache evicts the entry
/// with the oldest stamp — never an arbitrary `HashMap`-order key, which could
/// be the active worktree's last-known-good header.
fn tick() -> u64 {
    static CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    CLOCK.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// The key of the least-recently used entry, if any.
fn lru_key<V>(map: &HashMap<String, V>, used: impl Fn(&V) -> u64) -> Option<String> {
    map.iter()
        .min_by_key(|(_, v)| used(v))
        .map(|(k, _)| k.clone())
}

/// Result of `merge_header`: the adopted fields plus the upstream read state.
pub(crate) struct HeaderMerge {
    pub branch: String,
    pub ahead_behind: Option<(usize, usize)>,
    pub upstream: crate::panel::UpstreamRead,
    pub merge: Option<MergeInfo>,
}

/// Process-global last-known-good header cache, keyed by worktree path. Mirrors
/// `crate::hydrate::glyph_cache`'s global-state shape so it needs no threading
/// through hydration's call sites; the `Mutex` covers overlapping hydrations.
fn cache() -> &'static Mutex<HashMap<String, HeaderRow>> {
    static CACHE: OnceLock<Mutex<HashMap<String, HeaderRow>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Clone, Default)]
struct ListRow {
    status: Vec<FileStatus>,
    log: Vec<LogRow>,
    incoming: std::collections::HashSet<String>,
    /// Last-use stamp from `tick`; the full cache evicts the smallest.
    used: u64,
}

fn list_cache() -> &'static Mutex<HashMap<String, ListRow>> {
    static CACHE: OnceLock<Mutex<HashMap<String, ListRow>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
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
    merge_lists_in(&mut map, path, status, log, incoming)
}

fn merge_lists_in(
    map: &mut HashMap<String, ListRow>,
    path: &str,
    status: Result<Vec<FileStatus>, ()>,
    log: Option<Result<Vec<LogRow>, ()>>,
    incoming: Result<std::collections::HashSet<String>, ()>,
) -> MergedLists {
    let prior = map.get(path).cloned().unwrap_or_default();
    let any_success =
        status.is_ok() || log.as_ref().is_some_and(|result| result.is_ok()) || incoming.is_ok();
    let log_requested = log.is_some();
    let (mut status, status_unavailable) = match status {
        Ok(value) => (value, false),
        Err(()) => (prior.status.clone(), true),
    };
    let (mut log, log_unavailable) = match log {
        Some(Ok(value)) => (value, false),
        Some(Err(())) => (prior.log.clone(), true),
        None => (Vec::new(), false),
    };
    let (mut incoming, incoming_unavailable) = match incoming {
        Ok(value) => (value, false),
        Err(()) => (prior.incoming.clone(), true),
    };
    status.truncate(MAX_STATUS_ROWS);
    log.truncate(MAX_LOG_ROWS);
    if incoming.len() > MAX_INCOMING_ROWS {
        incoming = incoming.into_iter().take(MAX_INCOMING_ROWS).collect();
    }
    if !map.contains_key(path)
        && map.len() >= CACHE_CAPACITY
        && any_success
        && let Some(oldest) = lru_key(&map, |row| row.used)
    {
        map.remove(&oldest);
    }
    if let Some(row) = map.get_mut(path) {
        // A failed pass still served this entry's rows: it is in use.
        row.used = tick();
    }
    if any_success {
        let row = map.entry(path.to_string()).or_default();
        row.used = tick();
        if !status_unavailable {
            row.status.clone_from(&status);
        }
        if log_requested && !log_unavailable {
            row.log.clone_from(&log);
        }
        if !incoming_unavailable {
            row.incoming.clone_from(&incoming);
        }
    }
    MergedLists {
        status,
        status_unavailable,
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
    let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
    merge_header_in(&mut map, path, branch, ahead_behind, merge)
}

fn merge_header_in(
    map: &mut HashMap<String, HeaderRow>,
    path: &str,
    branch: Result<String, ()>,
    ahead_behind: Result<Option<(usize, usize)>, ()>,
    merge: Result<Option<MergeInfo>, ()>,
) -> HeaderMerge {
    use crate::panel::UpstreamRead;
    let prior = map.get(path).cloned().unwrap_or_default();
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

    if !map.contains_key(path)
        && map.len() >= CACHE_CAPACITY
        && any_success
        && let Some(oldest) = lru_key(&map, |row| row.used)
    {
        map.remove(&oldest);
    }
    if let Some(row) = map.get_mut(path) {
        // A failed read still served this entry's header: it is in use.
        row.used = tick();
    }
    if any_success {
        map.insert(
            path.to_string(),
            HeaderRow {
                branch: branch.clone(),
                ahead_behind,
                ahead_behind_known: known,
                merge: merge.clone(),
                used: tick(),
            },
        );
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
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    use super::*;
    use thegn_svc::git::MergeKind;

    fn merging(onto: &str) -> MergeInfo {
        MergeInfo {
            kind: MergeKind::Merge,
            onto: onto.to_string(),
        }
    }

    #[test]
    fn successful_read_is_adopted_and_cached() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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
    fn panel_caches_are_bounded_and_registry_cleanup_evicts_removed_worktrees() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        cache().lock().unwrap().clear();
        list_cache().lock().unwrap().clear();
        for index in 0..(CACHE_CAPACITY + 1) {
            let path = format!("/panel-cache-bound/{index}");
            merge_header(&path, Ok("main".into()), Ok(None), Ok(None));
            merge_lists(&path, Ok(Vec::new()), None, Ok(Default::default()));
        }
        assert!(cache().lock().unwrap().len() <= CACHE_CAPACITY);
        assert!(list_cache().lock().unwrap().len() <= CACHE_CAPACITY);
    }

    #[test]
    fn registry_cleanup_keeps_and_removes_entries_below_capacity() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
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

        assert!(cache().lock().unwrap().contains_key("/panel-registry/kept"));
        assert!(
            !cache()
                .lock()
                .unwrap()
                .contains_key("/panel-registry/closed")
        );
        assert!(
            list_cache()
                .lock()
                .unwrap()
                .contains_key("/panel-registry/kept")
        );
        assert!(
            !list_cache()
                .lock()
                .unwrap()
                .contains_key("/panel-registry/closed")
        );
    }

    #[test]
    fn failed_new_path_at_capacity_does_not_evict_last_known_header() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        cache().lock().unwrap().clear();
        for index in 0..CACHE_CAPACITY {
            let path = format!("/panel-overflow/{index}");
            merge_header(&path, Ok(format!("branch-{index}")), Ok(None), Ok(None));
        }
        let kept = cache().lock().unwrap().keys().next().cloned().unwrap();
        let stale = merge_header(&kept, Err(()), Err(()), Err(()));
        assert_eq!(stale.branch, cache().lock().unwrap()[&kept].branch);
        let before = cache().lock().unwrap().len();
        merge_header("/panel-overflow/failed", Err(()), Err(()), Err(()));
        assert_eq!(cache().lock().unwrap().len(), before);
    }

    /// Regression: at capacity the victim was `keys().next()` (arbitrary
    /// `HashMap` order), so the active worktree's last-known-good header or
    /// list rows could be evicted, flashing the header to "—" on the next
    /// failed read. Both caches must evict the least-recently used entry.
    #[test]
    fn full_caches_evict_the_least_recently_used_worktree() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut headers = HashMap::<String, HeaderRow>::new();
        let mut lists = HashMap::<String, ListRow>::new();
        let path = |i: usize| format!("/panel-lru/{i}");
        for i in 0..CACHE_CAPACITY {
            merge_header_in(
                &mut headers,
                &path(i),
                Ok(format!("b{i}")),
                Ok(None),
                Ok(None),
            );
            merge_lists_in(
                &mut lists,
                &path(i),
                Ok(Vec::new()),
                None,
                Ok(Default::default()),
            );
        }
        let mut last_touched = String::new();
        let mut last_branch = String::new();
        for extra in 0..4 {
            let next = CACHE_CAPACITY + extra;
            let header_active = headers
                .keys()
                .next()
                .cloned()
                .expect("full header cache has a first key");
            let header_victim = lru_key(&headers, |row| row.used)
                .filter(|key| key != &header_active)
                .expect("header cache has an untouched key");
            let list_active = lists
                .keys()
                .next()
                .cloned()
                .expect("full list cache has a first key");
            let list_victim = lru_key(&lists, |row| row.used)
                .filter(|key| key != &list_active)
                .expect("list cache has an untouched key");
            // Failed reads still count as use. Touch whichever entries HashMap
            // currently yields first, then overflow both caches.
            last_branch =
                merge_header_in(&mut headers, &header_active, Err(()), Err(()), Err(())).branch;
            last_touched = header_active.clone();
            merge_lists_in(&mut lists, &list_active, Err(()), None, Err(()));
            merge_header_in(
                &mut headers,
                &path(next),
                Ok("new".into()),
                Ok(None),
                Ok(None),
            );
            merge_lists_in(
                &mut lists,
                &path(next),
                Ok(Vec::new()),
                None,
                Ok(Default::default()),
            );
            assert!(
                headers.contains_key(&header_active),
                "header: touched key evicted"
            );
            assert!(
                !headers.contains_key(&header_victim),
                "header: {header_victim} evicted"
            );
            assert!(
                lists.contains_key(&list_active),
                "list: touched key evicted"
            );
            assert!(
                !lists.contains_key(&list_victim),
                "list: {list_victim} evicted"
            );
        }
        assert_eq!(
            merge_header_in(&mut headers, &last_touched, Err(()), Err(()), Err(())).branch,
            last_branch
        );
    }
}
