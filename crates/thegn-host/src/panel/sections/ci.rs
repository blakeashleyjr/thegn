//! The CI section (AV group): recent runs with a per-run state glyph + duration,
//! expanding the cursor run's jobs when the band is deep. Reads
//! `model.panel.ci_runs` (populated from the `ci_runs_cache`). The full
//! drilldown is the CLI (`thegn ci view <id>`); this is the at-a-glance
//! "is the pipeline green?" rollup, the CI-provider analogue of the PR checks.

use thegn_core::ci::{CiState, current_summary};
use thegn_core::pipeline_report::{display_cell, display_clip};
use thegn_core::theme::Hue;

use crate::seg::{Line, Seg, seg};

use super::{
    PanelHit, PanelRow, Section, SectionCtx, d, f, fmt_secs, g, g2, hint_row, hue, list_detail,
};

/// A state's hued glyph (shared by run rows and job rows).
pub(super) fn state_glyph(s: CiState) -> Seg {
    match s {
        CiState::Pass => seg(hue(Hue::Green), "✓"),
        CiState::Fail => seg(hue(Hue::Red), "✗"),
        CiState::Running => seg(hue(Hue::Amber), "●"),
        CiState::Pending => seg(g(), "○"),
        CiState::Cancelled => seg(g(), "⊘"),
        CiState::Skipped => seg(f(), "–"),
    }
}

/// The runs the section actually renders: one row per workflow, judged by its
/// most recent run ([`thegn_core::ci::latest_per_workflow`]) — the same set
/// [`current_summary`] counts, so the header numbers and the visible rows can
/// never disagree. History stays reachable through the drill-in (`↵`/`v`).
/// The event-loop dispatch (`actions::CiActionCtx`) resolves the row cursor
/// through this same list so Enter/`o`/`r`/`c` hit the run the user sees.
#[allow(dead_code)]
pub(crate) fn display_runs(panel: &crate::panel::PanelData) -> Vec<&thegn_core::ci::CiRun> {
    thegn_core::ci::latest_per_workflow(&panel.ci_runs)
}

/// The CI list after applying the selected pipeline lane's branch identity.
/// Both rendering and CI action cursors use this same projection.
pub(crate) fn display_runs_for_lane<'a>(
    panel: &'a crate::panel::PanelData,
    lane: Option<&str>,
) -> Vec<&'a thegn_core::ci::CiRun> {
    thegn_core::ci::latest_per_workflow_where(&panel.ci_runs, |run| {
        lane.is_none_or(|key| branch_names_lane(&run.branch, key))
    })
}

/// Whether `branch` names the lane `key` as a whole token (case-insensitive):
/// the match must not continue into a neighbouring letter or digit, so lane
/// `THE-69` claims `thegn/worker/THE-69` and `the-69-fix` but never another
/// lane's `THE-694` branch.
fn branch_names_lane(branch: &str, key: &str) -> bool {
    if key.is_empty() {
        return true;
    }
    let branch = branch.to_ascii_lowercase();
    let key = key.to_ascii_lowercase();
    let is_word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
    branch.match_indices(key.as_str()).any(|(at, _)| {
        !is_word(branch[..at].chars().next_back())
            && !is_word(branch[at + key.len()..].chars().next())
    })
}

/// The rollup summary line shared by the list and full views: per-state counts
/// from [`current_summary`] (one entry per workflow, judged by its most recent
/// run — never a wall of historical failures), plus the cache's fetch age so
/// stale data reads as stale.
fn summary_line(label: &str, data: &crate::panel::PanelData, now: i64) -> Line {
    let sum = current_summary(&data.ci_runs);
    let mut segs = vec![seg(d(), label.to_string())];
    if sum.passed > 0 {
        segs.push(seg(hue(Hue::Green), format!(" {}✓", sum.passed)));
    }
    if sum.failed > 0 {
        segs.push(seg(hue(Hue::Red), format!(" {}✗", sum.failed)));
    }
    if sum.running > 0 {
        segs.push(seg(hue(Hue::Amber), format!(" {}●", sum.running)));
    }
    if sum.pending > 0 {
        segs.push(seg(g(), format!(" {}○", sum.pending)));
    }
    if sum.other > 0 {
        segs.push(seg(g(), format!(" {}⊘", sum.other)));
    }
    let age = data
        .ci_fetched_at
        .map(|at| format!("{} ago", fmt_secs(now.saturating_sub(at).max(0))))
        .unwrap_or_default();
    Line::split(segs, vec![seg(f(), age)])
}

