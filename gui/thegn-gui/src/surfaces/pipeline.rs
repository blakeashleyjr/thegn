//! Read-only pipeline board decisions shared by the overlay and its tests.
//!
//! The daemon's body is a pure function of its dispatch roster: no clock in
//! it. How long a run has been going is derived here, from the row's
//! `dispatched_at_ms` and the client's clock, and only for runs that are still
//! going; [`next_tick_ms`] says when those labels next change, which is the
//! only thing that ever needs a timer.

use thegn_proto::view::{PipelineRowView, PipelineView};

pub const FEATURE: &str = thegn_proto::features::FEATURE_PIPELINE_V1;
pub const STAGE_HEADER_H: f32 = 14.0;

#[derive(Clone, Debug, Default)]
pub struct PipelineState {
    pub selected: usize,
    pub scroll: u32,
    /// When the elapsed labels next change; `None` while nothing ticks.
    pub next_tick: Option<thegn_gfx::pacing::Instant>,
}

/// How a status reads in the board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// A worker is on it.
    Active,
    /// It is waiting for the user.
    Waiting,
    /// Not started yet.
    Queued,
    /// Finished well.
    Good,
    /// Finished badly.
    Bad,
    /// Closed without a result, or a status this client does not know.
    Quiet,
}

/// The class of a daemon status word.
pub fn class(status: &str) -> Class {
    match status {
        "running" | "spawning" | "pr_open" => Class::Active,
        "waiting_human" => Class::Waiting,
        "queued" => Class::Queued,
        "done" | "merged" => Class::Good,
        "failed" => Class::Bad,
        _ => Class::Quiet,
    }
}

/// A status in words.
pub fn status_label(status: &str) -> String {
    match status {
        "waiting_human" => "waiting for you".into(),
        "pr_open" => "PR open".into(),
        other => other.replace('_', " "),
    }
}

/// Whether a run in `status` is still going (the daemon's `is_active`): its
/// elapsed time is meaningful and still growing.
pub fn ticking(status: &str) -> bool {
    matches!(
        status,
        "queued" | "spawning" | "running" | "waiting_human" | "pr_open"
    )
}

/// Whether any run is still going.
pub fn has_active(view: &PipelineView) -> bool {
    view.rows.iter().any(|row| ticking(&row.status))
}

/// Stages in first-seen daemon order, including stages with no rows only when
/// represented in the roster (the current DTO has no separate stage catalog).
pub fn stages(view: &PipelineView) -> Vec<String> {
    let mut out = Vec::new();
    for row in &view.rows {
        if !out.iter().any(|stage| stage == &row.stage) {
            out.push(row.stage.clone());
        }
    }
    out
}

pub fn ordered_rows(view: &PipelineView) -> Vec<&PipelineRowView> {
    stages(view)
        .iter()
        .flat_map(|stage| view.rows.iter().filter(move |row| &row.stage == stage))
        .collect()
}

/// Logical width one stage column needs; narrower and the stages stack.
pub const BOARD_COL_MIN_W: f32 = 168.0;

/// Whether the stages sit side by side (a board) in a body `width` logical px
/// wide, rather than stacked one above the other (a list under stage headings).
pub fn board_mode(width: f32, stage_count: usize) -> bool {
    stage_count > 0 && width / stage_count as f32 >= BOARD_COL_MIN_W
}

/// The scrolling content's logical height. A board's headings stay fixed above
/// its columns, so only the tallest column scrolls; a stacked list scrolls its
/// headings with it.
pub fn content_h(view: &PipelineView, board: bool) -> f32 {
    let row = crate::surfaces::geom::TWO_LINE_ROW_H;
    let stages = stages(view);
    if board {
        let tallest = stages
            .iter()
            .map(|stage| view.rows.iter().filter(|r| &r.stage == stage).count())
            .max()
            .unwrap_or(0);
        tallest as f32 * row
    } else {
        stages.len() as f32 * STAGE_HEADER_H + view.rows.len() as f32 * row
    }
}

/// The scrolling viewport's logical height in a body area `area_h` tall.
pub fn viewport_h(area_h: f32, board: bool) -> f32 {
    if board {
        (area_h - STAGE_HEADER_H).max(0.0)
    } else {
        area_h.max(0.0)
    }
}

