use super::*;
use crate::net::fault::TopicKind;

fn t0() -> Instant {
    // A fixed origin for the ledger's arithmetic: only differences matter.
    Instant::now()
}

#[test]
fn a_lost_reply_blocks_its_surface_until_a_fresh_body_of_the_right_topic_arrives() {
    let now = t0();
    let mut u = Unresolved::default();
    assert!(u.note(Affects::Git, "git push", now));
    assert!(
        !u.note(Affects::Git, "git push", now),
        "the same report twice is one"
    );
    assert!(u.blocks(Affects::Git));
    assert!(!u.blocks(Affects::Ci));
    // The wrong topic settles nothing.
    assert!(u.resolve_topic(&Topic::Sessions).is_empty());
    assert!(u.blocks(Affects::Git));
    let done = u.resolve_topic(&Topic::panel("/w"));
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].what, "git push");
    assert!(!u.blocks(Affects::Git) && u.is_empty());
}

#[test]
fn non_view_re_reads_settle_through_their_own_resolver() {
    let mut u = Unresolved::default();
    u.note(Affects::Replace, "replace", t0());
    u.note(Affects::Bindings, "binding", t0());
    assert!(u.resolve_topic(&Topic::panel("/w")).is_empty());
    assert_eq!(u.resolve(Resolver::SearchReply).len(), 1);
    assert!(u.blocks(Affects::Bindings) && !u.blocks(Affects::Replace));
    assert_eq!(u.resolve(Resolver::BindingsReply).len(), 1);
    assert!(u.is_empty());
    // Every affected surface has a resolver a driver event can raise.
    assert!(
        Affects::Sidebar
            .resolvers()
            .contains(&Resolver::Topic(TopicKind::Worktrees))
    );
}

#[test]
fn the_ledger_looks_again_while_waiting_and_gives_up_only_when_connected() {
    let now = t0();
    let mut u = Unresolved::default();
    u.note(Affects::Sessions, "launch", now);
    assert_eq!(u.next_deadline(), Some(now + RECHECK_EVERY));
    assert_eq!(u.tick(now + RECHECK_EVERY / 2, true), Tick::default());
    let mut at = now;
    for _ in 0..MAX_RECHECKS {
        at += RECHECK_EVERY;
        let tick = u.tick(at, true);
        assert_eq!(tick.recheck, vec![Affects::Sessions]);
        assert!(tick.gave_up.is_empty());
    }
    // Disconnected: nothing to ask, nothing is released.
    at += RECHECK_EVERY;
    assert!(u.tick(at, false).gave_up.is_empty());
    assert!(u.blocks(Affects::Sessions));
    at += RECHECK_EVERY;
    let tick = u.tick(at, true);
    assert_eq!(tick.gave_up.len(), 1);
    assert!(u.is_empty());
}

#[test]
fn two_entries_for_one_surface_ask_once_per_tick() {
    let now = t0();
    let mut u = Unresolved::default();
    u.note(Affects::Git, "git commit", now);
    u.note(Affects::Git, "git push", now);
    let tick = u.tick(now + RECHECK_EVERY, true);
    assert_eq!(tick.recheck, vec![Affects::Git]);
}

// ---- the app's side: what the user sees and what is sent ---------------------

mod app_side {
    use super::*;
    use crate::actions::UiAction;
    use crate::app::reqs::ReqKind;
    use crate::app::{ConnState, PanelState, UiEvent};
    use crate::demo;
    use crate::net::{
        DaemonFeatures, GitFile, MutationError, NetEvent, PanelData, PanelPart, ViewBody,
    };
    use crate::theme::Theme;
    use std::time::Duration;