fn lane_summary_line(
    label: &str,
    data: &crate::panel::PanelData,
    runs: &[&thegn_core::ci::CiRun],
    now: i64,
) -> Line {
    let mut segs = vec![seg(d(), label.to_string())];
    for (state, tone, glyph) in [
        (CiState::Pass, Hue::Green, "✓"),
        (CiState::Fail, Hue::Red, "✗"),
        (CiState::Running, Hue::Amber, "●"),
        (CiState::Pending, Hue::Blue, "○"),
    ] {
        let count = runs.iter().filter(|run| run.state == state).count();
        if count > 0 {
            segs.push(seg(hue(tone), format!(" {count}{glyph}")));
        }
    }
    let other = runs
        .iter()
        .filter(|run| matches!(run.state, CiState::Cancelled | CiState::Skipped))
        .count();
    if other > 0 {
        segs.push(seg(g(), format!(" {other}⊘")));
    }
    let age = data
        .ci_fetched_at
        .map(|at| format!("{} ago", fmt_secs(now.saturating_sub(at).max(0))))
        .unwrap_or_default();
    Line::split(segs, vec![seg(f(), age)])
}

pub(super) fn content(ctx: &SectionCtx) -> Vec<PanelRow> {
    if ctx.full() {
        return full(ctx);
    }
    list(ctx)
}

/// Normal/Half: recent runs, expanding the cursor run's jobs in the deep (Half) view.
fn list(ctx: &SectionCtx) -> Vec<PanelRow> {
    let data = &ctx.model.panel;
    let now = thegn_core::util::now();
    let lane_key = ctx.pipeline_lane.as_deref();
    let visible_runs = display_runs_for_lane(data, lane_key);
    if visible_runs.is_empty() {
        return vec![PanelRow::plain(Line::segs(vec![seg(
            d(),
            display_cell(if lane_key.is_some() {
                "no CI runs for this lane"
            } else {
                data.ci_note.as_deref().unwrap_or("no CI runs")
            }),
        )]))];
    }
    let mut rows: Vec<PanelRow> = Vec::new();

    // Summary row: current state (latest run per workflow), not history,
    // stamped with the cache's fetch age so stale data is visibly stale.
    rows.push(PanelRow::plain(if lane_key.is_some() {
        lane_summary_line("CI", data, &visible_runs, now)
    } else {
        summary_line("CI", data, now)
    }));
    if let Some(note) = &data.ci_note {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Amber),
            format!("⚠ {}", display_cell(note)),
        )])));
    }

    // One row per workflow (the set the summary counts). Each run row carries
    // a `Row` hit (the summary/job rows don't), so the enumerate index lines
    // up with `ui.cursor` and with `display_runs` — which the dispatch also
    // resolves through.
    for (i, r) in visible_runs.iter().enumerate() {
        let dur = r
            .duration_secs(now)
            .map(fmt_secs)
            .unwrap_or_else(|| "—".into());
        let mut left = vec![
            state_glyph(r.state),
            seg(d(), format!(" {}", display_cell(&r.name))),
        ];
        if !r.branch.is_empty() {
            left.push(seg(g(), format!("  {}", display_cell(&r.branch))));
        }
        rows.push(
            PanelRow::plain(Line::split(left, vec![seg(g(), dur)]))
                .with_hit(PanelHit::Row(Section::Ci, i)),
        );
    }
    // Deep (Half): expand the cursor run's jobs.
    if ctx.deep()
        && let Some(latest) = visible_runs.get(ctx.ui.cursor)
    {
        for j in &latest.jobs {
            rows.push(PanelRow::plain(Line::segs(vec![
                seg(g(), "  "),
                state_glyph(j.state),
                seg(d(), format!(" {}", display_cell(&j.name))),
            ])));
        }
    }
    rows.push(ci_hint_row());
    rows
}