/// Where the selected row lies in the scrolling content: `(top, height)`.
pub fn selected_span(view: &PipelineView, selected: usize, board: bool) -> Option<(f32, f32)> {
    let row = crate::surfaces::geom::TWO_LINE_ROW_H;
    if board {
        local_row_index(view, selected).map(|i| (i as f32 * row, row))
    } else {
        let rows = ordered_rows(view);
        let picked = rows.get(selected)?;
        let stage = stages(view).iter().position(|s| s == &picked.stage)?;
        Some((
            (stage + 1) as f32 * STAGE_HEADER_H + selected as f32 * row,
            row,
        ))
    }
}

pub fn local_row_index(view: &PipelineView, selected: usize) -> Option<usize> {
    let rows = ordered_rows(view);
    let row = rows.get(selected)?;
    Some(
        rows.iter()
            .take(selected)
            .filter(|candidate| candidate.stage == row.stage)
            .count(),
    )
}

/// Milliseconds the client's clock is past the dispatch, never negative.
fn age_ms(row: &PipelineRowView, now_ms: u64) -> Option<u64> {
    let start = u64::try_from(row.dispatched_at_ms)
        .ok()
        .filter(|ms| *ms > 0)?;
    Some(now_ms.saturating_sub(start))
}

/// The elapsed-time label of a run that is still going: `42s`, `5m 02s`,
/// `2h 05m`. `None` for a finished run (the roster records when it began, not
/// when it ended, so a finished run's "elapsed" would only be a clock) and for
/// a row with no dispatch time.
pub fn elapsed_label(row: &PipelineRowView, now_ms: u64) -> Option<String> {
    if !ticking(&row.status) {
        return None;
    }
    let secs = age_ms(row, now_ms)? / 1_000;
    let (h, m, s) = (secs / 3_600, (secs % 3_600) / 60, secs % 60);
    Some(if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    })
}

