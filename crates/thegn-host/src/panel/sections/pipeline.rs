//! Ambient pipeline view for the right panel. The stage fold is shared with
//! the wide board; lane identity comes from the sidebar's sampled roster.

use std::collections::{BTreeMap, HashMap, HashSet};

use thegn_core::issue::AgentDispatchStatus;
use thegn_core::pipeline_report::display_cell;
use thegn_core::theme::Hue;

use crate::seg::{Line, seg};

use super::{PanelHit, PanelRow, Section, SectionCtx, d, f, g, g2, hue};

pub(super) fn summary(model: &crate::chrome::FrameModel) -> Vec<crate::seg::Seg> {
    let lanes = &model.dispatches.lanes;
    let blocked = model
        .dispatches
        .rows
        .iter()
        .filter(|row| row.status == AgentDispatchStatus::WaitingHuman)
        .count();
    let mut out = vec![seg(g(), format!("{} lanes", lanes.len()))];
    if blocked > 0 {
        out.push(seg(g(), " · "));
        out.push(seg(hue(Hue::Amber), format!("{blocked} blocked")));
    }
    out
}

pub(super) fn content(ctx: &SectionCtx) -> Vec<PanelRow> {
    let lanes = &ctx.model.dispatches.lanes;
    let rows = crate::monitor_pipeline::ordered_rows(
        &ctx.model.dispatches.rows,
        &ctx.model.dispatches.stage_order,
        thegn_core::util::now_ms(),
    );
    match ctx.ui.width {
        crate::layout::PanelWidth::Normal => normal(ctx, lanes.len(), &rows),
        crate::layout::PanelWidth::Half => half(ctx, lanes, &rows),
        crate::layout::PanelWidth::Full => full(ctx, lanes, &rows),
    }
}

fn normal(
    ctx: &SectionCtx,
    lane_count: usize,
    rows: &[crate::monitor_pipeline::PipelineRow],
) -> Vec<PanelRow> {
    let mut stage_counts = BTreeMap::<String, usize>::new();
    for row in rows {
        *stage_counts.entry(row.stage.clone()).or_default() += 1;
    }
    let blocked = ctx
        .model
        .dispatches
        .rows
        .iter()
        .filter(|row| row.status == AgentDispatchStatus::WaitingHuman)
        .count();
    let mut counts = stage_counts
        .iter()
        .map(|(stage, count)| format!("{} {count}", display_cell(stage)))
        .collect::<Vec<_>>()
        .join(" · ");
    if counts.is_empty() {
        counts = "no rows".to_string();
    }
    let mut out = vec![PanelRow::plain(Line::segs(vec![seg(
        d(),
        format!("{lane_count} lane(s) · {counts}"),
    )]))];
    if blocked > 0 {
        out.push(PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Amber),
            format!("⚠ {blocked} waiting for a person"),
        )])));
    }
    if ctx.model.dispatches.stale.is_some() {
        out.push(PanelRow::plain(Line::segs(vec![seg(
            f(),
            "roster stale · showing last sample",
        )])));
    }
    out
}

fn half(
    ctx: &SectionCtx,
    lanes: &[crate::sidebar_pipeline::Lane],
    rows: &[crate::monitor_pipeline::PipelineRow],
) -> Vec<PanelRow> {
    let mut out = Vec::new();
    if lanes.is_empty() {
        out.push(PanelRow::plain(Line::segs(vec![seg(
            g2(),
            "no pipeline lanes",
        )])));
        if ctx.model.dispatches.stale.is_some() {
            out.push(stale_notice());
        }
        return out;
    }
    for (index, lane) in lanes.iter().enumerate() {
        let row = active_row(ctx, lane, rows);
        let selected = ctx.pipeline_lane.as_deref() == Some(lane.key.as_str());
        let (stage, active) = row
            .map(|row| (row.stage.as_str(), format!("{} {}", row.glyph, row.age)))
            .unwrap_or(("—", "idle".to_string()));
        let marker = if selected { "▾" } else { "▸" };
        let label = format!("{marker} {}  {stage}  {active}", display_cell(&lane.label));
        out.push(
            PanelRow::plain(Line::segs(vec![seg(
                if selected { hue(Hue::Blue) } else { d() },
                label,
            )]))
            .with_hit(PanelHit::Row(Section::Pipeline, index)),
        );
    }
    // The clear-scope row sits at cursor `lanes.len()` (list_len is
    // lanes + 1; Enter there selects no lane), so hits stay contiguous.
    out.push(
        PanelRow::plain(Line::segs(vec![seg(
            g2(),
            if ctx.pipeline_lane.is_some() {
                "↵ lane · clear scope"
            } else {
                "↵ select lane"
            },
        )]))
        .with_hit(PanelHit::Row(Section::Pipeline, lanes.len())),
    );
    if ctx.model.dispatches.stale.is_some() {
        out.push(stale_notice());
    }
    out
}

