//! The daemon's tracker producer (THE-2208, THE-2209): polls the issue
//! tracker, emits normalized `issue_matched` events, and lets the automation
//! runtime evaluate rules (including synthesized autopilot rules) while the
//! daemon holds the tracker lease. Blocking; the owner runs it in
//! `spawn_blocking`.
//!
//! Each tick refreshes the main checkout of up to [`MAX_REPOS_PER_TICK`]
//! registered local repos through the same `hydrate_tracker` refresh the
//! UI uses (every enabled account of each repo's tracker config, the same
//! cache keys, so the first daemon pass of a repo diffs against the cache the
//! UI wrote). Repos rotate round-robin by key, and the cursor advances only
//! past repos actually handled, so within the time budget none waits more than
//! `ceil(repos / MAX_REPOS_PER_TICK)` ticks. Issue rules and autopilot share
//! the normalized event intake. One `ListMemo` per tick means an
//! account shared by several repos is listed once per tick, not once per repo.
//!
//! While the network is offline a tick asks at most one repo's tracker, and only
//! when `connectivity::should_probe` allows it: that pass is the recovery
//! probe, so a daemon with no UI resumes on its own (THE-4619).
#![allow(dead_code, reason = "the tick is driven by the b161 lane 5 owner")]

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Mutex;

use thegn_core::store::WorkspaceStore;

use super::{TickCtx, TickOutcome};
use crate::hydrate_tracker::{ListMemo, RefreshSite, daemon_refresh_due, refresh_repo_memo};

/// At most this many repos are refreshed per tick.
pub(crate) const MAX_REPOS_PER_TICK: usize = 32;

/// A tick stops starting new repos after this long (one cadence), so a slow
/// tracker cannot stretch a tick past the tracker lease TTL.
const TICK_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);

/// The last repo key refreshed. The next tick starts strictly after it in key
/// order (wrapping), so a repo added or removed between ticks cannot shift the
/// rotation past a repo that has not had its turn.
static CURSOR: Mutex<Option<String>> = Mutex::new(None);

/// One tracker tick. Blocking.
pub(crate) fn tick(ctx: &TickCtx) -> TickOutcome {
    let offline = crate::connectivity_gate::should_skip_refresh(
        &crate::hydrate::RefreshKind::Issues,
        thegn_core::connectivity::current(),
    );
    let mut roots = {
        let Ok(db) = thegn_core::db::Db::open() else {
            return TickOutcome::Skipped("database unavailable");
        };
        let Ok(rows) = db.worktrees() else {
            return TickOutcome::Skipped("worktree registry unreadable");
        };
        let mut ambient = HashMap::new();
        local_repo_roots(rows.iter().map(|row| {
            let remote = crate::hydrate::row_is_remote_effective(
                &db,
                &ctx.cfg,
                &row.location,
                row.env_name.as_deref(),
                &row.repo_root,
                &mut ambient,
            );
            (row.repo_root.as_str(), remote)
        }))
    };
    if offline {
        // Only a repo due for a fetch can probe. Claim the shared probe
        // last, so a tick with nothing to ask leaves it to the others.
        roots.retain(|root| daemon_refresh_due(Path::new(root), &ctx.cfg));
        if roots.is_empty() || !thegn_core::connectivity::should_probe() {
            return TickOutcome::Skipped("offline");
        }
    }
    let batch = {
        let cursor = CURSOR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        next_batch(&roots, cursor.as_deref(), MAX_REPOS_PER_TICK)
    };
    let refreshed = refresh_batch(
        &ctx.cfg,
        &batch,
        offline,
        |cfg, path, site, memo| refresh_repo_memo(path, cfg, site, memo),
        |root| {
            *CURSOR
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(root.to_owned());
        },
    );
    TickOutcome::Done { work: refreshed }
}

