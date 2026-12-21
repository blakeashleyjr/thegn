//! Attach-on-open: a worktree tab's missing panes open onto the worktree's
//! LIVE daemon agent sessions instead of blank shells (THE-85).
//!
//! # Why this exists
//!
//! `thegn session open --agent <role> --worktree W` opens a headless daemon
//! session whose `SessionInfo.worktree` carries the worktree path. The
//! compositor knew nothing of it: opening that worktree spawned a fresh login
//! shell per missing leaf (the "blank tab where my running agent should be"
//! bug), and the session stayed invisible until a manual `thegn attach`. The
//! warm-reattach branch of `materialize_with_specs` only covers sessions a
//! pane has *persisted* (`pane_sessions`) — a CLI-opened session has no such
//! record, which is the only reason it was invisible.
//!
//! # The door it reuses
//!
//! There is exactly ONE way a daemon session becomes a pane:
//! `crate::panes::Panes::spawn_daemon_backed` with `attach = Some(session)`.
//! The probe here rides the existing spec pipeline: the off-loop workers
//! (materialize + prewarm) list the daemon's sessions beside the launch-spec
//! resolve they already own and ship the live targets on the same
//! `SpecBatch`; the loop-side drain plans them onto the tab's missing leaves
//! and `materialize_with_specs` attaches through that one door — so an
//! attached pane is byte-for-byte an ordinary daemon pane (same relay, same
//! reconnect ladder, same `SessionFallback` degrade). Surplus sessions (more
//! live agents than missing leaves) graft in as splits via
//! `super::adopt::graft` — the `--adopt` mechanism — capped at the per-tab
//! pane limit, with the overflow named in the status line rather than
//! silently dropped.
//!
//! Everything side-effecting lives in the workers and the drain; this
//! module's decision logic ([`live_for_worktree`], [`recorded_daemon_sessions`],
//! [`plan`]) is pure and unit-tested.

use crate::compositor::Rect;
use crate::panes::Panes;
use crate::session::Session;
use thegn_svc::control::SessionInfo;

/// Per-tab pane cap — the single source the run.rs new-pane/split handlers'
/// local `MAX_PANES` consts alias, so this budget and those guards can never
/// drift: surplus grafts cannot crowd a tab past the same limit they enforce.
pub(crate) const MAX_PANES_PER_TAB: usize = 16;

/// Whole-probe budget (connect + sessions RPC). The materialize/prewarm
/// workers `block_on` this probe; a daemon that accepts but never answers
/// must not stall a tab's materialize forever — shells are the fallback.
pub(crate) const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// One live daemon session worth attaching to: the session id for the
/// `ExecOpen::Attach` door, and the program the daemon recorded at open (the
/// agent's name) for the pane label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttachTarget {
    pub session: String,
    pub program: String,
}

/// The attach decision for one batch: which live session takes which missing
/// leaf, and which ones split in after materialize.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttachPlan {
    /// `(leaf id, target)` — rides into `materialize_with_specs`, which
    /// attaches through the leaf's normal daemon branch.
    pub assignments: Vec<(u32, AttachTarget)>,
    /// Beyond the missing leaves, within the split budget: grafted in as
    /// splits after materialize, newest first.
    pub surplus: Vec<AttachTarget>,
}