fn full(
    ctx: &SectionCtx,
    lanes: &[crate::sidebar_pipeline::Lane],
    rows: &[crate::monitor_pipeline::PipelineRow],
) -> Vec<PanelRow> {
    let mut out = Vec::new();
    if lanes.is_empty() {
        let mut empty = vec![PanelRow::plain(Line::segs(vec![seg(
            g2(),
            "no pipeline lanes",
        )]))];
        if ctx.model.dispatches.stale.is_some() {
            empty.push(stale_notice());
        }
        return empty;
    }
    for (index, lane) in lanes.iter().enumerate() {
        let selected = ctx.pipeline_lane.as_deref() == Some(lane.key.as_str());
        out.push(
            PanelRow::plain(Line::segs(vec![seg(
                if selected {
                    hue(Hue::Blue)
                } else {
                    hue(Hue::Teal)
                },
                format!(
                    "{}{}",
                    if selected { "▾ " } else { "▸ " },
                    display_cell(&lane.label)
                ),
            )]))
            .with_hit(PanelHit::Row(Section::Pipeline, index)),
        );
        if !selected && ctx.pipeline_lane.is_some() {
            continue;
        }
        for row in lane_rows(ctx, lane, rows) {
            out.push(PanelRow::plain(Line::segs(vec![seg(
                d(),
                format!(
                    "  {} {} {} · {}",
                    row.glyph,
                    display_cell(&row.stage),
                    row.age,
                    display_cell(&row.worktree)
                ),
            )])));
            if let Some(dispatch) = ctx.model.dispatches.rows.iter().find(|d| d.id == row.id) {
                if let Some(artifact) = dispatch.artifact_path.as_deref() {
                    out.push(PanelRow::plain(Line::segs(vec![seg(
                        f(),
                        format!("    artifact {}", display_cell(artifact)),
                    )])));
                }
                if let Some(report) = dispatch.report.as_deref() {
                    let verdict = report
                        .lines()
                        .find(|line| line.to_ascii_lowercase().starts_with("verdict:"));
                    if let Some(verdict) = verdict {
                        out.push(PanelRow::plain(Line::segs(vec![seg(
                            f(),
                            format!("    {}", display_cell(verdict.trim())),
                        )])));
                    }
                }
            }
        }
        if selected {
            out.extend(composed_sections(ctx));
        }
    }
    out.push(
        PanelRow::plain(Line::segs(vec![seg(g2(), "↵ select lane · clear scope")]))
            .with_hit(PanelHit::Row(Section::Pipeline, lanes.len())),
    );
    if ctx.model.dispatches.stale.is_some() {
        out.push(stale_notice());
    }
    out
}

fn stale_notice() -> PanelRow {
    PanelRow::plain(Line::segs(vec![seg(
        f(),
        "roster stale · showing last sample",
    )]))
}

fn composed_sections(ctx: &SectionCtx) -> Vec<PanelRow> {
    let scoped = SectionCtx {
        model: ctx.model,
        ui: ctx.ui,
        pipeline_lane: ctx.pipeline_lane.clone(),
        cols: ctx.cols,
        rows: ctx.rows,
    };
    let mut out = Vec::new();
    for (label, section) in [
        ("my work", Section::Mine),
        ("merge queue", Section::MergeQueue),
        ("ci", Section::Ci),
        ("tasks", Section::Jobs),
    ] {
        out.push(PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Blue),
            label,
        )])));
        // Task runs carry no lane identity, so the scoped body says so rather
        // than listing repository-wide tasks. Standalone Jobs ignores the lane.
        let mut rows = if section == Section::Jobs && scoped.pipeline_lane.is_some() {
            vec![PanelRow::plain(Line::segs(vec![seg(
                g2(),
                "no task run is linked to this lane",
            )]))]
        } else {
            super::content(section, &scoped)
        };
        for row in &mut rows {
            row.hit = None;
        }
        out.extend(rows);
    }
    out
}

fn active_row<'a>(
    ctx: &SectionCtx,
    lane: &crate::sidebar_pipeline::Lane,
    rows: &'a [crate::monitor_pipeline::PipelineRow],
) -> Option<&'a crate::monitor_pipeline::PipelineRow> {
    let active: HashSet<i64> = ctx
        .model
        .dispatches
        .rows
        .iter()
        .filter(|dispatch| dispatch.status.is_active())
        .map(|dispatch| dispatch.id)
        .collect();
    lane_rows(ctx, lane, rows)
        .into_iter()
        .rev()
        .find(|row| active.contains(&row.id))
}