/// Refresh the selected local roots through the route shared with the UI's
/// tracker cache. The callback seam lets a no-TUI fixture prove the daemon
/// route without constructing a live provider or reading credentials. A
/// `probe` pass stops after the first repo that sent its tracker a request (a
/// fresh cache or a locally answered listing sends none).
fn refresh_batch(
    cfg: &thegn_core::config::Config,
    batch: &[String],
    probe: bool,
    mut refresh: impl FnMut(
        &thegn_core::config::Config,
        &Path,
        RefreshSite,
        &ListMemo,
    ) -> crate::hydrate_tracker::RefreshSummary,
    mut advance_cursor: impl FnMut(&str),
) -> usize {
    let started = std::time::Instant::now();
    let mut refreshed = 0;
    // One list call per (account, filter) per tick: repos sharing a tracker
    // account reuse its answer (errors included) for the rest of this tick.
    let memo = ListMemo::default();
    for root in batch {
        if started.elapsed() >= TICK_BUDGET {
            break;
        }
        let path = Path::new(root);
        if !path.is_dir() {
            advance_cursor(root);
            continue;
        }
        let summary = refresh(cfg, path, RefreshSite::Daemon, &memo);
        tracing::debug!(
            target: "thegn::producers",
            repo = %root,
            accounts_ok = summary.accounts_ok,
            accounts_failed = summary.accounts_failed,
            events = summary.events,
            "daemon tracker refresh"
        );
        advance_cursor(root);
        refreshed += 1;
        if probe && summary.dispatched {
            break;
        }
    }
    refreshed
}