/// Live (un-exited, not already shown) daemon sessions for ONE worktree,
/// newest first. Pure.
///
/// `shown` is every daemon session id a pane of this compositor is already
/// displaying — the `AlreadyShown` rule (`super::adopt`): a session is never
/// attached twice. The workers probe with an empty `shown` (they cannot see
/// this process's panes); the drain-side plan re-dedups against
/// `panes.table` before planning.
pub(crate) fn live_for_worktree(
    sessions: &[SessionInfo],
    worktree: &str,
    shown: &[String],
) -> Vec<AttachTarget> {
    let mut rows: Vec<&SessionInfo> = sessions
        .iter()
        // Tombstones (finished sessions held readable for their roster) are
        // not attachable: `exited_at_ms` set means the child is gone.
        .filter(|s| s.exited_at_ms.is_none())
        // Compare as paths, not strings: the CLI records `--worktree` as typed,
        // so `/wt/a/` (shell completion's trailing slash) or `/wt//a` must
        // still match the group's `/wt/a`. `Path` equality compares
        // components, which ignores redundant separators and a trailing `/`.
        .filter(|s| {
            s.worktree
                .as_deref()
                .is_some_and(|w| std::path::Path::new(w) == std::path::Path::new(worktree))
        })
        .filter(|s| !shown.contains(&s.id))
        .collect();
    // Newest first: the most recent session is the one most likely still
    // streaming, so it wins the primary leaf. Stable sort — equal timestamps
    // keep the daemon's roster order.
    rows.sort_by_key(|s| std::cmp::Reverse(s.created_at_ms));
    rows.into_iter()
        .map(|s| AttachTarget {
            session: s.id.clone(),
            program: s.program.clone(),
        })
        .collect()
}

/// Daemon session ids the session model holds a persisted record for — a
/// `pane_sessions` entry with `provider = "daemon"` whose key is a leaf
/// still in its tab's tree. Materialize reattaches each such session onto its
/// recorded leaf (the warm-reattach contract), so it is NOT headless and must
/// stay out of the attach pool: the probe lists every live session of the
/// worktree, and a tab's own persisted session used to sail through the
/// drain-side `shown` dedup (no pane shows it YET), land in the surplus, and
/// come back as a second pane beside the leaf that reattached it — THE-2683's
/// restored single-pane tab with an extra pane and a different split. Stale
/// records (keyed by a leaf no longer in the tree, e.g. after a pane close)
/// do not filter: the session is headless from the compositor's view and
/// stays adoptable. Pure.
pub(crate) fn recorded_daemon_sessions(session: &Session) -> Vec<String> {
    let mut out = Vec::new();
    for g in &session.worktrees {
        for tab in &g.tabs {
            let ids = tab.center.pane_ids();
            for (id, ps) in &tab.pane_sessions {
                if ps.provider == "daemon" && ids.contains(id) {
                    out.push(ps.session.clone());
                }
            }
        }
    }
    out
}

/// Zip the newest targets onto the missing leaves, in order; the rest are
/// surplus, capped at `max_new_panes` — how many panes the attach may still
/// ADD beyond the tab's post-materialize tree. The caller passes the tab's
/// remaining headroom under [`MAX_PANES_PER_TAB`], so
/// `existing + assignments + surplus <= MAX_PANES_PER_TAB` holds (assignments
/// ride leaves the tree already counts). Pure.
pub(crate) fn plan(leaves: &[u32], targets: Vec<AttachTarget>, max_new_panes: usize) -> AttachPlan {
    let take = leaves.len().min(targets.len());
    let assignments = leaves
        .iter()
        .zip(targets.iter())
        .map(|(leaf, t)| (*leaf, t.clone()))
        .collect();
    let mut surplus: Vec<AttachTarget> = targets.into_iter().skip(take).collect();
    surplus.truncate(max_new_panes);
    AttachPlan {
        assignments,
        surplus,
    }
}