fn lane_rows<'a>(
    ctx: &SectionCtx,
    lane: &crate::sidebar_pipeline::Lane,
    rows: &'a [crate::monitor_pipeline::PipelineRow],
) -> Vec<&'a crate::monitor_pipeline::PipelineRow> {
    let paths: HashSet<String> = lane
        .worktrees
        .iter()
        .map(|worktree| crate::sidebar_pipeline::path_identity(&worktree.path))
        .collect();
    let identity_by_id: HashMap<i64, (String, String)> = ctx
        .model
        .dispatches
        .rows
        .iter()
        .map(|dispatch| {
            (
                dispatch.id,
                (
                    crate::sidebar_pipeline::path_identity(&dispatch.worktree_path),
                    dispatch.issue_id.clone(),
                ),
            )
        })
        .collect();
    rows.iter()
        .filter(|row| {
            identity_by_id.get(&row.id).is_some_and(|(path, issue_id)| {
                paths.contains(path)
                    || issue_id.eq_ignore_ascii_case(&lane.key)
                    || issue_id
                        .rsplit(':')
                        .next()
                        .is_some_and(|key| key.eq_ignore_ascii_case(&lane.key))
            })
        })
        .collect()
}

/// The path identities of the worktrees in the lane keyed `key`, or `None`
/// when no lane is selected. A selected lane missing from the roster yields
/// an empty set (it scopes to nothing rather than to everything).
pub(super) fn lane_worktree_paths(
    model: &crate::chrome::FrameModel,
    key: Option<&str>,
) -> Option<HashSet<String>> {
    let key = key?;
    let Some(lane) = model.dispatches.lanes.iter().find(|lane| lane.key == key) else {
        return Some(HashSet::new());
    };
    Some(
        lane.worktrees
            .iter()
            .map(|worktree| crate::sidebar_pipeline::path_identity(&worktree.path))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome::FrameModel;
    use crate::layout::PanelWidth;
    use crate::panel::{PanelUi, sections::SectionCtx};

    fn dispatch(
        id: i64,
        issue: &str,
        path: &str,
        status: AgentDispatchStatus,
    ) -> thegn_core::issue::AgentDispatch {
        thegn_core::issue::AgentDispatch {
            id,
            issue_id: issue.to_string(),
            worktree_path: path.to_string(),
            agent_name: "worker".to_string(),
            dispatched_at_ms: 1_000,
            status,
            stage: Some("code".to_string()),
            parent_id: None,
            session_id: None,
            artifact_path: Some("handoff.md".to_string()),
            note: None,
            chunk_path: None,
            report: Some("verdict: ready".to_string()),
            exit_code: None,
            exited_at_ms: None,
        }
    }

    #[test]
    fn pipeline_widths_render_summary_lane_list_and_row_detail() {
        let mut model = FrameModel::default();
        model.dispatches.rows = vec![dispatch(
            1,
            "THE-694",
            "worktrees/THE-694",
            AgentDispatchStatus::Running,
        )];
        model.dispatches.lanes = crate::sidebar_pipeline::lanes(&model.dispatches.rows);
        let mut ui = PanelUi::default();
        let mut render = |width| {
            ui.width = width;
            content(&SectionCtx {
                model: &model,
                ui: &ui,
                pipeline_lane: None,
                cols: 80,
                rows: 30,
            })
        };
        let normal = render(PanelWidth::Normal);
        let half = render(PanelWidth::Half);
        let full = render(PanelWidth::Full);
        assert_eq!(normal.len(), 1);
        assert_eq!(half.len(), 2);
        assert!(
            full.len() >= 4,
            "full view includes row, artifact and verdict detail"
        );
    }

    /// The lane message belongs to the composed body: tasks carry no lane
    /// identity, and the standalone Jobs section ignores the scope.
    #[test]
    fn composed_tasks_body_states_no_lane_link() {
        let mut model = FrameModel::default();
        model.dispatches.rows = vec![dispatch(
            1,
            "THE-694",
            "worktrees/THE-694",
            AgentDispatchStatus::Running,
        )];
        model.dispatches.lanes = crate::sidebar_pipeline::lanes(&model.dispatches.rows);
        model.panel.task_specs = vec![thegn_core::config::Task {
            name: "deploy-everything".into(),
            command: "true".into(),
            args: vec![],
            cwd: None,
            env: Default::default(),
            kind: thegn_core::config::TaskKind::Build,
            matcher: None,
            scope: None,
        }];
        let ui = PanelUi {
            width: PanelWidth::Full,
            ..Default::default()
        };
        let rows = content(&SectionCtx {
            model: &model,
            ui: &ui,
            pipeline_lane: Some("THE-694".into()),
            cols: 80,
            rows: 30,
        });
        let rendered = format!("{rows:?}");
        assert!(rendered.contains("no task run is linked to this lane"));
        assert!(!rendered.contains("deploy-everything"));
    }
}