    fn app() -> App {
        let mut a = App::new(Theme::default(), true);
        a.update(UiEvent::Resized {
            width: 1600,
            height: 1000,
        });
        a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
        a.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
            views_v1: true,
            observer_readonly: true,
            sidebar_v1: true,
            git_index_v1: true,
            search_v1: true,
            ..Default::default()
        })));
        a.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
        a.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
        a.conn = ConnState::Connected;
        a.take_damage();
        a
    }

    fn lost() -> MutationError {
        MutationError::from_client(&thegn_client::ClientError::OutcomeUnknown {
            capability: thegn_client::api::route_path("git.sync").unwrap().into(),
        })
    }

    fn coded(code: &str) -> MutationError {
        MutationError {
            code: Some(code.into()),
            message: "m".into(),
        }
    }

    fn nets(fx: &[Effect]) -> Vec<&NetCmd> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Net(c) => Some(c),
                _ => None,
            })
            .collect()
    }

    fn toasts(a: &App) -> Vec<String> {
        a.surfaces
            .toasts
            .items()
            .iter()
            .map(|t| t.text.clone())
            .collect()
    }

    /// A push in flight, as the Changes panel sends it.
    fn pushing(a: &mut App) -> u64 {
        a.surfaces.git_busy = Some("push".into());
        a.surfaces.reqs.issue(ReqKind::Mutation)
    }

    fn panel_body(worktree: &str, rev: u64) -> NetEvent {
        NetEvent::View {
            topic: Topic::panel(worktree),
            epoch: 1,
            rev,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Panel(PanelPart::Whole(PanelData {
                git: Ok(Vec::<GitFile>::new()),
                index_tree: None,
                pr: Ok(None),
                ci: Ok(Vec::new()),
            })),
        }
    }

    #[test]
    fn a_lost_git_reply_says_so_rereads_and_keeps_every_control_off_until_the_panel_is_back() {
        let mut a = app();
        let req = pushing(&mut a);
        let fx = a.update(UiEvent::Net(NetEvent::GitResult {
            req,
            operation: "push".into(),
            result: Err(lost()),
        }));
        assert!(
            a.notice
                .as_deref()
                .is_some_and(|n| n.contains("outcome unknown — checking")),
            "{:?}",
            a.notice
        );
        assert!(
            nets(&fx).iter().any(|c| matches!(c, NetCmd::Refresh)),
            "the affected topics are re-read: {fx:?}"
        );
        assert!(
            !nets(&fx).iter().any(|c| matches!(
                c,
                NetCmd::GitSync { .. }
                    | NetCmd::GitCommit { .. }
                    | NetCmd::GitStage { .. }
                    | NetCmd::GitDiscard { .. }
            )),
            "a lost mutation is never sent again by itself: {fx:?}"
        );
        assert_eq!(
            a.surfaces.git_busy.as_deref(),
            Some("push"),
            "the buttons stay off"
        );
        assert!(a.unresolved.blocks(Affects::Git));
        // A second push is refused while it is unresolved.
        let again = a.update(UiEvent::Action(UiAction::GitFetch));
        assert!(
            !nets(&again)
                .iter()
                .any(|c| matches!(c, NetCmd::GitSync { .. })),
            "{again:?}"
        );
        // The refreshed panel settles it: controls back, the user told to verify.
        a.update(UiEvent::Net(panel_body("/w", 5)));
        assert_eq!(a.surfaces.git_busy, None);
        assert!(!a.unresolved.blocks(Affects::Git));
        assert!(
            toasts(&a)
                .iter()
                .any(|t| t.contains("git push: checked") && t.contains("verify")),
            "{:?}",
            toasts(&a)
        );
    }

    #[test]
    fn the_same_body_again_still_settles_it_because_it_is_the_daemons_current_word() {
        let mut a = app();
        let req = pushing(&mut a);
        a.update(UiEvent::Net(NetEvent::GitResult {
            req,
            operation: "push".into(),
            result: Err(lost()),
        }));
        // The store already holds this exact version: it changes nothing, and
        // it still ends the wait.
        a.update(UiEvent::Net(panel_body("/w", 3)));
        let second = a.surfaces.reqs.issue(ReqKind::Mutation);
        a.update(UiEvent::Net(NetEvent::GitResult {
            req: second,
            operation: "fetch".into(),
            result: Err(lost()),
        }));
        a.update(UiEvent::Net(panel_body("/w", 3)));
        assert!(!a.unresolved.blocks(Affects::Git));
    }

    #[test]
    fn a_silent_daemon_is_asked_again_and_a_disconnected_one_never_releases_the_controls() {
        let mut a = app();
        let req = pushing(&mut a);
        a.update(UiEvent::Net(NetEvent::GitResult {
            req,
            operation: "push".into(),
            result: Err(lost()),
        }));
        let base = a.now;
        // Not due yet: nothing.
        let fx = a.update_at(
            UiEvent::Deadline {
                now: base + Duration::from_secs(1),
            },
            base + Duration::from_secs(1),
            0,
        );
        assert!(nets(&fx).is_empty(), "{fx:?}");
        let mut at = base;
        for _ in 0..MAX_RECHECKS {
            at += RECHECK_EVERY;
            let fx = a.update_at(UiEvent::Deadline { now: at }, at, 0);
            assert!(
                nets(&fx).iter().any(|c| matches!(c, NetCmd::Refresh)),
                "asked again: {fx:?}"
            );
        }
        // Offline: nothing to ask, and nothing is released.
        a.conn = ConnState::Reconnecting("x".into());
        at += RECHECK_EVERY;
        a.update_at(UiEvent::Deadline { now: at }, at, 0);
        assert!(
            a.unresolved.blocks(Affects::Git),
            "the wait survives an outage"
        );
        assert_eq!(a.surfaces.git_busy.as_deref(), Some("push"));
        // Back and still silent: it says it could not confirm, and frees the controls.
        a.conn = ConnState::Connected;
        at += RECHECK_EVERY;
        a.update_at(UiEvent::Deadline { now: at }, at, 0);
        assert!(!a.unresolved.blocks(Affects::Git));
        assert_eq!(a.surfaces.git_busy, None);
        assert!(
            toasts(&a).iter().any(|t| t.contains("could not confirm")),
            "{:?}",
            toasts(&a)
        );
    }

    #[test]
    fn already_running_busy_and_gone_are_told_in_their_own_words_and_free_the_controls() {
        for (code, expect) in [
            ("in_progress", "already running"),
            ("rate_limited", "busy"),
            ("gone", "no longer exists"),
        ] {
            let mut a = app();
            let req = pushing(&mut a);
            let fx = a.update(UiEvent::Net(NetEvent::GitResult {
                req,
                operation: "push".into(),
                result: Err(coded(code)),
            }));
            assert_eq!(a.surfaces.git_busy, None, "{code}: the request is over");
            assert!(!a.unresolved.blocks(Affects::Git), "{code}");
            assert!(
                toasts(&a).iter().any(|t| t.contains(expect)),
                "{code}: {:?}",
                toasts(&a)
            );
            assert!(
                !nets(&fx)
                    .iter()
                    .any(|c| matches!(c, NetCmd::GitSync { .. })),
                "{code}: a mutation is never retried"
            );
            if code == "gone" {
                assert!(
                    nets(&fx).iter().any(|c| matches!(c, NetCmd::Refresh)),
                    "a vanished thing is refreshed away"
                );
            }
        }
    }

    #[test]
    fn an_ordinary_failure_keeps_its_old_treatment() {
        let mut a = app();
        let req = pushing(&mut a);
        a.update(UiEvent::Net(NetEvent::GitResult {
            req,
            operation: "push".into(),
            result: Err(MutationError::from("rejected: non-fast-forward")),
        }));
        assert_eq!(a.surfaces.git_busy, None);
        assert!(
            toasts(&a)
                .iter()
                .any(|t| t.contains("git push failed: rejected")),
            "{:?}",
            toasts(&a)
        );
    }

    #[test]
    fn a_lost_ci_reply_keeps_the_ci_controls_off_until_a_fresh_panel() {
        let mut a = app();
        let req = a.surfaces.reqs.issue(ReqKind::Ci);
        a.update(UiEvent::Net(NetEvent::CiResult {
            req,
            op: crate::net::CiOp::RerunAll,
            run_id: "9".into(),
            result: Err(lost()),
        }));
        assert!(a.unresolved.blocks(Affects::Ci));
        assert!(
            a.surfaces.reqs.accepts(ReqKind::Ci, req),
            "the request is still the awaited one"
        );
        a.update(UiEvent::Net(panel_body("/w", 9)));
        assert!(!a.unresolved.blocks(Affects::Ci));
        assert!(!a.surfaces.reqs.accepts(ReqKind::Ci, req), "released");
    }

    #[test]
    fn a_lost_launch_blocks_a_second_launch_until_the_roster_is_read() {
        let mut a = app();
        a.update(UiEvent::Net(NetEvent::OutcomeUnknown {
            affects: Affects::Sessions,
            what: "launch".into(),
        }));
        assert!(
            a.outcome_blocks(Affects::Sessions),
            "the picker would refuse"
        );
        assert!(
            toasts(&a)
                .iter()
                .any(|t| t.contains("still checking the last session")),
            "{:?}",
            toasts(&a)
        );
        a.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
        assert!(!a.outcome_blocks(Affects::Sessions));
    }

    #[test]
    fn a_driver_announcement_works_for_the_text_only_channels_and_is_noted_once() {
        let mut a = app();
        for _ in 0..2 {
            let fx = a.update(UiEvent::Net(NetEvent::OutcomeUnknown {
                affects: Affects::Notifications,
                what: "mark read".into(),
            }));
            let refreshes = nets(&fx)
                .iter()
                .filter(|c| matches!(c, NetCmd::Refresh))
                .count();
            assert!(refreshes <= 1, "{fx:?}");
        }
        assert_eq!(
            toasts(&a)
                .iter()
                .filter(|t| t.contains("mark read: outcome unknown"))
                .count(),
            1,
            "{:?}",
            toasts(&a)
        );
        a.update(UiEvent::Net(NetEvent::View {
            topic: Topic::Notifications,
            epoch: 1,
            rev: 2,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Notifications(Default::default()),
        }));
        assert!(!a.unresolved.blocks(Affects::Notifications));
    }

    #[test]
    fn a_throttled_read_shows_a_countdown_in_the_status_line() {
        let mut a = app();
        a.update(UiEvent::Net(NetEvent::Throttled {
            what: "search".into(),
            retry_in_ms: 2_000,
            attempt: 1,
        }));
        let n = a.notice.clone().unwrap();
        assert!(
            n.contains("search") && n.contains("retrying in 2s") && n.contains("try 1 of 3"),
            "{n}"
        );
        a.update(UiEvent::Net(NetEvent::Throttled {
            what: "search".into(),
            retry_in_ms: 400,
            attempt: 1,
        }));
        assert!(
            a.notice.clone().unwrap().contains("retrying in 1s"),
            "a sub-second wait reads as 1s"
        );
        a.update(UiEvent::Net(NetEvent::Throttled {
            what: "search".into(),
            retry_in_ms: 0,
            attempt: 1,
        }));
        assert_eq!(a.notice, None, "the countdown goes away when the wait ends");
        // Something newer in the status line is left alone.
        a.update(UiEvent::Net(NetEvent::Throttled {
            what: "search".into(),
            retry_in_ms: 900,
            attempt: 2,
        }));
        a.update(UiEvent::Net(NetEvent::Notice(
            "daemon: something else".into(),
        )));
        a.update(UiEvent::Net(NetEvent::Throttled {
            what: "search".into(),
            retry_in_ms: 0,
            attempt: 2,
        }));
        assert_eq!(a.notice.as_deref(), Some("daemon: something else"));
    }

    // ---- an unreadable body ----------------------------------------------------

    fn malformed(topic: Topic, rev: u64) -> NetEvent {
        NetEvent::View {
            topic,
            epoch: 1,
            rev,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Malformed,
        }
    }

    #[test]
    fn an_unreadable_overlay_topic_says_so_instead_of_loading_and_is_told_once() {
        let mut a = app();
        a.update(UiEvent::Net(malformed(Topic::Pipeline, 1)));
        assert!(a.topic_unreadable("pipeline"));
        assert_eq!(
            a.topic_refusal("pipeline"),
            None,
            "it was not refused: it was sent in a shape this build cannot read"
        );
        let told = |a: &App| {
            a.surfaces
                .toasts
                .items()
                .iter()
                .filter(|t| t.text.contains("could not be read"))
                .map(|t| t.count as usize)
                .sum::<usize>()
        };
        assert_eq!(told(&a), 1);
        // The same marker again (a retry that got the same body) is not news.
        a.update(UiEvent::Net(malformed(Topic::Pipeline, 1)));
        a.update(UiEvent::Net(malformed(Topic::Pipeline, 2)));
        assert_eq!(told(&a), 1, "once per topic until a readable body arrives");
        // A readable body clears it, and a later failure is news again.
        a.update(UiEvent::Net(NetEvent::View {
            topic: Topic::Pipeline,
            epoch: 1,
            rev: 3,
            stale: None,
            stale_since_ms: None,
            body: ViewBody::Pipeline(Default::default()),
        }));
        assert!(!a.topic_unreadable("pipeline"));
        a.update(UiEvent::Net(malformed(Topic::Pipeline, 4)));
        assert_eq!(told(&a), 2);
    }

    #[test]
    fn an_unreadable_panel_keeps_the_last_good_copy_dimmed_and_marks_the_worktree() {
        let mut a = app();
        let wt = a.panel_worktree().expect("a worktree is shown");
        a.update(UiEvent::Net(panel_body(&wt, 1)));
        assert!(matches!(a.panel.get(&wt), Some(PanelState::Ready(_))));
        assert!(!a.panel_unreadable(&wt));
        a.update(UiEvent::Net(malformed(Topic::panel(&wt), 2)));
        assert!(a.panel_unreadable(&wt));
        assert!(
            a.panel_stale(&wt).is_some(),
            "the stale rules draw what was held, dimmed"
        );
        assert!(
            matches!(a.panel.get(&wt), Some(PanelState::Ready(_))),
            "still the last readable copy"
        );
        a.update(UiEvent::Net(panel_body(&wt, 3)));
        assert!(!a.panel_unreadable(&wt));
    }
}
