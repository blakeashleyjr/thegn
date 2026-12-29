//! The daemon's PR poll and mentions producers (THE-2208, THE-2210).
//! Blocking; the owner runs them in `spawn_blocking`.
//!
//! **PR poll.** Each tick refreshes the local worktrees whose cached PR
//! (`pr_cache`, written by `hydrate::pr_refresh_blocking`) is OPEN, at most
//! [`PR_POLL_CAP`] per tick, rotating through the rest on later ticks. Each
//! refresh is the same body the UI runs (`PrSite::Daemon`), so the events
//! (`pr_state_changed`, `pr_checks`, `pr_review_requested`, `merge_landed`)
//! are unchanged. While offline only one worktree is refreshed: it doubles as
//! the recovery probe that flips the daemon's connectivity holder back.
//!
//! A worktree with no cached PR (or a closed or merged one) is NOT polled by
//! the daemon, and the UI never yields it (`hydrate::daemon_polls_pr` is the
//! shared predicate). So a PR opened outside thegn appears after the UI's
//! next refresh of that worktree, and the daemon picks it up from then on.
//! The repo's open-PR list (`pr_branch_cache`, the `pr_linked` producer) stays
//! UI-hosted.
//!
//! **Mentions.** Each tick polls the registered repo roots (most recent
//! first, at most [`MENTIONS_CAP`]) through `hydrate::mentions_blocking`, which
//! keeps the shared `gh_mentions` ui_state throttle (one forge call per repo
//! per five minutes) and the emit-once `mentioned` rows. While offline a tick
//! polls one due root as the recovery probe, when
//! `connectivity::should_probe` allows it (THE-4619).
#![allow(
    dead_code,
    reason = "the ticks are driven by the producer owner (b161 lane 5)"
)]

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use thegn_core::connectivity::Connectivity;
use thegn_core::store::{CacheStore, WorkspaceStore};

use super::{TickCtx, TickOutcome};
use crate::hydrate::{PrRefreshOutcome, PrSite};

/// Most worktrees one PR tick refreshes.
///
/// 8 x ~3 forge calls per >=30 s tick stays under GitHub's 5,000/h with room
/// for the UI; rotation covers the rest.
pub(crate) const PR_POLL_CAP: usize = 8;

/// Most repo roots one mentions tick polls.
pub(crate) const MENTIONS_CAP: usize = crate::hydrate::DAEMON_MENTION_ROOTS;

/// Rotation cursor: the last worktree path a tick picked. The next tick
/// starts strictly after it in path order, so worktrees leaving the list do
/// not shift who goes next (THE-3425).
static PR_CURSOR: Mutex<Option<String>> = Mutex::new(None);

/// One `pr_cache` row as the PR poll's selector sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrCandidate {
    /// The cache key: the worktree's host path.
    pub worktree: String,
    /// The worktree resolves to a local checkout (`GitLoc::Local`).
    pub local: bool,
    /// The cached PR's state (`OPEN`, `MERGED`, `CLOSED`), or `None` when the
    /// cached panel holds no PR.
    pub cached_state: Option<String>,
}

/// Pick this tick's worktrees: eligible ones only (a local checkout with an
/// OPEN cached PR), sorted by path, at most `cap`, starting strictly after
/// the path `after` (the previous tick's last pick) and wrapping. The next
/// cursor is the last pick. Pure.
pub(crate) fn select_pr_worktrees(
    candidates: &[PrCandidate],
    after: Option<&str>,
    cap: usize,
) -> Vec<String> {
    let mut eligible: Vec<&str> = candidates
        .iter()
        .filter(|c| crate::hydrate::daemon_polls_pr(c.cached_state.as_deref(), c.local))
        .map(|c| c.worktree.as_str())
        .collect();
    eligible.sort_unstable();
    eligible.dedup();
    let len = eligible.len();
    if len == 0 || cap == 0 {
        return Vec::new();
    }
    let start = after.map_or(0, |after| {
        eligible.iter().position(|wt| *wt > after).unwrap_or(0)
    });
    (0..cap.min(len))
        .map(|i| eligible[(start + i) % len].to_owned())
        .collect()
}