/// Probe the daemon for `worktree`'s live sessions. **Connect-only** —
/// `crate::daemon::client::connect_daemon`, never `ensure_daemon`: asking a
/// question must not spawn a daemon as a side effect. Any failure (no daemon,
/// socket error, a session list that won't decode) yields an empty vec —
/// fresh shells are the honest fallback; logged at debug.
///
/// The whole exchange is bounded by [`PROBE_TIMEOUT`]: the spec workers block
/// on this probe, and a daemon that accepts but never answers (wedged event
/// loop, locked DB) must degrade to shells — the same honest fallback as a
/// dead daemon — instead of stalling the tab's materialize forever.
///
/// The spec workers call this off-loop inside the ambient runtime:
/// `handle.block_on(probe(...))` from their `spawn_blocking` closure.
pub(crate) async fn probe(
    dcfg: &thegn_core::config::DaemonConfig,
    control_addr: Option<thegn_svc::control::client::ControlAddr>,
    worktree: &str,
    shown: Vec<String>,
) -> Vec<AttachTarget> {
    // Generous for a local unix RPC — the same order as `ensure_daemon`'s 3s
    // health-poll budget — because a cold daemon under load still beats
    // spawning shells the user will immediately replace.
    match tokio::time::timeout(PROBE_TIMEOUT, async {
        let client = if let Some(addr) = control_addr {
            let client = thegn_svc::control::client::ControlClient::new(addr);
            if client.health().await.is_err() {
                return Vec::new();
            }
            Some(client)
        } else {
            crate::daemon::client::connect_daemon(dcfg).await
        };
        let Some(client) = client else {
            tracing::debug!(
                target: "thegn::daemon",
                worktree = %worktree,
                "attach probe: no live daemon; worktree opens on fresh shells"
            );
            return Vec::new();
        };
        match client.sessions().await {
            Ok(sessions) => live_for_worktree(&sessions, worktree, &shown),
            Err(e) => {
                tracing::debug!(
                    target: "thegn::daemon",
                    worktree = %worktree,
                    "attach probe failed; worktree opens on fresh shells: {e}"
                );
                Vec::new()
            }
        }
    })
    .await
    {
        Ok(targets) => targets,
        Err(_) => {
            tracing::debug!(
                target: "thegn::daemon",
                worktree = %worktree,
                "attach probe timed out after {PROBE_TIMEOUT:?}; worktree opens on fresh shells"
            );
            Vec::new()
        }
    }
}

