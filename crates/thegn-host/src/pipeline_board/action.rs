//! The two things the board cannot do for itself: sample the roster (off the
//! loop, because `Db` is not `Send` and a table read is I/O) and resolve a row
//! into somewhere the compositor can actually land.
//!
//! Both were the monitor's when the board was one of its tabs; they moved here
//! whole when the board became its own surface.

use termwiz::terminal::TerminalWaker;

use super::PipelineJump;

/// Sample the agent-dispatch roster off the loop and deliver it as
/// `crate::hydrate::RefreshKind::Dispatches`.
///
/// Off-thread because `Db` is not `Send` and a table read is I/O — neither
/// belongs on the event loop. **Adds no wake source**: it is a one-shot task
/// that pulses the existing `TerminalWaker` once and exits, so the 0%-idle
/// contract is untouched whether the board is open or shut. Background QoS —
/// a board refresh is housekeeping, not the interactive path.
pub fn spawn_dispatch_sample(
    refresh_tx: &tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: &TerminalWaker,
    stage_order: Vec<String>,
    generation: u64,
) {
    let waker = waker.clone();
    spawn_dispatch_sample_with(
        refresh_tx,
        stage_order,
        generation,
        || {
            // A failed open/read is a typed failure, never an empty roster: the
            // loop keeps the last known-good rows and marks them stale.
            thegn_core::db::Db::open()
                .map_err(|e| format!("open: {e}"))
                .and_then(|db| read_roster(&db))
        },
        move || {
            if let Err(e) = waker.wake() {
                // Best-effort by nature — a lost pulse only means the board
                // repaints on the loop's next wake — but logged rather than
                // dropped on the floor, so a waker that has stopped working is
                // discoverable instead of reading as "the roster never moves".
                tracing::debug!(target: "thegn::pipeline", "board sample waker pulse failed: {e}");
            }
        },
    );
}

fn spawn_dispatch_sample_with<R, W>(
    refresh_tx: &tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    stage_order: Vec<String>,
    generation: u64,
    sample_roster: R,
    wake: W,
) where
    R: FnOnce() -> Result<(Vec<thegn_core::issue::AgentDispatch>, bool), String> + Send + 'static,
    W: FnOnce() + Send + 'static,
{
    let tx = refresh_tx.clone();
    tokio::task::spawn_blocking(move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let rows = std::panic::catch_unwind(std::panic::AssertUnwindSafe(sample_roster))
            .unwrap_or_else(|panic| Err(format!("sample panicked: {}", panic_message(&*panic))));
        let at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        let sample = crate::monitor_pipeline::RosterSample {
            generation,
            at_ms,
            result: rows.map(
                |(rows, truncated)| crate::monitor_pipeline::DispatchRoster {
                    rows,
                    truncated,
                    stage_order,
                    stale: None,
                },
            ),
        };
        if tx
            .send(crate::hydrate::RefreshKind::Dispatches(Box::new(sample)))
            .is_ok()
        {
            wake();
        }
    });
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload")
}

fn read_roster(
    db: &thegn_core::db::Db,
) -> Result<(Vec<thegn_core::issue::AgentDispatch>, bool), String> {
    let (mut rows, truncated) = db
        .list_dispatch_roster_window(
            thegn_core::db::Db::ROSTER_ACTIVE_LIMIT,
            thegn_core::db::Db::ROSTER_HISTORY_LIMIT,
        )
        .map_err(|e| format!("read: {e}"))?;
    for row in &mut rows {
        if let Ok(notes) = db.newest_dispatch_notes(row.id, None, 20)
            && let Some(backend) = notes.iter().rev().find_map(|note| {
                note.text
                    .strip_prefix("backend selected: ")
                    .map(str::to_owned)
            })
        {
            let attribution = format!("backend selected: {backend}");
            row.note = Some(match row.note.take() {
                Some(note) if !note.is_empty() => format!("{note}\n{attribution}"),
                _ => attribution,
            });
        }
    }
    Ok((rows, truncated))
}