/// The per-section key hints (the same keys the event loop dispatches, so they
/// can't drift): drill in, open in browser, trigger, re-run, cancel, refresh.
fn ci_hint_row() -> PanelRow {
    hint_row(&[
        ("↵", "view"),
        ("o", "browser"),
        ("t", "trigger"),
        ("r/R", "rerun"),
        ("c", "cancel"),
        ("g", "refresh"),
    ])
}

/// Full: the whole-band drilldown — a `CI RUNS` header, richer run rows (event +
/// duration), then the cursor run's jobs **with their steps**. Distinct from the
/// Normal/Half list bodies (the panel's three-view contract).
fn full(ctx: &SectionCtx) -> Vec<PanelRow> {
    let data = &ctx.model.panel;
    let now = thegn_core::util::now();
    let display = display_runs_for_lane(data, ctx.pipeline_lane.as_deref());
    if display.is_empty() {
        return vec![
            PanelRow::plain(Line::segs(vec![seg(d(), "CI RUNS")])),
            PanelRow::plain(Line::segs(vec![seg(
                g(),
                display_cell(if ctx.pipeline_lane.is_some() {
                    "no CI runs for this lane"
                } else {
                    data.ci_note.as_deref().unwrap_or("no CI runs")
                }),
            )])),
        ];
    }
    let mut rows = vec![PanelRow::plain(if ctx.pipeline_lane.is_some() {
        lane_summary_line("CI RUNS", data, &display, now)
    } else {
        summary_line("CI RUNS", data, now)
    })];
    if let Some(note) = &data.ci_note {
        rows.push(PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Amber),
            format!("⚠ {}", display_cell(note)),
        )])));
    }
    let list_w = 45_usize.min(ctx.cols / 2);
    let list: Vec<(Vec<Seg>, Option<usize>)> = display
        .iter()
        .enumerate()
        .map(|(i, run)| {
            let dur = run
                .duration_secs(now)
                .map(fmt_secs)
                .unwrap_or_else(|| "—".into());
            let mut left = vec![
                seg(
                    if i == ctx.ui.cursor { g2() } else { g() },
                    if i == ctx.ui.cursor { "▶ " } else { "  " },
                ),
                state_glyph(run.state),
                seg(d(), format!(" {}", display_cell(&run.name))),
            ];
            if !run.event.is_empty() {
                left.push(seg(g(), format!("  {}", display_cell(&run.event))));
            }
            if !run.branch.is_empty() {
                left.push(seg(g(), format!("  {}", display_cell(&run.branch))));
            }
            if !run.title.is_empty() {
                left.push(seg(g2(), format!("  {}", display_clip(&run.title, 40))));
            }
            left.push(seg(g(), format!("  {dur}")));
            (left, Some(i))
        })
        .collect();
    let mut detail: Vec<Vec<Seg>> = Vec::new();
    if let Some(run) = display.get(ctx.ui.cursor) {
        if !run.jobs.is_empty() {
            detail.push(vec![seg(d(), "RUN JOBS")]);
        }
        for job in &run.jobs {
            let dur = job
                .duration_secs(now)
                .map(fmt_secs)
                .unwrap_or_else(|| "—".into());
            detail.push(vec![
                seg(g(), "  "),
                state_glyph(job.state),
                seg(d(), format!(" {}  {dur}", display_cell(&job.name))),
            ]);
            for step in &job.steps {
                detail.push(vec![
                    seg(g(), "      "),
                    state_glyph(step.state),
                    seg(f(), format!(" {}", display_cell(&step.name))),
                ]);
            }
        }
    }
    rows.extend(list_detail(
        Section::Ci,
        &list,
        &detail,
        ctx.ui.cursor,
        list_w,
        ctx.rows.saturating_sub(rows.len() + 1),
    ));
    rows.push(ci_hint_row());
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome::FrameModel;
    use crate::panel::PanelUi;
    use thegn_core::ci::CiRun;

    fn assert_safe_rows(rows: &[PanelRow], cols: usize) {
        fn check(segs: &[Seg], cols: usize) {
            for segment in segs {
                assert!(
                    segment.text.chars().all(|c| {
                        !c.is_control() && !thegn_core::pipeline_report::is_format_control(c)
                    }),
                    "{:?}",
                    segment.text
                );
                if segment.text.contains('…') {
                    assert!(
                        unicode_width::UnicodeWidthStr::width(segment.text.as_str()) <= cols,
                        "clipped segment exceeds {cols} columns: {:?}",
                        segment.text
                    );
                }
            }
        }

        for row in rows {
            match &row.line {
                Line::Segs(segs) => check(segs, cols),
                Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => {
                    check(l, cols);
                    check(r, cols);
                }
                Line::Blank | Line::Fill { .. } => {}
            }
        }
    }

    #[test]
    fn hostile_ci_run_fields_render_without_terminal_controls() {
        let mut model = FrameModel::default();
        model.panel.ci_runs = vec![CiRun {
            // Keep the run row within the Full view's 45-column list budget
            // long enough to exercise the title field as well as the hostile name.
            name: "\u{1b}]0;pwn\u{7}日本語".into(),
            title: "\u{202e}title日本語".repeat(12),
            event: "\u{1b}[31mevent".into(),
            jobs: vec![thegn_core::ci::CiJob {
                name: "\u{200b}job name".into(),
                steps: vec![thegn_core::ci::CiStep {
                    name: "\u{202e}step name".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }];
        for (width, cols) in [
            (crate::layout::PanelWidth::Normal, 39),
            (crate::layout::PanelWidth::Half, 75),
            (crate::layout::PanelWidth::Full, 150),
        ] {
            let ui = PanelUi {
                width,
                cursor: 0,
                ..Default::default()
            };
            let rows = content(&SectionCtx {
                pipeline_lane: None,
                model: &model,
                ui: &ui,
                cols,
                rows: 20,
            });
            assert_safe_rows(&rows, cols);
            let text = format!("{rows:?}");
            assert!(
                text.contains("�"),
                "hostile CI fields were not rendered: {text}"
            );
            if width == crate::layout::PanelWidth::Full {
                assert!(text.contains("title"), "run title was not rendered: {text}");
                assert!(text.contains("event"), "run event was not rendered: {text}");
                assert!(
                    text.contains("job name"),
                    "job name was not rendered: {text}"
                );
                assert!(
                    text.contains("step name"),
                    "step name was not rendered: {text}"
                );
            }
        }
    }

    #[test]
    fn lane_filter_matches_whole_lane_keys_only() {
        let run = |name: &str, branch: &str| CiRun {
            name: name.into(),
            branch: branch.into(),
            ..Default::default()
        };
        let data = crate::panel::PanelData {
            ci_runs: vec![
                run("mine", "thegn/worker/THE-69"),
                run("suffixed", "the-69-fix"),
                run("other lane", "thegn/worker/THE-694"),
                run("prefixed", "xTHE-69"),
            ],
            ..Default::default()
        };
        let names: Vec<&str> = display_runs_for_lane(&data, Some("THE-69"))
            .iter()
            .map(|run| run.name.as_str())
            .collect();
        assert_eq!(names, vec!["mine", "suffixed"]);
        assert_eq!(display_runs_for_lane(&data, None).len(), 4);
    }

    #[test]
    fn lane_filter_runs_before_workflow_dedupe() {
        // Newest-first, same workflow: the newer THE-694 run must not hide
        // the lane's own THE-69 run.
        let run = |name: &str, branch: &str| CiRun {
            name: name.into(),
            branch: branch.into(),
            ..Default::default()
        };
        let data = crate::panel::PanelData {
            ci_runs: vec![
                run("CI", "thegn/worker/THE-694"),
                run("CI", "thegn/worker/THE-69"),
            ],
            ..Default::default()
        };
        let got = display_runs_for_lane(&data, Some("THE-69"));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].branch, "thegn/worker/THE-69");
    }

    #[test]
    fn summary_marks_cancelled_and_skipped_runs() {
        let data = crate::panel::PanelData {
            ci_runs: vec![
                CiRun {
                    name: "cancelled workflow".into(),
                    state: CiState::Cancelled,
                    ..Default::default()
                },
                CiRun {
                    name: "skipped workflow".into(),
                    state: CiState::Skipped,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let line = summary_line("CI", &data, 0);
        let rendered = match line {
            Line::Split { l, .. } => l
                .iter()
                .map(|segment| segment.text.as_str())
                .collect::<String>(),
            _ => String::new(),
        };
        assert_eq!(rendered, "CI 2⊘");
    }
}