/// Graft the plan's surplus sessions into tab `(gi, ti)` as splits, newest
/// first — `super::adopt::graft`, the `--adopt` mechanism, reused so the
/// split is again an ordinary daemon pane. Labeled with the agent program the
/// daemon recorded at open, not the fallback shell the graft's spec argv
/// names. Returns how many landed.
///
/// Surplus grafts never take focus: they land asynchronously, after the
/// worktree has opened and the user may already be typing in its primary
/// pane, so the tab's focused pane is kept (THE-3462).
pub(crate) fn graft_surplus(
    surplus: &[AttachTarget],
    gi: usize,
    ti: usize,
    session: &mut Session,
    panes: &mut Panes,
    cfg: &thegn_core::config::Config,
    center: Rect,
) -> usize {
    let mut landed = 0usize;
    for target in surplus {
        if super::adopt::graft(
            &target.session,
            gi,
            ti,
            session,
            panes,
            cfg,
            center,
            Some(&target.program),
            false,
        ) {
            landed += 1;
        }
    }
    landed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sess(id: &str, wt: &str, created_ms: i64) -> SessionInfo {
        SessionInfo {
            id: id.to_string(),
            worktree: Some(wt.to_string()),
            program: "claude".into(),
            created_at_ms: created_ms,
            ..Default::default()
        }
    }

    fn ids(targets: &[AttachTarget]) -> Vec<&str> {
        targets.iter().map(|t| t.session.as_str()).collect()
    }

    #[test]
    fn only_live_sessions_of_the_named_worktree_survive() {
        let mut exited = sess("exited", "/wt/a", 2_000);
        exited.exited_at_ms = Some(4_000);
        let sessions = vec![
            sess("live", "/wt/a", 1_000),
            exited,
            sess("other-wt", "/wt/b", 3_000),
        ];
        assert_eq!(
            ids(&live_for_worktree(&sessions, "/wt/a", &[])),
            vec!["live"],
            "tombstones and other worktrees' sessions are not attachable"
        );
    }

    #[test]
    fn worktree_spelling_differences_still_match() {
        // `thegn session open --worktree /wt/a/` records the path as typed;
        // the group's path has no trailing slash. The session must still
        // attach instead of staying invisible behind a fresh shell.
        let sessions = vec![
            sess("slash", "/wt/a/", 2_000),
            sess("double", "/wt//a", 1_000),
            sess("sibling", "/wt/ab", 3_000),
        ];
        assert_eq!(
            ids(&live_for_worktree(&sessions, "/wt/a", &[])),
            vec!["slash", "double"],
            "path spelling must not hide a live session; a sibling prefix must not match"
        );
    }

    #[test]
    fn newest_session_first() {
        let sessions = vec![
            sess("older", "/wt/a", 1_000),
            sess("newest", "/wt/a", 9_000),
            sess("middle", "/wt/a", 5_000),
        ];
        assert_eq!(
            ids(&live_for_worktree(&sessions, "/wt/a", &[])),
            vec!["newest", "middle", "older"],
            "the most recent session wins the primary leaf"
        );
    }

    #[test]
    fn already_shown_sessions_are_not_attached_twice() {
        let sessions = vec![
            sess("shown", "/wt/a", 1_000),
            sess("hidden", "/wt/a", 2_000),
        ];
        assert_eq!(
            ids(&live_for_worktree(
                &sessions,
                "/wt/a",
                &["shown".to_string()]
            )),
            vec!["hidden"],
            "the AlreadyShown rule"
        );
    }

    #[test]
    fn surplus_grafts_keep_the_live_focused_pane_selected() {
        use crate::session::{GroupKind, Session, WorktreeGroup};

        let mut session = Session {
            id: "s1".into(),
            worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "")],
            active: 0,
        };
        let (pane_tx, _pane_rx) = tokio::sync::mpsc::channel::<crate::pane::PaneEvent>(16);
        let mut panes = Panes::new(pane_tx);
        let mut daemon_cfg = thegn_core::config::Config::default().daemon;
        daemon_cfg.enabled = true;
        panes.set_daemon_config(daemon_cfg);
        panes.set_test_daemon_spawn(|panes, sid| {
            let sid = sid.ok_or_else(|| anyhow::anyhow!("attach target missing"))?;
            Ok(panes.insert_test_daemon_pane(sid.to_string()))
        });
        let typing = panes.insert_test_daemon_pane("user-shell".into());
        let tab = &mut session.worktrees[0].tabs[0];
        tab.center = crate::center::CenterTree::Leaf(typing);
        tab.focused_pane = typing;

        let landed = graft_surplus(
            &[AttachTarget {
                session: "surplus-agent".into(),
                program: "claude".into(),
            }],
            0,
            0,
            &mut session,
            &mut panes,
            &thegn_core::config::Config::default(),
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );

        assert_eq!(landed, 1, "the surplus daemon session is grafted");
        let tab = &session.worktrees[0].tabs[0];
        assert_eq!(tab.center.pane_ids().len(), 2);
        assert_eq!(
            tab.focused_pane, typing,
            "surplus attachment keeps user focus"
        );
    }

    #[test]
    fn recorded_daemon_sessions_name_live_leaves_only() {
        use crate::session::{GroupKind, ProviderSession, Session, WorktreeGroup};

        let mut session = Session {
            id: "s1".into(),
            worktrees: vec![WorktreeGroup::new("app/home", GroupKind::Home, "")],
            active: 0,
        };
        let daemon_session = |session: &str| ProviderSession {
            provider: "daemon".into(),
            id: "local".into(),
            session: session.into(),
        };
        {
            let tab = &mut session.worktrees[0].tabs[0];
            tab.center = crate::center::CenterTree::Leaf(7);
            tab.focused_pane = 7;
            tab.pane_sessions.insert(7, daemon_session("warm"));
            // Keyed by a leaf that is no longer in the tree: a stale record
            // must not filter — its session is headless from the
            // compositor's view and stays adoptable.
            tab.pane_sessions.insert(9, daemon_session("stale"));
        }
        let gi = session.worktrees[0].add_tab();
        session.worktrees[0].tabs[gi].center = crate::center::CenterTree::Leaf(8);
        // A remote provider record on a live leaf is not a daemon session.
        session.worktrees[0].tabs[gi].pane_sessions.insert(
            8,
            ProviderSession {
                provider: "sprites".into(),
                id: "sandbox-1".into(),
                session: "remote".into(),
            },
        );
        assert_eq!(
            recorded_daemon_sessions(&session),
            vec!["warm"],
            "only daemon records whose key is a live leaf are claimed"
        );
    }

    #[test]
    fn recorded_daemon_sessions_span_every_group_and_tab() {
        use crate::session::{GroupKind, ProviderSession, Session, WorktreeGroup};

        let mut session = Session {
            id: "s1".into(),
            worktrees: vec![
                WorktreeGroup::new("app/home", GroupKind::Home, ""),
                WorktreeGroup::new("app/feat", GroupKind::Branch, "/wt/feat"),
            ],
            active: 0,
        };
        for (gi, leaf, sid) in [(0usize, 11u32, "home"), (1, 12, "neighbor-tab")] {
            let tab = &mut session.worktrees[gi].tabs[0];
            tab.center = crate::center::CenterTree::Leaf(leaf);
            tab.pane_sessions.insert(
                leaf,
                ProviderSession {
                    provider: "daemon".into(),
                    id: "local".into(),
                    session: sid.into(),
                },
            );
        }
        assert_eq!(
            recorded_daemon_sessions(&session),
            vec!["home", "neighbor-tab"],
            "a neighboring group's recorded session reattaches when its tab \
             materializes, so it must leave the attach pool too"
        );
    }

    #[test]
    fn plan_assigns_newest_target_to_the_first_leaf() {
        // Targets arrive newest-first from `live_for_worktree`; the plan zips
        // them onto the leaves in order.
        let targets = vec![
            AttachTarget {
                session: "t0".into(),
                program: "pi".into(),
            },
            AttachTarget {
                session: "t1".into(),
                program: "pi".into(),
            },
        ];
        let plan = plan(&[7u32, 9], targets, 16);
        assert_eq!(plan.assignments.len(), 2, "one target per missing leaf");
        assert_eq!(plan.assignments[0].0, 7, "newest target → first leaf");
        assert_eq!(plan.assignments[0].1.session, "t0");
        assert_eq!(plan.assignments[1].0, 9);
        assert!(plan.surplus.is_empty(), "no targets left over");
    }

    #[test]
    fn plan_caps_surplus_at_the_pane_budget() {
        let targets: Vec<AttachTarget> = (0..5)
            .map(|i| AttachTarget {
                session: format!("t{i}"),
                program: "pi".into(),
            })
            .collect();
        // One missing leaf, budget for two NEW panes: the newest takes the
        // leaf, exactly `max_new_panes` more split in, the overflow is the
        // caller's to name in the status line.
        let plan = plan(&[3u32], targets, 2);
        assert_eq!(plan.assignments.len(), 1);
        assert_eq!(plan.assignments[0].1.session, "t0");
        assert_eq!(
            ids(&plan.surplus),
            vec!["t1", "t2"],
            "surplus is newest-first and truncated to the budget"
        );
    }

    #[test]
    fn plan_handles_empty_leaves_and_empty_targets() {
        // No missing leaves: everything is surplus (within budget).
        let no_leaves = plan(
            &[],
            vec![AttachTarget {
                session: "t0".into(),
                program: "pi".into(),
            }],
            3,
        );
        assert!(no_leaves.assignments.is_empty());
        assert_eq!(ids(&no_leaves.surplus), vec!["t0"]);
        // No targets: nothing to do.
        let no_targets = plan(&[1u32, 2], Vec::new(), 3);
        assert!(no_targets.assignments.is_empty() && no_targets.surplus.is_empty());
        // Zero budget: the primary leaf still gets the newest session; no
        // splits.
        let no_budget = plan(
            &[1u32],
            vec![AttachTarget {
                session: "t0".into(),
                program: "pi".into(),
            }],
            0,
        );
        assert_eq!(no_budget.assignments.len(), 1);
        assert!(no_budget.surplus.is_empty());
    }

    #[test]
    fn probe_without_a_live_daemon_degrades_to_empty_via_worker_block_on() {
        // Pins BOTH the degrade contract (no daemon ⇒ no targets, shells are
        // the honest fallback) and the production call shape: the spec
        // workers are `spawn_blocking` threads that `Handle::block_on` the
        // loop's handle (main.rs's multi-thread runtime keeps driving IO
        // while they wait). A runtime-shape regression surfaces here instead
        // of as a hung materialize worker.
        let targets = probe_against(ProbeSocket::None, "/wt/nowhere");
        assert!(targets.is_empty(), "no daemon ⇒ no attach targets");
    }

    /// Socket setups the probe tests run against.
    enum ProbeSocket {
        /// No daemon at all (no registry row, no socket).
        None,
        /// A unix socket that ACCEPTS and never answers — the wedged-daemon
        /// shape that must hit the probe timeout, not hang the worker.
        Silent,
    }

    /// Run `probe` exactly as the spec workers do (spawn_blocking thread,
    /// `Handle::block_on`) against `socket`, with an isolated
    /// `XDG_STATE_HOME` so registry discovery finds nothing.
    fn probe_against(socket: ProbeSocket, worktree: &str) -> Vec<AttachTarget> {
        let _state = crate::testenv::IsolatedState::new();
        let mut dcfg = thegn_core::config::DaemonConfig::default();
        let listener = match socket {
            ProbeSocket::None => None,
            ProbeSocket::Silent => {
                // Accept connections, answer nothing: `send_request` writes
                // its request and waits forever — the exact shape the probe
                // timeout exists to bound. Keep its parent owner-only so the
                // client-side IPC policy reaches the listener even when the
                // system temp directory is shared.
                let socket_dir = tempfile::Builder::new().prefix("wta").tempdir().unwrap();
                let path = socket_dir.path().join("daemon.sock");
                crate::platform::test_spawn_silent_socket(&path).unwrap();
                dcfg.socket = path.to_string_lossy().into_owned();
                Some(socket_dir)
            }
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .unwrap();
        let handle = rt.handle().clone();
        let worktree = worktree.to_string();
        let started = std::time::Instant::now();
        let targets = rt.block_on(async move {
            tokio::task::spawn_blocking(move || {
                handle.block_on(probe(&dcfg, None, &worktree, Vec::new()))
            })
            .await
            .unwrap()
        });
        if listener.is_some() {
            let elapsed = started.elapsed();
            assert!(
                elapsed >= PROBE_TIMEOUT,
                "a silent daemon must exhaust the probe budget, returned after {elapsed:?}"
            );
            assert!(
                elapsed < PROBE_TIMEOUT + std::time::Duration::from_secs(10),
                "the probe must BOUND the wait, not hang: {elapsed:?}"
            );
        }
        drop(listener);
        targets
    }

    #[test]
    fn silent_daemon_hits_the_probe_timeout_instead_of_hanging_the_worker() {
        if !crate::platform::test_unix_socket_supported() {
            return;
        }
        // The workers block on the probe: a daemon that accepts but never
        // replies (wedged loop, locked DB) must degrade to shells within
        // PROBE_TIMEOUT — the tab-open path has no other fallback once the
        // worker is stuck. Mirrors the wedged-accept shape rather than
        // mocking it, so the timeout covers the real connect+request path.
        let targets = probe_against(ProbeSocket::Silent, "/wt/a");
        assert!(targets.is_empty(), "timeout ⇒ no targets, shells win");
    }
}