/// Milliseconds until some still-going run's label next changes: the next whole
/// second for a run under an hour old, the next whole minute after that.
/// `None` when nothing is going, which is exactly when no timer may exist.
pub fn next_tick_ms(view: &PipelineView, now_ms: u64) -> Option<u64> {
    view.rows
        .iter()
        .filter(|row| ticking(&row.status))
        .filter_map(|row| {
            let age = age_ms(row, now_ms)?;
            let grain = if age < 3_600_000 { 1_000 } else { 60_000 };
            Some(grain - age % grain)
        })
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(status: &str, at: i64) -> PipelineRowView {
        PipelineRowView {
            status: status.into(),
            dispatched_at_ms: at,
            ..PipelineRowView::default()
        }
    }

    fn board(rows: Vec<PipelineRowView>) -> PipelineView {
        PipelineView {
            rows,
            truncated: false,
        }
    }

    #[test]
    fn elapsed_uses_client_time_and_never_goes_negative() {
        let running = row("running", 5_000);
        assert_eq!(elapsed_label(&running, 65_000).as_deref(), Some("1m 00s"));
        assert_eq!(
            elapsed_label(&running, 1_000).as_deref(),
            Some("0s"),
            "a clock behind the dispatch"
        );
        assert_eq!(
            elapsed_label(&running, 5_000 + 42_000).as_deref(),
            Some("42s")
        );
        assert_eq!(
            elapsed_label(&running, 5_000 + 3_725_000).as_deref(),
            Some("1h 02m")
        );
        assert_eq!(
            elapsed_label(&row("running", 0), 65_000),
            None,
            "no dispatch time, no label"
        );
        assert_eq!(elapsed_label(&row("running", -5), 65_000), None);
    }

    #[test]
    fn a_finished_run_has_no_elapsed_label_because_its_end_is_not_recorded() {
        for status in ["done", "failed", "merged", "abandoned", "unknown"] {
            assert_eq!(elapsed_label(&row(status, 1_000), 90_000), None, "{status}");
        }
        for status in ["queued", "spawning", "running", "waiting_human", "pr_open"] {
            assert!(
                elapsed_label(&row(status, 1_000), 90_000).is_some(),
                "{status}"
            );
        }
    }

    #[test]
    fn stage_order_is_first_seen_and_unique() {
        let view = board(vec![
            PipelineRowView {
                stage: "code".into(),
                ..PipelineRowView::default()
            },
            PipelineRowView {
                stage: "review".into(),
                ..PipelineRowView::default()
            },
            PipelineRowView {
                stage: "code".into(),
                ..PipelineRowView::default()
            },
        ]);
        assert_eq!(stages(&view), ["code", "review"]);
        assert_eq!(
            local_row_index(&view, 1),
            Some(1),
            "ordered: code, code, review"
        );
        assert_eq!(local_row_index(&view, 2), Some(0));
    }

    #[test]
    fn idle_means_no_deadline_and_a_going_run_means_one_within_a_second() {
        // Nothing going: the empty board, finished runs, an unknown status.
        assert_eq!(next_tick_ms(&board(vec![]), 1_000_000), None);
        let finished = board(vec![
            row("done", 10_000),
            row("failed", 20_000),
            row("merged", 30_000),
            row("abandoned", 40_000),
        ]);
        assert!(!has_active(&finished));
        assert_eq!(next_tick_ms(&finished, 1_000_000), None);
        // A queued run counts: it is waiting and the wait is on the clock.
        assert!(has_active(&board(vec![row("queued", 10_000)])));
        // Going: the next whole second of the run's own age, never more than 1 s.
        let going = board(vec![row("done", 1), row("running", 10_000)]);
        assert_eq!(next_tick_ms(&going, 10_400), Some(600));
        assert_eq!(
            next_tick_ms(&going, 11_000),
            Some(1_000),
            "on the boundary: a whole second, never zero"
        );
    }

    #[test]
    fn the_deadline_coarsens_to_minutes_after_an_hour_and_follows_the_nearest_run() {
        let old = board(vec![row("running", 1_000)]);
        // 1 h 00 m 20 s old: the label is `1h 00m`, which next changes in 40 s.
        assert_eq!(next_tick_ms(&old, 1_000 + 3_620_000), Some(40_000));
        // A young run elsewhere in the roster is the nearer constraint.
        // B began 20.3 s before `now`: its label changes in 700 ms.
        let mixed = board(vec![row("running", 1_000), row("running", 3_600_700)]);
        assert_eq!(next_tick_ms(&mixed, 3_621_000), Some(700));
    }

    #[test]
    fn a_narrow_body_stacks_the_stages_and_scrolls_their_headings() {
        let row = crate::surfaces::geom::TWO_LINE_ROW_H;
        let mk = |stage: &str| PipelineRowView {
            stage: stage.into(),
            ..PipelineRowView::default()
        };
        let view = board(vec![mk("code"), mk("code"), mk("code"), mk("review")]);
        assert!(board_mode(700.0, 2) && !board_mode(300.0, 2));
        assert!(!board_mode(500.0, 4), "125 px a column is too narrow");
        assert!(!board_mode(500.0, 0), "no stages, no board");
        assert_eq!(content_h(&view, true), 3.0 * row, "the tallest column");
        assert_eq!(content_h(&view, false), 2.0 * STAGE_HEADER_H + 4.0 * row);
        assert_eq!(viewport_h(300.0, true), 300.0 - STAGE_HEADER_H);
        assert_eq!(viewport_h(300.0, false), 300.0);
        // Row 3 is the only review row: first in its column, last when stacked.
        assert_eq!(selected_span(&view, 3, true), Some((0.0, row)));
        assert_eq!(
            selected_span(&view, 3, false),
            Some((2.0 * STAGE_HEADER_H + 3.0 * row, row))
        );
        assert_eq!(selected_span(&view, 9, false), None);
    }

    #[test]
    fn statuses_read_in_words_and_group_into_classes() {
        assert_eq!(status_label("waiting_human"), "waiting for you");
        assert_eq!(status_label("pr_open"), "PR open");
        assert_eq!(status_label("spawning"), "spawning");
        assert_eq!(class("running"), Class::Active);
        assert_eq!(class("waiting_human"), Class::Waiting);
        assert_eq!(class("queued"), Class::Queued);
        assert_eq!(class("merged"), Class::Good);
        assert_eq!(class("failed"), Class::Bad);
        assert_eq!(class("abandoned"), Class::Quiet);
        assert_eq!(class("something new"), Class::Quiet);
    }
}