/// Resolve a board-row jump into a sidebar row target.
///
/// Two tiers, in this order:
///
/// 1. **A live sidebar row** for the worktree. Reusing the sidebar's own rows as
///    the routing table (the `handlers::attention::next_target` precedent) lands
///    the worktree exactly where `↵` on its sidebar row would, cross-workspace
///    case included.
/// 2. **The registered-but-not-open case.** A worktree thegn knows about whose
///    workspace this instance has never opened has no sidebar row to answer for
///    it — but `FrameModel::sidebar_db_worktrees` knows where it lives, and the
///    dormant-workspace switch target synthesized from it
///    (`sidebar::worktree_groups`) flows through the same
///    `handlers::sidebar_activate::activate_row_target` door. Without this tier
///    the board could only report "no open worktree for …" about a worktree it
///    was perfectly able to open.
///
/// `None` only when both miss (the worktree was deleted under the board, or was
/// never registered); the caller says so rather than doing nothing silently.
///
/// Pane-level focus (jumping to the *session* running the stage, not just its
/// worktree) is phase 2: `PipelineJump::session` is carried for it and
/// deliberately unused here.
pub fn pipeline_target(
    jump: &PipelineJump,
    model: &crate::chrome::FrameModel,
) -> Option<crate::sidebar::RowTarget> {
    let live = model
        .sidebar_rows
        .iter()
        .find(|r| {
            r.kind.is_worktree()
                && r.worktree_path.as_deref() == Some(jump.worktree.as_str())
                && r.tab_target.is_some()
        })
        .and_then(|r| r.tab_target.clone());
    if live.is_some() {
        return live;
    }
    model
        .sidebar_db_worktrees
        .iter()
        .find(|w| w.path == jump.worktree)
        .map(|w| crate::sidebar::RowTarget::Workspace {
            repo_path: w.repo_path.clone(),
            group: Some(w.tab_name.clone()),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome::FrameModel;
    use crate::sidebar::{DbWorktree, RowKind, RowTarget, SidebarRow};
    use thegn_core::store::NotificationStore;

    fn jump(path: &str) -> PipelineJump {
        PipelineJump {
            worktree: path.into(),
            session: Some("s-1".into()),
        }
    }

    fn db_row(path: &str) -> DbWorktree {
        DbWorktree {
            slug: "app".into(),
            branch: "feat".into(),
            repo_path: "/repo/app".into(),
            tab_name: "app/feat".into(),
            path: path.into(),
            folder_id: None,
            sandbox_backend: None,
            env_name: None,
            env_degraded: false,
            sandbox_profile: None,
            external: false,
            folder_gone: false,
        }
    }

    #[test]
    fn tier_one_resolves_a_live_worktree_row_to_its_tab_target() {
        let mut model = FrameModel::default();
        model.sidebar_rows.push(SidebarRow {
            folder_gone: false,
            worktree_path: Some("/wt/a".into()),
            tab_target: Some(RowTarget::Tab(2, 1)),
            ..SidebarRow::base(RowKind::Worktree, 1, "a", "app")
        });
        assert_eq!(
            pipeline_target(&jump("/wt/a"), &model),
            Some(RowTarget::Tab(2, 1))
        );
    }

    #[test]
    fn tier_one_resolves_a_live_pipeline_leaf_to_its_tab_target() {
        let mut model = FrameModel::default();
        model.sidebar_rows.push(SidebarRow {
            folder_gone: false,
            worktree_path: Some("/wt/pipeline".into()),
            tab_target: Some(RowTarget::Tab(4, 2)),
            ..SidebarRow::base(RowKind::PipelineWorktree, 3, "pipeline", "app")
        });
        assert_eq!(
            pipeline_target(&jump("/wt/pipeline"), &model),
            Some(RowTarget::Tab(4, 2))
        );
    }

    #[test]
    fn tier_two_opens_a_registered_worktree_that_has_no_row_yet() {
        // The gap this tier closes: a worktree in a workspace this instance has
        // never opened. It has no sidebar row, so tier 1 misses — but thegn
        // knows exactly where it is, and the dormant-workspace switch is a real
        // target, so the board opens it instead of reporting a miss.
        let mut model = FrameModel::default();
        model.sidebar_db_worktrees.push(db_row("/wt/dormant"));
        assert_eq!(
            pipeline_target(&jump("/wt/dormant"), &model),
            Some(RowTarget::Workspace {
                repo_path: "/repo/app".into(),
                group: Some("app/feat".into()),
            })
        );
    }

    #[test]
    fn tier_one_wins_when_the_worktree_is_both_open_and_registered() {
        // Every worktree with a live row is ALSO in the DB list; landing on the
        // open tab must beat re-switching to its workspace.
        let mut model = FrameModel::default();
        model.sidebar_rows.push(SidebarRow {
            folder_gone: false,
            worktree_path: Some("/wt/a".into()),
            tab_target: Some(RowTarget::Tab(2, 1)),
            ..SidebarRow::base(RowKind::Worktree, 1, "a", "app")
        });
        model.sidebar_db_worktrees.push(db_row("/wt/a"));
        assert_eq!(
            pipeline_target(&jump("/wt/a"), &model),
            Some(RowTarget::Tab(2, 1))
        );
    }

    #[test]
    fn both_tiers_missing_resolves_to_nothing() {
        let mut model = FrameModel::default();
        // Right path, but no target to land on (a collapsed-parent placeholder)
        // and no DB row either.
        model.sidebar_rows.push(SidebarRow {
            folder_gone: false,
            worktree_path: Some("/wt/a".into()),
            tab_target: None,
            ..SidebarRow::base(RowKind::Worktree, 1, "a", "app")
        });
        // Right target, wrong kind — a workspace row must not answer for a
        // worktree jump.
        model.sidebar_rows.push(SidebarRow {
            folder_gone: false,
            worktree_path: Some("/wt/b".into()),
            tab_target: Some(RowTarget::Tab(0, 0)),
            ..SidebarRow::base(RowKind::Workspace, 0, "b", "app")
        });
        assert_eq!(pipeline_target(&jump("/wt/a"), &model), None);
        assert_eq!(pipeline_target(&jump("/wt/b"), &model), None);
        assert_eq!(pipeline_target(&jump("/wt/zz"), &model), None);
    }

    #[test]
    fn board_roster_read_omits_note_and_report_bodies() {
        let dir = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open_at(&dir.path().join("board.db")).unwrap();
        let id = db
            .put_agent_dispatch(thegn_core::issue::NewDispatch {
                issue_id: "THE-259",
                worktree_path: "/wt/board",
                agent_name: "codex",
                stage: Some("code"),
                parent_id: None,
                session_id: Some("board-session"),
                artifact_path: Some("handoff.md"),
                chunk_path: None,
            })
            .unwrap();
        db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Running)
            .unwrap();
        db.set_dispatch_report(id, "report body").unwrap();
        db.stamp_dispatch_note(id, "note body").unwrap();
        db.append_dispatch_note(id, "backend selected: codex-pro")
            .unwrap();

        let full = db.list_dispatches().unwrap();
        let (roster, truncated) = read_roster(&db).unwrap();
        assert!(!truncated);
        assert_eq!(roster.len(), 1);
        assert_eq!(roster[0].id, full[0].id);
        assert_eq!(roster[0].status, full[0].status);
        assert_eq!(roster[0].id, id);
        assert_eq!(
            roster[0].note.as_deref(),
            Some("backend selected: codex-pro")
        );
        assert!(roster[0].report.is_none());
        assert_eq!(full[0].note.as_deref(), Some("note body"));
        assert_eq!(full[0].report.as_deref(), Some("report body"));
    }

    #[test]
    fn board_roster_read_reports_history_truncation() {
        let db = thegn_core::db::Db::open_memory().unwrap();
        for _ in 0..thegn_core::db::Db::ROSTER_HISTORY_LIMIT + 1 {
            let id = db
                .put_agent_dispatch(thegn_core::issue::NewDispatch {
                    issue_id: "THE-259",
                    worktree_path: "/wt/finished",
                    agent_name: "codex",
                    stage: Some("code"),
                    parent_id: None,
                    session_id: None,
                    artifact_path: None,
                    chunk_path: None,
                })
                .unwrap();
            db.update_dispatch_status(id, thegn_core::issue::AgentDispatchStatus::Done)
                .unwrap();
        }
        let (rows, truncated) = read_roster(&db).unwrap();
        assert!(truncated);
        assert_eq!(rows.len(), thegn_core::db::Db::ROSTER_HISTORY_LIMIT);
    }

    #[tokio::test]
    async fn roster_read_panic_is_delivered_and_releases_the_fence() {
        let (refresh_tx, mut refresh_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut fence = crate::monitor_pipeline::RosterFence::default();
        let generation = fence.request(false).expect("request starts a sample");
        spawn_dispatch_sample_with(
            &refresh_tx,
            Vec::new(),
            generation,
            || panic!("roster read failed"),
            || {},
        );

        let refresh = tokio::time::timeout(std::time::Duration::from_secs(1), refresh_rx.recv())
            .await
            .expect("sampler delivers a refresh")
            .expect("sampler keeps the refresh channel open");
        let crate::hydrate::RefreshKind::Dispatches(sample) = refresh else {
            panic!("sampler sends a dispatch refresh");
        };
        assert_eq!(sample.generation, generation);
        assert_eq!(
            sample.result.as_ref().unwrap_err(),
            "sample panicked: roster read failed"
        );

        let mut roster = crate::monitor_pipeline::DispatchRoster::default();
        fence.accept(&mut roster, *sample);
        assert!(fence.request(false).is_some());
    }
}