fn remember_pr_cursor(cursor: &mut Option<String>, picks: &[String]) {
    if let Some(last) = picks.last() {
        *cursor = Some(last.clone());
    }
}

/// The cached PR state in one `pr_cache` JSON row (a serialized `PrPanel`).
fn cached_pr_state(json: &str) -> Option<String> {
    let panel: thegn_core::forge::model::PrPanel = serde_json::from_str(json).ok()?;
    match panel.state {
        thegn_core::forge::model::PanelState::Pr(pr) => Some(pr.state),
        _ => None,
    }
}

/// How many worktrees a tick may refresh at this connectivity.
fn pr_cap(connectivity: Connectivity) -> usize {
    if connectivity == Connectivity::Offline {
        1
    } else {
        PR_POLL_CAP
    }
}

/// One PR poll tick (checks, review requests, landings).
pub(crate) fn tick_pr(ctx: &TickCtx) -> TickOutcome {
    let Ok(db) = thegn_core::db::Db::open() else {
        return TickOutcome::Skipped("state DB unavailable");
    };
    let Ok(rows) = db.list_pr_cache() else {
        return TickOutcome::Skipped("pr_cache unreadable");
    };
    if rows.is_empty() {
        return TickOutcome::Skipped("no cached PRs");
    }
    let locations: HashMap<String, String> = db
        .worktrees()
        .unwrap_or_default()
        .into_iter()
        .map(|w| (w.worktree, w.location))
        .collect();
    let candidates: Vec<PrCandidate> = rows
        .into_iter()
        .map(|(worktree, json, _fetched_at)| {
            let location = locations.get(&worktree).map(String::as_str);
            let local = matches!(
                thegn_core::remote::GitLoc::from_db(&worktree, location),
                thegn_core::remote::GitLoc::Local(_)
            ) && Path::new(&worktree).is_dir();
            PrCandidate {
                cached_state: cached_pr_state(&json),
                local,
                worktree,
            }
        })
        .collect();
    drop(db);

    let cap = pr_cap(thegn_core::connectivity::current());
    let picks = {
        let mut cursor = PR_CURSOR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let picks = select_pr_worktrees(&candidates, cursor.as_deref(), cap);
        remember_pr_cursor(&mut cursor, &picks);
        picks
    };
    if picks.is_empty() {
        return TickOutcome::Skipped("no open PRs on local worktrees");
    }
    let work = picks
        .iter()
        .filter(|wt| {
            crate::hydrate::pr_refresh_blocking(Path::new(wt.as_str()), &ctx.cfg, PrSite::Daemon)
                == PrRefreshOutcome::Fetched
        })
        .count();
    TickOutcome::Done { work }
}

/// One mentions tick.
pub(crate) fn tick_mentions(ctx: &TickCtx) -> TickOutcome {
    if !ctx.cfg.notifications.github_mentions {
        return TickOutcome::Skipped("github_mentions off");
    }
    tick_mentions_with(mention_probe_ready, |root| {
        crate::hydrate::mentions_blocking(Path::new(root), &ctx.cfg)
    })
}

/// Whether a poll of `root` would reach the forge now: a local checkout with
/// a forge repo the forge can ask about, outside the per-repo throttle.
fn mention_probe_ready(db: &thegn_core::db::Db, root: &str) -> bool {
    let path = Path::new(root);
    if !path.is_dir() || !crate::hydrate::mention_root_due(db, root, thegn_core::util::now()) {
        return false;
    }
    let loc = thegn_core::remote::GitLoc::Local(path.to_path_buf());
    let forges = crate::forge_handle::get();
    let forge = forges.for_loc(&loc);
    forge.mentions_ready(&loc) && forge.repo_ref(&loc).is_some()
}

