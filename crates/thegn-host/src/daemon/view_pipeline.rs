//! Pipeline board topic, built from the same bounded dispatch roster the TUI
//! board samples through `pipeline_board/action.rs::read_roster`.
//!
//! The body is a pure function of the roster: no clock appears in it, so the
//! topic needs no timer. It is rebuilt only when something pokes it (see
//! `view_db_watch` for the invalidation sources).

use thegn_core::view::{PipelineRowView, PipelineView, encode_fitting};

use super::service::DaemonService;
use super::views::Built;

pub(crate) async fn build(svc: &std::sync::Arc<DaemonService>) -> Built {
    let result = svc
        .with_db(|db| {
            db.list_dispatch_roster_window(
                thegn_core::db::Db::ROSTER_ACTIVE_LIMIT,
                thegn_core::db::Db::ROSTER_HISTORY_LIMIT,
            )
        })
        .await;
    match result {
        Ok((dispatches, truncated)) => {
            // Same configured stage order and row fold as the TUI board.
            let stage_order = svc.config.pipeline.stage_names();
            // The row fold's `age` label is a function of the clock, which this
            // body must not be: `now_ms = 0` keeps the body a pure function of
            // the roster, and the client derives elapsed time itself.
            let ordered = crate::monitor_pipeline::ordered_rows(&dispatches, &stage_order, 0);
            let rows = ordered
                .into_iter()
                .map(|row| PipelineRowView {
                    id: row.id,
                    stage: row.stage,
                    status: row.status.as_str().to_owned(),
                    issue: row.issue_id,
                    worktree: row.worktree,
                    worktree_path: row.worktree_path,
                    agent: row.agent_name,
                    dispatched_at_ms: row.dispatched_at_ms,
                    age: String::new(),
                    session_id: row.session_id,
                })
                .collect();
            let body = encode_fitting(PipelineView { rows, truncated });
            Built::Body(
                String::from_utf8(body)
                    .unwrap_or_else(|_| thegn_core::view::TRUNCATED_BODY.to_owned()),
            )
        }
        Err(error) => {
            tracing::warn!(target: "thegn::views", %error, "pipeline topic roster read failed");
            Built::Failed
        }
    }
}