/// The distinct repo roots that have at least one LOCAL registered worktree,
/// sorted by key. Remote rows (provider, ssh, k8s) are skipped: their trees
/// live off the host, and the UI that owns them refreshes them itself.
fn local_repo_roots<'a>(rows: impl IntoIterator<Item = (&'a str, bool)>) -> Vec<String> {
    rows.into_iter()
        .filter(|(root, remote)| !remote && !root.is_empty())
        .map(|(root, _)| root.to_owned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Pure round-robin: up to `max` repos from `sorted`, starting strictly after
/// `after` in key order and wrapping, never repeating one within a batch.
fn next_batch(sorted: &[String], after: Option<&str>, max: usize) -> Vec<String> {
    if sorted.is_empty() || max == 0 {
        return Vec::new();
    }
    let start = after.map_or(0, |after| {
        sorted
            .iter()
            .position(|key| key.as_str() > after)
            .unwrap_or(0)
    });
    sorted
        .iter()
        .cycle()
        .skip(start)
        .take(max.min(sorted.len()))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn no_tui_tracker_tick_uses_daemon_refresh_route_for_each_local_repo() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let missing = first.path().join("removed").to_string_lossy().into_owned();
        let roots = local_repo_roots([
            (first.path().to_str().unwrap(), false),
            (second.path().to_str().unwrap(), false),
            (missing.as_str(), false),
            ("/remote/repo", true),
        ]);
        let cfg = thegn_core::config::Config::default();
        let mut seen = Vec::new();
        let mut advanced = Vec::new();
        let refreshed = refresh_batch(
            &cfg,
            &roots,
            false,
            |_cfg, path, site, _memo| {
                seen.push(path.to_path_buf());
                assert_eq!(site, RefreshSite::Daemon);
                crate::hydrate_tracker::RefreshSummary::default()
            },
            |root| advanced.push(root.to_owned()),
        );

        assert_eq!(refreshed, 2);
        let expected: Vec<_> = roots
            .iter()
            .filter(|root| Path::new(root).is_dir())
            .map(|root| Path::new(root).to_path_buf())
            .collect();
        assert_eq!(seen, expected);
        assert_eq!(advanced, roots);
    }

    fn keys(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("/repo/{i:03}")).collect()
    }

    #[test]
    fn remote_rows_are_skipped() {
        let roots = local_repo_roots([
            ("/repo/a", false),
            ("/repo/a", true),
            ("/repo/remote-only", true),
            ("/repo/b", false),
            ("/repo/a", false),
            ("", false),
        ]);
        assert_eq!(roots, vec!["/repo/a".to_owned(), "/repo/b".to_owned()]);
    }

    #[test]
    fn rotation_is_bounded_and_wraps() {
        let repos = keys(70);
        let first = next_batch(&repos, None, MAX_REPOS_PER_TICK);
        assert_eq!(first.len(), MAX_REPOS_PER_TICK);
        assert_eq!(first[0], repos[0]);
        let second = next_batch(&repos, first.last().map(String::as_str), MAX_REPOS_PER_TICK);
        assert_eq!(second[0], repos[32]);
        let third = next_batch(
            &repos,
            second.last().map(String::as_str),
            MAX_REPOS_PER_TICK,
        );
        // 6 left before the wrap, then back to the start.
        assert_eq!(third[0], repos[64]);
        assert_eq!(third[6], repos[0]);
        assert_eq!(third.len(), MAX_REPOS_PER_TICK);
    }

    #[test]
    fn small_sets_never_repeat_within_a_tick() {
        let repos = keys(3);
        let batch = next_batch(&repos, Some("/repo/001"), MAX_REPOS_PER_TICK);
        assert_eq!(
            batch,
            vec![repos[2].clone(), repos[0].clone(), repos[1].clone()]
        );
        assert!(next_batch(&[], None, MAX_REPOS_PER_TICK).is_empty());
        assert!(next_batch(&repos, None, 0).is_empty());
    }

    #[test]
    fn rotation_is_fair_every_repo_within_ceil_ticks() {
        let repos = keys(100);
        let ticks = repos.len().div_ceil(MAX_REPOS_PER_TICK);
        let mut cursor: Option<String> = None;
        let mut seen = BTreeSet::new();
        for _ in 0..ticks {
            let batch = next_batch(&repos, cursor.as_deref(), MAX_REPOS_PER_TICK);
            cursor = batch.last().cloned();
            seen.extend(batch);
        }
        assert_eq!(seen.len(), repos.len());
    }

    #[test]
    fn a_removed_cursor_repo_resumes_at_its_successor() {
        // The last-refreshed repo was unregistered between ticks: the next
        // tick starts at the first key after it, skipping nobody.
        let repos = vec!["/a".to_owned(), "/c".to_owned(), "/d".to_owned()];
        assert_eq!(next_batch(&repos, Some("/b"), 1), vec!["/c".to_owned()]);
        // A cursor past every key wraps to the start.
        assert_eq!(next_batch(&repos, Some("/z"), 1), vec!["/a".to_owned()]);
    }

    /// Answer every connection to `listener` with an empty Kaneo board,
    /// counting them.
    fn serve_empty_board(
        listener: std::net::TcpListener,
        on_request: impl Fn() + Send + 'static,
    ) -> Arc<AtomicUsize> {
        let seen = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                on_request();
                let mut head = Vec::new();
                let mut buf = [0; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf).unwrap() {
                        0 => break,
                        n => head.extend_from_slice(&buf[..n]),
                    }
                }
                let body = r#"{"data":{"columns":[],"workspaceId":"ws"}}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        seen
    }

    /// THE-4619: with only the tracker ticking and no UI, three transient
    /// failures go offline, a due probe asks once, and its success resumes
    /// full ticks. A forced offline mode asks nothing.
    #[test]
    fn an_offline_daemon_recovers_through_one_tracker_probe() {
        if !crate::daemon::producers::in_own_process(
            "daemon::producers::tracker::tests::an_offline_daemon_recovers_through_one_tracker_probe",
        ) {
            return;
        }
        use thegn_core::config::{IssueAccount, IssueProviderKind};
        use thegn_core::connectivity::{self, Connectivity};

        let _state = crate::testenv::IsolatedState::new();
        // Bound but not listening: connections are refused, and no other
        // process can take the port before the tracker comes up.
        let down = tokio::net::TcpSocket::new_v4().unwrap();
        down.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let origin = format!("http://{}", down.local_addr().unwrap());
        let repos = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open().unwrap();
        let register = |name: &str| {
            let root = repos.path().join(name);
            std::fs::create_dir(&root).unwrap();
            let root = root.to_str().unwrap();
            db.put_worktree(name, root, root, "main", None, None)
                .unwrap();
        };
        // One repo at first: each repo sharing the account reports its failure.
        register("a");
        let mut cfg = thegn_core::config::Config::default();
        cfg.issues.ttl_secs = 0;
        cfg.issues.filter_assignee_me = false;
        cfg.issues.issue_accounts = vec![IssueAccount {
            name: "work".into(),
            provider: IssueProviderKind::Kaneo,
            token: "fixture".into(),
            base_url: origin,
            workspace_id: "ws".into(),
            project_id: "proj".into(),
            ..Default::default()
        }];
        let ctx = TickCtx {
            cfg: Arc::new(cfg),
            now_ms: 0,
        };

        // Three failed ticks: offline.
        connectivity::install_thresholds(3, 3_600_000);
        for _ in 0..3 {
            assert_ne!(connectivity::current(), Connectivity::Offline);
            tick(&ctx);
        }
        assert_eq!(connectivity::current(), Connectivity::Offline);
        register("b");

        // The first probe is due at once and fails; the next is not due.
        assert_eq!(tick(&ctx), TickOutcome::Done { work: 1 });
        assert_eq!(connectivity::current(), Connectivity::Offline);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let up = runtime.block_on(async { down.listen(8).unwrap().into_std().unwrap() });
        up.set_nonblocking(false).unwrap();
        let seen = serve_empty_board(up, || {});
        let requests = || seen.load(Ordering::SeqCst);
        assert_eq!(tick(&ctx), TickOutcome::Skipped("offline"));
        assert_eq!(requests(), 0, "no request between probes");

        // The interval has passed, but a forced offline mode never asks.
        connectivity::install_thresholds(3, 1);
        std::thread::sleep(std::time::Duration::from_millis(5));
        connectivity::install_forced(Some(Connectivity::Offline));
        assert_eq!(tick(&ctx), TickOutcome::Skipped("offline"));
        assert_eq!(requests(), 0, "no request while forced offline");
        connectivity::install_forced(None);

        // One repo, one request, back online; then every repo again.
        assert_eq!(tick(&ctx), TickOutcome::Done { work: 1 });
        assert_eq!(requests(), 1);
        assert_eq!(connectivity::current(), Connectivity::Online);
        assert_eq!(tick(&ctx), TickOutcome::Done { work: 2 });
    }

    #[test]
    fn a_probe_pass_stops_at_the_first_repo_that_asks() {
        let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        let roots: Vec<String> = dirs
            .iter()
            .map(|dir| dir.path().to_str().unwrap().to_owned())
            .collect();
        let mut asked = Vec::new();
        let mut advanced = Vec::new();
        refresh_batch(
            &thegn_core::config::Config::default(),
            &roots,
            true,
            |_cfg, path, _site, _memo| {
                asked.push(path.to_str().unwrap().to_owned());
                // The first repo answers locally: it sends nothing.
                crate::hydrate_tracker::RefreshSummary {
                    accounts_ok: 1,
                    dispatched: asked.len() > 1,
                    ..Default::default()
                }
            },
            |root| advanced.push(root.to_owned()),
        );
        assert_eq!(asked, roots[..2]);
        assert_eq!(advanced, roots[..2]);
    }

    /// A Kaneo tracker tick context over two registered repos, offline with
    /// the first probe unclaimed.
    fn offline_fixture(
        repos: &Path,
        origin: &str,
        ttl_secs: u64,
        project: &str,
    ) -> (TickCtx, Vec<String>) {
        use thegn_core::config::{IssueAccount, IssueProviderKind};

        let db = thegn_core::db::Db::open().unwrap();
        let roots = ["a", "b"].map(|name| {
            let root = repos.join(name);
            std::fs::create_dir(&root).unwrap();
            let root = root.to_str().unwrap().to_owned();
            db.put_worktree(name, &root, &root, "main", None, None)
                .unwrap();
            root
        });
        let mut cfg = thegn_core::config::Config::default();
        cfg.issues.ttl_secs = ttl_secs;
        cfg.issues.filter_assignee_me = false;
        cfg.issues.issue_accounts = vec![IssueAccount {
            name: "work".into(),
            provider: IssueProviderKind::Kaneo,
            token: "fixture".into(),
            base_url: origin.into(),
            workspace_id: if project.is_empty() { "" } else { "ws" }.into(),
            project_id: project.into(),
            ..Default::default()
        }];
        thegn_core::connectivity::install_thresholds(3, 3_600_000);
        for _ in 0..3 {
            thegn_core::connectivity::report_failure();
        }
        let ctx = TickCtx {
            cfg: Arc::new(cfg),
            now_ms: 0,
        };
        (ctx, roots.to_vec())
    }

    #[test]
    fn an_offline_tick_with_only_fresh_caches_leaves_the_probe_to_others() {
        if !crate::daemon::producers::in_own_process(
            "daemon::producers::tracker::tests::an_offline_tick_with_only_fresh_caches_leaves_the_probe_to_others",
        ) {
            return;
        }
        use thegn_core::store::CacheStore;

        let _state = crate::testenv::IsolatedState::new();
        let repos = tempfile::tempdir().unwrap();
        let (ctx, roots) = offline_fixture(repos.path(), "http://127.0.0.1:9", 3_600, "proj");
        let db = thegn_core::db::Db::open().unwrap();
        for root in &roots {
            db.put_issue_cache(root, "kaneo", "work", "[]").unwrap();
        }
        assert_eq!(tick(&ctx), TickOutcome::Skipped("offline"));
        assert!(thegn_core::connectivity::should_probe(), "still unclaimed");
    }

    /// A Kaneo account with no project or workspace answers without a request.
    #[test]
    fn a_locally_answered_listing_is_not_online_evidence() {
        if !crate::daemon::producers::in_own_process(
            "daemon::producers::tracker::tests::a_locally_answered_listing_is_not_online_evidence",
        ) {
            return;
        }
        use thegn_core::connectivity::{self, Connectivity};

        let _state = crate::testenv::IsolatedState::new();
        let repos = tempfile::tempdir().unwrap();
        let (ctx, _) = offline_fixture(repos.path(), "http://127.0.0.1:9", 0, "");
        // Nothing was sent, so the pass goes on to the second repo.
        assert_eq!(tick(&ctx), TickOutcome::Done { work: 2 });
        assert_eq!(connectivity::current(), Connectivity::Offline);
    }

    #[test]
    fn a_probe_counts_its_request_when_the_cache_then_fails_to_open() {
        if !crate::daemon::producers::in_own_process(
            "daemon::producers::tracker::tests::a_probe_counts_its_request_when_the_cache_then_fails_to_open",
        ) {
            return;
        }
        use thegn_core::connectivity::{self, Connectivity};

        let state = crate::testenv::IsolatedState::new();
        let repos = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (ctx, _) = offline_fixture(repos.path(), &origin, 0, "proj");
        // Replace the database with a directory while the request is in flight.
        let db_path = state.state_home().join("thegn/thegn.db");
        let broken = db_path.clone();
        let seen = serve_empty_board(listener, move || {
            std::fs::remove_file(&broken).ok();
            std::fs::create_dir(&broken).ok();
        });
        assert_eq!(tick(&ctx), TickOutcome::Done { work: 1 });
        assert!(db_path.is_dir(), "the cache could not be opened");
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert_eq!(connectivity::current(), Connectivity::Online);
    }
}