/// The mentions tick with its probe filter and forge poll injected.
fn tick_mentions_with(
    probe_ready: impl Fn(&thegn_core::db::Db, &str) -> bool,
    poll: impl Fn(&str) -> usize,
) -> TickOutcome {
    let Ok(db) = thegn_core::db::Db::open() else {
        return TickOutcome::Skipped("state DB unavailable");
    };
    let mut roots = crate::hydrate::daemon_mention_roots(&db);
    if thegn_core::connectivity::current() == Connectivity::Offline {
        // The throttle stamp moves the next probe on to another root. Claim
        // the shared probe last, so a tick with no root due leaves it alone.
        let pick = roots.into_iter().find(|root| probe_ready(&db, root));
        roots = match pick {
            Some(root) if thegn_core::connectivity::should_probe() => vec![root],
            _ => return TickOutcome::Skipped("offline"),
        };
    }
    drop(db);
    let work = roots.iter().map(|root| poll(root)).sum();
    TickOutcome::Done { work }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(worktree: &str, local: bool, state: Option<&str>) -> PrCandidate {
        PrCandidate {
            worktree: worktree.into(),
            local,
            cached_state: state.map(Into::into),
        }
    }

    #[test]
    fn selection_keeps_open_local_worktrees_only() {
        let cands = [
            cand("/wt/open", true, Some("OPEN")),
            cand("/wt/merged", true, Some("MERGED")),
            cand("/wt/closed", true, Some("CLOSED")),
            cand("/wt/nopr", true, None),
            cand("/wt/remote-open", false, Some("OPEN")),
            cand("/wt/lower", true, Some("open")),
        ];
        let picks = select_pr_worktrees(&cands, None, PR_POLL_CAP);
        assert_eq!(picks, ["/wt/lower", "/wt/open"]);
    }

    fn open_worktrees(range: std::ops::Range<usize>) -> Vec<PrCandidate> {
        range
            .map(|i| cand(&format!("/wt/{i:03}"), true, Some("OPEN")))
            .collect()
    }

    fn legacy_select_pr_worktrees(
        candidates: &[PrCandidate],
        cursor: usize,
        cap: usize,
    ) -> (Vec<String>, usize) {
        let mut eligible: Vec<&str> = candidates
            .iter()
            .filter(|c| crate::hydrate::daemon_polls_pr(c.cached_state.as_deref(), c.local))
            .map(|c| c.worktree.as_str())
            .collect();
        eligible.sort_unstable();
        eligible.dedup();
        let len = eligible.len();
        if len == 0 || cap == 0 {
            return (Vec::new(), 0);
        }
        let start = cursor % len;
        let take = cap.min(len);
        let picks = (0..take)
            .map(|i| eligible[(start + i) % len].to_owned())
            .collect();
        (picks, (start + take) % len)
    }

    #[test]
    fn selection_is_bounded_and_rotates_through_every_worktree() {
        let cands = open_worktrees(0..20);
        let first = select_pr_worktrees(&cands, None, PR_POLL_CAP);
        assert_eq!(first.len(), PR_POLL_CAP);
        assert_eq!(first[0], "/wt/000");
        let second = select_pr_worktrees(&cands, first.last().map(String::as_str), PR_POLL_CAP);
        assert_eq!(second.len(), PR_POLL_CAP);
        assert_eq!(second[0], "/wt/008");
        let third = select_pr_worktrees(&cands, second.last().map(String::as_str), PR_POLL_CAP);
        assert_eq!(third.len(), PR_POLL_CAP);
        assert_eq!(third[0], "/wt/016");
        assert_eq!(third[3], "/wt/019");
        assert_eq!(third[4], "/wt/000", "wraps to the start");
        let mut seen: std::collections::HashSet<String> = first.into_iter().collect();
        seen.extend(second);
        seen.extend(third);
        assert_eq!(seen.len(), 20, "three ticks cover every worktree");
    }

    /// THE-3425: worktrees ahead of the cursor leaving the list (their PRs
    /// merged) must not push back the ones still waiting for their turn.
    #[test]
    fn selection_resumes_after_the_last_pick_when_earlier_worktrees_leave() {
        let cands = open_worktrees(0..20);
        let first = select_pr_worktrees(&cands, None, PR_POLL_CAP);
        let second = select_pr_worktrees(&cands, first.last().map(String::as_str), PR_POLL_CAP);
        assert_eq!(second.last().map(String::as_str), Some("/wt/015"));
        // Five worktrees before the cursor merge: 15 remain.
        let shrunk = open_worktrees(5..20);
        let (legacy_third, _) = legacy_select_pr_worktrees(&shrunk, 16, PR_POLL_CAP);
        assert_eq!(legacy_third[0], "/wt/006");
        let third = select_pr_worktrees(&shrunk, second.last().map(String::as_str), PR_POLL_CAP);
        let expected = [
            "/wt/016", "/wt/017", "/wt/018", "/wt/019", "/wt/005", "/wt/006", "/wt/007", "/wt/008",
        ];
        assert_ne!(
            legacy_third, expected,
            "the original index selector regresses"
        );
        assert_eq!(third, expected);
    }

    #[test]
    fn selection_cursor_survives_an_empty_tick() {
        let cands = open_worktrees(0..20);
        let mut cursor = None;
        let first = select_pr_worktrees(&cands, cursor.as_deref(), PR_POLL_CAP);
        remember_pr_cursor(&mut cursor, &first);
        let before_empty_tick = cursor.clone();
        let empty = select_pr_worktrees(&[], cursor.as_deref(), PR_POLL_CAP);
        remember_pr_cursor(&mut cursor, &empty);
        assert_eq!(cursor, before_empty_tick);
        let next = select_pr_worktrees(&cands, cursor.as_deref(), PR_POLL_CAP);
        assert_eq!(next[0], "/wt/008");
    }

    #[test]
    fn selection_survives_a_vanished_cursor_and_empty_input() {
        let cands = [
            cand("/wt/a", true, Some("OPEN")),
            cand("/wt/c", true, Some("OPEN")),
        ];
        // A cursor that left the list resumes at its successor.
        assert_eq!(select_pr_worktrees(&cands, Some("/wt/b"), 1), ["/wt/c"]);
        // A cursor past every path wraps to the start.
        assert_eq!(select_pr_worktrees(&cands, Some("/wt/z"), 1), ["/wt/a"]);
        assert_eq!(
            select_pr_worktrees(&cands, Some("/wt/z"), PR_POLL_CAP),
            ["/wt/a", "/wt/c"]
        );
        assert!(select_pr_worktrees(&[], Some("/wt/a"), PR_POLL_CAP).is_empty());
        assert!(select_pr_worktrees(&cands, None, 0).is_empty());
    }

    #[test]
    fn offline_polls_one_worktree_as_the_recovery_probe() {
        assert_eq!(pr_cap(Connectivity::Offline), 1);
        assert_eq!(pr_cap(Connectivity::Online), PR_POLL_CAP);
        assert_eq!(pr_cap(Connectivity::Unknown), PR_POLL_CAP);
    }

    #[test]
    fn cached_state_reads_the_pr_panel_row() {
        assert_eq!(cached_pr_state("not json"), None);
        assert_eq!(
            cached_pr_state(r#"{"kind":"no_pr","worktree":"/wt","branch":"b","fetched_at":1}"#),
            None
        );
    }

    mod yield_tests {
        use crate::hydrate::{
            MENTION_POLL_SECS, PrSite, daemon_polls_pr, mention_poll_due, should_fetch,
        };

        #[test]
        fn the_ui_yields_its_forge_calls_only_to_a_covering_live_daemon() {
            // (daemon_owns, daemon_covers, ui_offline) -> UI fetches?
            let table = [
                ((false, false, false), true),
                ((false, true, false), true),
                ((true, false, false), true),
                ((true, true, false), false),
                ((true, true, true), true),
                ((false, false, true), true),
            ];
            for ((owns, covers, offline), want) in table {
                assert_eq!(
                    should_fetch(PrSite::Ui, owns, covers, offline),
                    want,
                    "owns={owns} covers={covers} offline={offline}"
                );
            }
        }

        #[test]
        fn the_daemon_always_fetches() {
            for owns in [false, true] {
                for covers in [false, true] {
                    for offline in [false, true] {
                        assert!(should_fetch(PrSite::Daemon, owns, covers, offline));
                    }
                }
            }
        }

        #[test]
        fn the_daemon_covers_local_open_prs_only() {
            assert!(daemon_polls_pr(Some("OPEN"), true));
            assert!(daemon_polls_pr(Some("open"), true));
            assert!(!daemon_polls_pr(Some("OPEN"), false), "remote");
            assert!(!daemon_polls_pr(Some("MERGED"), true));
            assert!(!daemon_polls_pr(Some("CLOSED"), true));
            assert!(
                !daemon_polls_pr(None, true),
                "no cached PR: the UI keeps polling"
            );
        }

        #[test]
        fn the_mentions_throttle_is_five_minutes_in_seconds() {
            let now = 1_800_000_000;
            assert!(mention_poll_due(None, now), "never polled");
            assert!(!mention_poll_due(Some(now), now));
            assert!(!mention_poll_due(Some(now - MENTION_POLL_SECS + 1), now));
            assert!(mention_poll_due(Some(now - MENTION_POLL_SECS), now));
            assert!(mention_poll_due(Some(now - 10 * 60), now));
            assert_eq!(MENTION_POLL_SECS, 300);
            // A stamp from the future (clock step) does not poll hot.
            assert!(!mention_poll_due(Some(now + 60), now));
        }
    }

    /// THE-4619: offline, a mentions tick polls one ready root per probe, and
    /// a forced offline mode polls none.
    #[test]
    fn an_offline_daemon_recovers_through_one_mentions_probe() {
        if !crate::daemon::producers::in_own_process(
            "daemon::producers::pr::tests::an_offline_daemon_recovers_through_one_mentions_probe",
        ) {
            return;
        }
        use thegn_core::connectivity;

        let _state = crate::testenv::IsolatedState::new();
        let db = thegn_core::db::Db::open().unwrap();
        for root in ["/repo/a", "/repo/b", "/repo/c"] {
            db.touch_repo(root, root).unwrap();
        }
        let polled = std::cell::RefCell::new(Vec::new());
        let tick = |ready: &dyn Fn(&str) -> bool| {
            polled.borrow_mut().clear();
            let outcome = tick_mentions_with(
                |_db, root| ready(root),
                |root| {
                    polled.borrow_mut().push(root.to_owned());
                    connectivity::report_success();
                    0
                },
            );
            (outcome, polled.borrow().clone())
        };
        let skipped = (TickOutcome::Skipped("offline"), Vec::new());

        for _ in 0..3 {
            connectivity::report_failure();
        }
        assert_eq!(connectivity::current(), Connectivity::Offline);
        connectivity::install_forced(Some(Connectivity::Offline));
        assert_eq!(tick(&|_| true), skipped);
        connectivity::install_forced(None);
        assert_eq!(tick(&|_| false), skipped, "no root would reach the forge");

        // Neither skip claimed the probe. Roots are listed newest first.
        let (_, roots) = tick(&|root| root != "/repo/c");
        assert_eq!(roots, ["/repo/b"]);
        assert_eq!(connectivity::current(), Connectivity::Online);
        let (_, roots) = tick(&|_| false);
        assert_eq!(roots.len(), 3, "online ticks poll every root");
    }

    /// An origin the default forge refuses must not take the probe from a
    /// checkout behind it, through the real readiness check.
    #[test]
    fn an_ineligible_checkout_does_not_take_the_mentions_probe() {
        if !crate::daemon::producers::in_own_process(
            "daemon::producers::pr::tests::an_ineligible_checkout_does_not_take_the_mentions_probe",
        ) {
            return;
        }
        let _state = crate::testenv::IsolatedState::new();
        let db = thegn_core::db::Db::open().unwrap();
        let checkout = |origin: &str| {
            let dir = tempfile::tempdir().unwrap();
            for args in [&["init", "-q"][..], &["remote", "add", "origin", origin]] {
                #[expect(clippy::disallowed_methods, reason = "synchronous test fixture setup")]
                let status = thegn_core::util::git_cmd(dir.path())
                    .args(args)
                    .status()
                    .unwrap();
                assert!(status.success());
            }
            let root = dir.path().to_str().unwrap().to_owned();
            db.touch_repo(&root, &root).unwrap();
            (dir, root)
        };
        let (_viable_dir, viable) = checkout("https://github.com/acme/app.git");
        // Registered last, so listed first.
        let (_other_dir, _) = checkout("https://git.example.test/acme/app.git");

        for _ in 0..3 {
            thegn_core::connectivity::report_failure();
        }
        let polled = std::cell::RefCell::new(Vec::new());
        tick_mentions_with(mention_probe_ready, |root| {
            polled.borrow_mut().push(root.to_owned());
            0
        });
        assert_eq!(polled.into_inner(), [viable]);
    }
}
