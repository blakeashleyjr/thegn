//! Per-section renderers for the accordion panel. Each section contributes a
//! one-line summary (the closed row's right side) and three distinct bodies
//! keyed off the panel width: a compact Normal view, a deeper Half view, and
//! a Full view that owns the whole band (the former overlay layouts).

use thegn_core::pipeline_report::{display_cell, display_clip};
use thegn_core::theme::Hue;

use crate::chrome::S;
use crate::seg::{self, Line, Seg, Tok, seg, sp};

use super::{ChangeRow, PanelData, PanelHit, PanelUi, Section, Stage};

mod across;
mod branches;
pub(crate) mod changes;
pub(crate) mod ci;
pub(crate) mod commits;
mod environments;
mod git;
pub(crate) mod help;
mod hosts;
pub(crate) mod issues;
pub(crate) mod keys;
pub(crate) mod logs;
mod media;
pub(crate) mod merge_queue;
mod misc;
pub(crate) mod my_work;
pub(crate) mod notifications;
mod pipeline;
mod pr_queue;
mod problems;
mod stash;
pub(crate) mod symbols;
mod tasks;
mod telemetry;
mod usage;

// Token shorthands (the mockup's class vocabulary), shared by the builders.
fn t() -> Tok {
    Tok::Slot(S::Text)
}
fn d() -> Tok {
    Tok::Slot(S::Dim)
}
fn f() -> Tok {
    Tok::Slot(S::Faint)
}
fn g() -> Tok {
    Tok::Slot(S::Ghost)
}
fn g2() -> Tok {
    Tok::Slot(S::Ghost2)
}
fn g3() -> Tok {
    Tok::Slot(S::Ghost3)
}
fn ac() -> Tok {
    Tok::Slot(S::Accent)
}
fn hue(h: Hue) -> Tok {
    Tok::Hue(h)
}

/// One rendered row: its line spec, an optional row background (selection /
/// open-section tint), and an optional hit target.
#[derive(Debug, Clone)]
pub struct PanelRow {
    pub line: Line,
    pub bg: Option<Tok>,
    pub hit: Option<PanelHit>,
}

impl PanelRow {
    pub fn plain(line: Line) -> PanelRow {
        PanelRow {
            line,
            bg: None,
            hit: None,
        }
    }
    pub fn blank() -> PanelRow {
        PanelRow::plain(Line::Blank)
    }
    pub fn with_hit(mut self, h: PanelHit) -> PanelRow {
        self.hit = Some(h);
        self
    }
    pub fn with_bg(mut self, bg: Tok) -> PanelRow {
        self.bg = Some(bg);
        self
    }
}

/// Everything a section body builder needs: the data model, the interactive
/// state (which carries the Normal/Half/Full view on `ui.width` plus the
/// fetched docs), and the real geometry of the space the rows paint into.
pub struct SectionCtx<'a> {
    pub model: &'a crate::chrome::FrameModel,
    pub ui: &'a PanelUi,
    /// Selected lane scope for work sections and Pipeline composition.
    pub pipeline_lane: Option<String>,
    /// Usable content columns (the panel width minus the section indent).
    pub cols: usize,
    /// Body rows available. Normal/Half: a post-skeleton estimate (the budget
    /// still truncates overflow to a "+N more" row). Full: exact.
    pub rows: usize,
}

impl SectionCtx<'_> {
    /// Deep content — anything past the resting width earns richer bodies.
    pub fn deep(&self) -> bool {
        self.ui.width.is_expanded()
    }

    /// Whether this body owns the whole band (the former overlay layouts).
    pub fn full(&self) -> bool {
        self.ui.width == crate::layout::PanelWidth::Full
    }
}

/// A `(bar, track)` pair as segs.
fn bar_segs(frac: f32, w: usize, fg: Tok) -> Vec<Seg> {
    // Through the caps chokepoint so the gauge degrades on ASCII terminals
    // (the Unicode branch is byte-identical to `viz::bar_track`).
    let (bar, track) = crate::caps::bar_track(frac, w);
    vec![seg(fg, bar), seg(g3(), track)]
}

/// The mockup's tiny add/delete split bar (`w` cells, green then red).
fn split_bar(added: u32, deleted: u32, w: usize) -> Vec<Seg> {
    let total = (u64::from(added) + u64::from(deleted)).max(1) as f32;
    let green = ((added as f32 / total) * w as f32).round() as usize;
    let green = green.min(w);
    vec![
        seg(hue(Hue::Green), "█".repeat(green)),
        seg(hue(Hue::Red), "█".repeat(w - green)),
    ]
}

/// `+N` / `−N` diffstat segs. The minus is omitted when there are no deletions
/// so the phantom padding doesn't eat into the path display budget.
fn diffstat(added: u32, deleted: u32) -> Vec<Seg> {
    let plus = seg(hue(Hue::Green), format!("{:>4}", format!("+{added}")));
    if deleted > 0 {
        vec![
            plus,
            seg(hue(Hue::Red), format!("{:>4}", format!("−{deleted}"))),
        ]
    } else {
        vec![plus]
    }
}

/// A compact visible label for non-exact file counts. Exact counts continue to
/// use the familiar added/deleted diffstat.
pub(super) fn diff_count_label(count: thegn_svc::git::DiffCount) -> Option<&'static str> {
    match count {
        thegn_svc::git::DiffCount::Exact(_) => None,
        thegn_svc::git::DiffCount::Binary => Some("bin"),
        thegn_svc::git::DiffCount::Capped => Some("capped"),
        thegn_svc::git::DiffCount::Unavailable => Some("unavailable"),
    }
}

/// Compact seconds ("41s", "2m41s", "1h12m").
fn fmt_secs(s: i64) -> String {
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

/// A dim per-section hint row from (key, label) pairs. Hints are de-emphasized
/// but must stay readable, so they ride the `faint` text tier (the dimmest tier
/// allowed for text); the `ghost*` tiers below it are structural-only. Only the
/// ` · ` separators drop to `ghost`.
fn hint_row(pairs: &[(&str, &str)]) -> PanelRow {
    let mut segs: Vec<Seg> = Vec::new();
    for (i, (k, label)) in pairs.iter().enumerate() {
        if i > 0 {
            segs.push(seg(g(), " · "));
        }
        segs.push(seg(f(), format!("{k} {label}")));
    }
    PanelRow::plain(Line::segs(segs))
}

/// A dotted rule row (the wide views' section seams).
fn rule() -> PanelRow {
    PanelRow::plain(Line::Fill {
        ch: '╌', fg: g3()
    })
}

/// Compose two columns of seg rows into single lines: the left column is
/// clipped/padded to `left_w`, then a `gap`, then the right column. Rows
/// beyond the shorter column render the other column alone.
fn two_col(left: &[Vec<Seg>], right: &[Vec<Seg>], left_w: usize, gap: usize) -> Vec<Line> {
    let rows = left.len().max(right.len());
    let empty: Vec<Seg> = Vec::new();
    (0..rows)
        .map(|i| {
            let mut segs = seg::cut(left.get(i).unwrap_or(&empty), left_w);
            let used = seg::seg_width(&segs);
            segs.push(sp(left_w.saturating_sub(used) + gap));
            segs.extend(right.get(i).unwrap_or(&empty).iter().cloned());
            Line::Segs(segs)
        })
        .collect()
}

/// Render a cursor-windowed list beside detail that remains pinned to row zero.
pub(super) fn list_detail(
    section: Section,
    list: &[(Vec<Seg>, Option<usize>)],
    detail: &[Vec<Seg>],
    cursor: usize,
    list_w: usize,
    rows: usize,
) -> Vec<PanelRow> {
    if rows == 0 {
        return Vec::new();
    }
    let hit_pos = list
        .iter()
        .position(|(_, hit)| *hit == Some(cursor))
        .unwrap_or(0);
    let overflow = list.len() > rows;
    let mut start = 0;
    let mut end = list.len().min(rows);
    if overflow {
        let capacity = if rows >= 3 { rows - 2 } else { 1 };
        start = hit_pos.saturating_sub(capacity / 2);
        start = start.min(list.len().saturating_sub(capacity));
        end = (start + capacity).min(list.len());
    }
    let above = start;
    let below = list.len().saturating_sub(end);
    let mut left: Vec<Vec<Seg>> = Vec::new();
    let mut hits = Vec::new();
    if rows >= 3 && above > 0 {
        left.push(vec![seg(g2(), format!("… ↑{above} above"))]);
        hits.push(None);
    }
    for (row, hit) in &list[start..end] {
        left.push(row.clone());
        hits.push(*hit);
    }
    if rows >= 3 && below > 0 {
        left.push(vec![seg(g2(), format!("… +{below} more"))]);
        hits.push(None);
    }
    let mut right = detail.to_vec();
    if right.len() > rows {
        right.truncate(rows);
        right[rows - 1] = vec![seg(g2(), format!("… +{} lines", detail.len() - rows + 1))];
    }
    two_col(&left, &right, list_w, 2)
        .into_iter()
        .enumerate()
        .take(rows)
        .map(|(i, line)| {
            let row = PanelRow::plain(line);
            match hits.get(i).copied().flatten() {
                Some(index) => row.with_hit(PanelHit::Row(section, index)),
                None => row,
            }
        })
        .collect()
}

/// Full visible cursor-list length for sections that window inside their body.
pub(super) fn list_len(section: Section, ctx: &SectionCtx) -> Option<usize> {
    match section {
        Section::Files => Some(misc::files_len(ctx)),
        Section::Pipeline => Some(if ctx.ui.width == crate::layout::PanelWidth::Normal {
            0
        } else {
            ctx.model.dispatches.lanes.len() + 1
        }),
        Section::Problems => Some(ctx.model.panel.diagnostics.len()),
        Section::Jobs => Some(ctx.model.panel.task_specs.len()),
        Section::Issues => Some(issues::sorted_issues(ctx).len()),
        Section::Ci => {
            Some(ci::display_runs_for_lane(&ctx.model.panel, ctx.pipeline_lane.as_deref()).len())
        }
        Section::Hosts => Some(ctx.model.panel.hosts.len()),
        Section::Environments => Some(ctx.model.panel.environments.len()),
        Section::Notifications => {
            Some(notifications::visible_indices(&ctx.model.panel, ctx.ui).len())
        }
        Section::Logs => Some(logs::visible_lines(&ctx.model.panel, ctx.ui).count()),
        Section::MergeQueue => {
            Some(merge_queue::visible_indices(ctx.model, ctx.pipeline_lane.as_deref()).len())
        }
        Section::Share => Some(ctx.model.shares.len()),
        Section::Forward => {
            Some(ctx.model.forwards.len() + usize::from(ctx.model.preview.is_some()))
        }
        Section::Across => Some(
            ctx.model
                .panel
                .across
                .rows()
                .iter()
                .filter(|row| {
                    matches!(
                        row,
                        thegn_core::aggregate::AggRow::Excerpt(i)
                            if ctx.model.panel.across.jump_target(*i).is_some()
                    )
                })
                .count(),
        ),
        Section::Tests => Some(ctx.ui.tests.visible_indices().len()),
        Section::Sandbox => Some(
            crate::handlers::sandbox_panel::visible_containers(
                &ctx.model.containers,
                &ctx.model.active_container_name,
                ctx.model.panel.scope.system_all,
            )
            .len(),
        ),
        _ => None,
    }
}

/// Wrap plain text at words and middle-dot separators by display width — the
/// detail-column body wrapper shared by the Full list+detail views. A single
/// word may exceed the width, but is never split. Capped at 12 chunks so a
/// runaway line never eats the whole column.
pub(super) fn wrap_text(s: &str, w: usize) -> Vec<String> {
    let w = w.max(4);
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        let chunk = seg::take_cols(rest, w);
        if chunk.len() == rest.len() {
            out.push(rest.to_string());
            break;
        }
        let dot_end = chunk.rfind('·').map(|at| at + '·'.len_utf8());
        let space_end = chunk
            .char_indices()
            .rfind(|(_, ch)| ch.is_whitespace())
            .map(|(at, ch)| at + ch.len_utf8());
        let boundary = dot_end.or(space_end);
        let end = match boundary {
            Some(end) => end,
            None => {
                let next_boundary = rest
                    .char_indices()
                    .find(|(_, ch)| ch.is_whitespace() || *ch == '·')
                    .map(|(at, _)| at);
                next_boundary.unwrap_or(rest.len())
            }
        };
        let end = if end == 0 { chunk.len() } else { end };
        let line = rest[..end].trim_end();
        // A leading whitespace-only chunk is only a wrap boundary, not a
        // display line. Keep indentation above when the full line fits.
        if !line.is_empty() {
            out.push(line.to_string());
        }
        rest = rest[end..].trim_start();
        if out.len() >= 12 {
            break;
        }
    }
    out
}

/// A hint row built from a git context's key table (the same data that
/// drives dispatch, so the hints can never drift).
pub(super) fn context_hint_row(view: crate::panel::gitui::GitView) -> PanelRow {
    let keys = crate::panel::gitui::context_keys(view);
    let pairs: Vec<(&str, &str)> = keys.iter().take(5).map(|c| (c.chord, c.label)).collect();
    hint_row(&pairs)
}

/// The live filter line for a git list view (`❯ query  n/m`), when `/` is
/// active on it.
pub(super) fn filter_row(
    ui: &PanelUi,
    view: crate::panel::gitui::GitView,
    total: usize,
) -> Option<PanelRow> {
    let f = ui.git.filter.as_ref().filter(|f| f.view == view)?;
    let shown = f.map.len();
    Some(PanelRow::plain(Line::split(
        vec![
            seg(ac(), "❯ "),
            seg(t(), f.query.clone()).bold(),
            if f.editing {
                crate::seg::caret()
            } else {
                sp(0)
            },
        ],
        vec![seg(g2(), format!("{shown}/{total}"))],
    )))
}

/// The display-ordered source indices of a git list under its filter
/// (identity when no filter is live on `view`).
pub(super) fn filtered_indices(
    ui: &PanelUi,
    view: crate::panel::gitui::GitView,
    len: usize,
    label: impl Fn(usize) -> String,
) -> Vec<usize> {
    match &ui.git.filter {
        Some(f) if f.view == view && !f.query.is_empty() => {
            let labels: Vec<String> = (0..len).map(label).collect();
            crate::panel::gitui::fuzzy_filter(&labels, &f.query)
        }
        _ => (0..len).collect(),
    }
}

// ---- summaries (the closed row's right side) -------------------------------

pub fn summary(section: Section, model: &crate::chrome::FrameModel) -> Vec<Seg> {
    let data = &model.panel;
    match section {
        Section::Changes => {
            // Sum only the user's OWN edits — a live merge's incoming block is
            // collapsed in the body, and counting it made the closed chip read
            // "+4102 −1180" over a body showing three local files.
            let add = |total, amount| match total {
                thegn_svc::git::DiffCount::Exact(value) => value
                    .checked_add(amount)
                    .map(thegn_svc::git::DiffCount::Exact)
                    .unwrap_or(thegn_svc::git::DiffCount::Capped),
                state => state,
            };
            let (a, del) = data.changes.iter().filter(|c| !c.incoming).fold(
                (
                    thegn_svc::git::DiffCount::Exact(0),
                    thegn_svc::git::DiffCount::Exact(0),
                ),
                |(a, d), c| {
                    if c.count == thegn_svc::git::DiffCount::Binary {
                        (a, d)
                    } else if c.count == thegn_svc::git::DiffCount::Unavailable {
                        let unavailable = |total| match total {
                            thegn_svc::git::DiffCount::Capped => total,
                            _ => thegn_svc::git::DiffCount::Unavailable,
                        };
                        (unavailable(a), unavailable(d))
                    } else {
                        (add(a, c.added), add(d, c.deleted))
                    }
                },
            );
            if data.diff_unavailable {
                vec![seg(hue(Hue::Amber), "unavailable")]
            } else if data.changes.is_empty() {
                vec![seg(g(), "clean")]
            } else if matches!(a, thegn_svc::git::DiffCount::Capped)
                || matches!(del, thegn_svc::git::DiffCount::Capped)
            {
                vec![seg(hue(Hue::Amber), "capped")]
            } else if matches!(a, thegn_svc::git::DiffCount::Unavailable)
                || matches!(del, thegn_svc::git::DiffCount::Unavailable)
            {
                vec![seg(hue(Hue::Amber), "unavailable")]
            } else if matches!(a, thegn_svc::git::DiffCount::Exact(0))
                && matches!(del, thegn_svc::git::DiffCount::Exact(0))
            {
                // All-untracked (numstat never counts new files) or incoming-
                // only: a count reads better than a meaningless "+0 −0".
                let n = data.changes.iter().filter(|c| !c.incoming).count();
                vec![seg(g(), format!("{n} file(s)"))]
            } else {
                vec![
                    seg(
                        hue(Hue::Green),
                        format!(
                            "+{}",
                            match a {
                                thegn_svc::git::DiffCount::Exact(value) => value,
                                _ => 0,
                            }
                        ),
                    ),
                    seg(g(), " "),
                    seg(
                        hue(Hue::Red),
                        format!(
                            "−{}",
                            match del {
                                thegn_svc::git::DiffCount::Exact(value) => value,
                                _ => 0,
                            }
                        ),
                    ),
                ]
            }
        }
        Section::Commits => match data.commits.first() {
            Some(c) => vec![
                seg(ac(), display_cell(&c.short)),
                seg(g(), format!(" {}", truncate_summary(&c.subject, 18))),
            ],
            None => vec![seg(g2(), "—")],
        },
        Section::Branches => {
            let n = data.branches.len();
            let prs = data.branches.iter().filter(|b| b.pr.is_some()).count();
            if prs > 0 {
                vec![
                    seg(g(), format!("{n} · ")),
                    // No bullet: the green hue already carries "has open PRs",
                    // and the U+2B24 that used to lead this ran wider than its
                    // one-cell advance, bleeding into the count.
                    seg(hue(Hue::Green), format!("{prs} pr")),
                ]
            } else if n > 0 {
                vec![seg(g(), n.to_string())]
            } else {
                vec![seg(g2(), "—")]
            }
        }
        Section::Stash => {
            // `stash_count` is fetched unconditionally in the git fan-out, so the
            // summary populates even while the (lazily-loaded) Stash list is empty.
            if data.stash_unknown {
                vec![seg(g2(), "unavailable")]
            } else if data.stash_count == 0 {
                vec![seg(g2(), "—")]
            } else {
                vec![seg(g(), data.stash_count.to_string())]
            }
        }
        Section::Pr => match &data.pr {
            Some(pr) => {
                let (mut pass, mut fail, mut pend) = (0u32, 0u32, 0u32);
                for c in &data.checks {
                    match c.state {
                        super::CheckState::Pass => pass += 1,
                        super::CheckState::Fail => fail += 1,
                        super::CheckState::Pending => pend += 1,
                    }
                }
                let mut v = vec![
                    seg(g(), format!("#{} ", pr.number)),
                    seg(
                        pr_state_hue(&pr.state, pr.is_draft),
                        pr.state.to_lowercase(),
                    ),
                ];
                if pass + fail + pend > 0 {
                    v.push(seg(g(), " · "));
                    v.push(seg(hue(Hue::Green), format!("✓{pass}")));
                    if fail > 0 {
                        v.push(seg(g(), " "));
                        v.push(seg(hue(Hue::Red), format!("✗{fail}")));
                    }
                    if pend > 0 {
                        v.push(seg(g(), " "));
                        v.push(seg(hue(Hue::Amber), format!("…{pend}")));
                    }
                }
                let unresolved = data.threads.iter().filter(|t| !t.resolved).count();
                if unresolved > 0 {
                    v.push(seg(g(), " "));
                    v.push(seg(hue(Hue::Amber), format!("⊘{unresolved}")));
                }
                v
            }
            None => vec![seg(g(), "no pr")],
        },
        Section::Ci => {
            if data.ci_runs.is_empty() {
                vec![seg(g2(), "—")]
            } else {
                // Current state (latest run per workflow), matching the badge
                // and body rollups — never a wall of historical failures. The
                // leading glyph is the rollup's WORST state (a red chip when
                // any workflow fails), not whichever run happens to be newest.
                let sum = thegn_core::ci::current_summary(&data.ci_runs);
                let worst = if sum.failed > 0 {
                    thegn_core::ci::CiState::Fail
                } else if sum.running > 0 {
                    thegn_core::ci::CiState::Running
                } else if sum.pending > 0 {
                    thegn_core::ci::CiState::Pending
                } else if sum.passed > 0 {
                    thegn_core::ci::CiState::Pass
                } else {
                    thegn_core::ci::CiState::Skipped
                };
                let mut v = vec![ci::state_glyph(worst)];
                v.push(seg(g(), format!(" {}", sum.passed)));
                if sum.failed > 0 {
                    v.push(seg(g(), " "));
                    v.push(seg(hue(Hue::Red), format!("✗{}", sum.failed)));
                }
                if sum.running > 0 {
                    v.push(seg(g(), " "));
                    v.push(seg(hue(Hue::Amber), format!("●{}", sum.running)));
                }
                if sum.pending > 0 {
                    v.push(seg(g(), " "));
                    v.push(seg(g2(), format!("○{}", sum.pending)));
                }
                // Cancelled/skipped: rendered (dim) rather than silently
                // dropped, so the chip's numbers always add up to the
                // workflow count.
                if sum.other > 0 {
                    v.push(seg(g(), " "));
                    v.push(seg(g2(), format!("⊘{}", sum.other)));
                }
                v
            }
        }
        Section::MergeQueue => {
            let q = &data.merge_queue;
            if q.is_empty() {
                vec![seg(g2(), "—")]
            } else {
                let mut landed = 0;
                let mut held = 0;
                let mut active = 0;
                for row in q {
                    match thegn_core::attention::MqStatus::parse(&row.status) {
                        Some(status) => match status {
                            thegn_core::attention::MqStatus::Landed => landed += 1,
                            thegn_core::attention::MqStatus::Deferred
                            | thegn_core::attention::MqStatus::GateFailed
                            | thegn_core::attention::MqStatus::GateError
                            | thegn_core::attention::MqStatus::AgentBlocked
                            | thegn_core::attention::MqStatus::NeedsHuman => held += 1,
                            thegn_core::attention::MqStatus::Queued
                            | thegn_core::attention::MqStatus::Folding
                            | thegn_core::attention::MqStatus::Verifying
                            | thegn_core::attention::MqStatus::AgentRunning
                            | thegn_core::attention::MqStatus::Ready => active += 1,
                        },
                        None => held += 1,
                    }
                }
                let mut v: Vec<crate::seg::Seg> = Vec::new();
                if landed > 0 {
                    v.push(seg(hue(Hue::Green), format!("✓{landed}")));
                }
                if held > 0 {
                    if !v.is_empty() {
                        v.push(seg(g(), " "));
                    }
                    v.push(seg(hue(Hue::Red), format!("⚑{held}")));
                }
                if active > 0 {
                    if !v.is_empty() {
                        v.push(seg(g(), " "));
                    }
                    v.push(seg(hue(Hue::Amber), format!("●{active}")));
                }
                if v.is_empty() {
                    v.push(seg(g2(), "—"));
                }
                v
            }
        }
        Section::PrQueue => {
            let q = &data.pr_queue;
            if q.is_empty() {
                return vec![seg(g2(), "—")];
            }
            let count = |f: &dyn Fn(&str) -> bool| q.iter().filter(|r| f(&r.status)).count();
            let ready = count(&|s| s == "ready" || s == "merged");
            // `needs_human` and a red blocker are the same call to action here:
            // this PR is not going to move without you.
            let stuck = count(&|s| matches!(s, "needs_human" | "blocked_ci" | "blocked_conflict"));
            let waiting = count(&|s| matches!(s, "blocked_review" | "agent_running" | "merging"));
            let mut v: Vec<crate::seg::Seg> = Vec::new();
            if ready > 0 {
                v.push(seg(hue(Hue::Green), format!("✓{ready}")));
            }
            if stuck > 0 {
                if !v.is_empty() {
                    v.push(seg(g(), " "));
                }
                v.push(seg(hue(Hue::Red), format!("⚑{stuck}")));
            }
            if waiting > 0 {
                if !v.is_empty() {
                    v.push(seg(g(), " "));
                }
                v.push(seg(hue(Hue::Amber), format!("●{waiting}")));
            }
            if v.is_empty() {
                v.push(seg(g2(), "—"));
            }
            v
        }
        Section::Files => {
            let loc = model
                .loc
                .as_ref()
                .map(|r| compact_count(r.total_code as u64));
            if matches!(data.files_load, crate::panel::gitui::DocLoad::Failed(_)) {
                return vec![seg(g(), "? files")];
            }
            match (data.file_count, loc) {
                (Some(n), Some(loc)) => vec![seg(g(), format!("{n} · {loc} loc"))],
                (None, Some(loc)) => vec![seg(g(), format!("{loc} loc"))],
                _ => vec![seg(g(), format!("{} changed", data.changes.len()))],
            }
        }
        Section::Jobs => {
            let specs = &data.task_specs;
            let runs = &data.task_last_runs;
            if specs.is_empty() {
                vec![seg(g2(), "none")]
            } else {
                // Only the configured tasks: the loop-owned run records
                // outlive a worktree switch or a removed `[[tasks]]` entry,
                // and the body lists specs, so a stale record must not light
                // the chip (or count past the `/N` denominator).
                let mut seen = std::collections::HashSet::new();
                let current: Vec<_> = specs
                    .iter()
                    .filter_map(|spec| {
                        seen.insert(spec.name.as_str())
                            .then(|| runs.get(&spec.name))
                            .flatten()
                    })
                    .collect();
                let running = current.iter().filter(|r| r.running).count();
                let failed = current
                    .iter()
                    .filter(|r| {
                        !r.running && r.end != crate::task::RunEnd::Stopped && r.exit_code != 0
                    })
                    .count();
                if running > 0 {
                    vec![
                        seg(hue(Hue::Amber), format!("… {running}")),
                        seg(g(), format!("/{}", specs.len())),
                    ]
                } else if failed > 0 {
                    vec![
                        seg(hue(Hue::Red), format!("✗ {failed}")),
                        seg(g(), format!("/{}", specs.len())),
                    ]
                } else {
                    vec![seg(g(), specs.len().to_string())]
                }
            }
        }
        Section::Tests => match &data.tests {
            Some(t) if t.passed + t.failed + t.skipped > 0 => {
                let mut v = vec![seg(hue(Hue::Green), format!("✓ {}", t.passed))];
                if t.failed > 0 {
                    v.push(seg(g(), " · "));
                    v.push(seg(hue(Hue::Red), format!("✗ {}", t.failed)));
                }
                if t.skipped > 0 {
                    v.push(seg(g(), format!(" · {} skip", t.skipped)));
                }
                v
            }
            _ => vec![seg(g(), "not run")],
        },
        Section::Sandbox => {
            // Summarise the ACTIVE worktree's sandbox — the same match the
            // body uses. The old "any of our containers anywhere" check lit
            // the chip green for a sibling worktree's container while the
            // body said "not sandboxed" (and vice versa for bwrap).
            let active = model
                .containers
                .iter()
                .find(|c| c.ours && c.name == model.active_container_name);
            match active {
                Some(c) => vec![
                    seg(hue(Hue::Green), "●"),
                    seg(g(), format!(" {}", c.backend)),
                ],
                None => {
                    let backend = model.active_sandbox_backend.as_str();
                    match thegn_core::sandbox::Backend::parse(backend) {
                        Some(b) if b.is_host_toolchain() => {
                            vec![seg(hue(Hue::Green), "●"), seg(g(), format!(" {backend}"))]
                        }
                        Some(b) if b.is_oci() => vec![seg(g(), format!("◌ {backend}"))],
                        _ => vec![seg(g2(), "○ off")],
                    }
                }
            }
        }
        Section::Hosts => hosts::summary(model),
        Section::Environments => environments::summary(model),
        Section::Telemetry => {
            let s = &model.stats;
            match (s.cpu_pct, s.mem_gib) {
                (Some(c), Some((u, t))) if t > 0.0 => vec![seg(
                    g(),
                    format!("cpu {c}% · mem {}%", ((u / t) * 100.0).round() as u32),
                )],
                (Some(c), _) => vec![seg(g(), format!("cpu {c}%"))],
                _ => vec![seg(g2(), "—")],
            }
        }
        Section::Keys => vec![seg(g2(), "?")],
        Section::Help => vec![seg(g2(), model.chord("help").to_string())],
        Section::Mine => {
            let rows =
                my_work::visible_rows(model, crate::panel::scope::pipeline_lane().as_deref());
            if rows.is_empty() {
                vec![seg(g2(), "clear")]
            } else {
                use thegn_core::work::WorkGroup;
                let reviews = rows
                    .iter()
                    .filter(|r| r.group == WorkGroup::ReviewRequested)
                    .count();
                let mut v = vec![seg(g(), rows.len().to_string())];
                if reviews > 0 {
                    v.push(seg(g(), " · "));
                    v.push(seg(hue(Hue::Amber), format!("⊙{reviews} rev")));
                }
                v
            }
        }
        Section::Pipeline => pipeline::summary(model),
        Section::Across => {
            let s = model.panel.across.summary();
            if s.failures + s.dirty + s.matches == 0 {
                vec![seg(g2(), "clear")]
            } else {
                let mut v = Vec::new();
                if s.failures > 0 {
                    v.push(seg(hue(Hue::Red), format!("{}✗", s.failures)));
                }
                if s.dirty > 0 {
                    v.push(seg(hue(Hue::Amber), format!(" {}●", s.dirty)));
                }
                if s.matches > 0 {
                    v.push(seg(g(), format!(" {}·", s.matches)));
                }
                v
            }
        }
        Section::Issues => {
            let n = model.panel.tracker_issues.len();
            let open = model
                .panel
                .tracker_issues
                .iter()
                .filter(|i| i.status.is_active())
                .count();
            let linked = model.panel.tracker_links.len();
            if !model.panel.issues_configured {
                vec![seg(g2(), "off")]
            } else if n == 0 {
                match &model.panel.tracker_load {
                    crate::panel::gitui::DocLoad::Pending => vec![seg(g2(), "…")],
                    crate::panel::gitui::DocLoad::Ready => vec![seg(g2(), "clear")],
                    crate::panel::gitui::DocLoad::Failed(_) => vec![seg(g2(), "failed")],
                }
            } else {
                let mut summary = if linked > 0 {
                    vec![
                        seg(hue(Hue::Amber), format!("◈{linked} ")),
                        seg(g(), format!("{open}/{n}")),
                    ]
                } else {
                    vec![seg(g(), format!("{open} open"))]
                };
                if !model.panel.tracker_partial.is_empty() {
                    summary.push(seg(hue(Hue::Amber), " partial".to_string()));
                }
                summary
            }
        }
        Section::Notifications => {
            // Red ⚑ flag for attention (Alert) only; a dim "N unread" for Notice;
            // Info never counts toward the loud states, so an inbox of only
            // lifecycle events stays quiet — but it must not claim "inbox
            // zero" while the open list shows unread rows: those surface as a
            // dim low-priority count instead.
            let counts = model.panel.notification_counts();
            let alert = counts.alert;
            let unread = counts.alert + counts.notice;
            let raw_unread = counts.info;
            if alert > 0 {
                vec![seg(hue(Hue::Red), format!("⚑ {alert}"))]
            } else if unread > 0 {
                vec![seg(f(), format!("{unread} unread"))]
            } else if raw_unread > 0 {
                vec![seg(g2(), format!("{raw_unread} low"))]
            } else {
                vec![seg(g2(), "inbox zero")]
            }
        }
        Section::Logs => {
            let (n, errors) = logs::scoped_counts(
                &model.panel.log_lines_structured,
                model.panel.scope.system_all,
                &model.panel.scope.active_wt_tag,
            );
            if model.panel.log_lines_structured.is_empty() {
                vec![seg(g2(), "off")]
            } else if n == 0 {
                vec![seg(g2(), "0 lines")]
            } else if errors > 0 {
                vec![
                    seg(hue(Hue::Red), format!("✗ {errors}")),
                    seg(g(), format!(" · {n}")),
                ]
            } else {
                vec![seg(g(), format!("{n} lines"))]
            }
        }
        Section::Problems => {
            let n = model.panel.diagnostics.len();
            let errors = model
                .panel
                .diagnostics
                .iter()
                .filter(|d| d.severity == super::Severity::Error)
                .count();
            let warnings = model
                .panel
                .diagnostics
                .iter()
                .filter(|d| d.severity == super::Severity::Warning)
                .count();
            if n == 0 {
                vec![seg(g2(), "clean")]
            } else if errors > 0 {
                vec![
                    seg(hue(Hue::Red), format!("✗ {errors}")),
                    if warnings > 0 {
                        seg(g(), format!("  ⚠ {warnings}"))
                    } else {
                        seg(g(), String::new())
                    },
                ]
            } else if warnings > 0 {
                vec![seg(hue(Hue::Amber), format!("⚠ {warnings}"))]
            } else {
                // Info/hint only: nothing to warn about, but not clean either.
                vec![seg(g(), n.to_string())]
            }
        }
        Section::Symbols => {
            let n = model.panel.symbols.len();
            if n == 0 {
                vec![seg(g2(), "—")]
            } else {
                vec![seg(g(), n.to_string())]
            }
        }
        Section::Usage => {
            // The peak across every account — the same number the statusbar
            // badge shows, so the closed row and the chip can never disagree.
            match thegn_core::usage::peak_across(&model.usage) {
                Some((_, w)) => {
                    let cfg = &model.usage_cfg;
                    let fg = match thegn_core::usage::tone_at(
                        w.used_percent,
                        cfg.warn_percent,
                        cfg.crit_percent,
                    ) {
                        thegn_core::usage::UsageTone::Ok => hue(Hue::Green),
                        thegn_core::usage::UsageTone::Warn => hue(Hue::Amber),
                        thegn_core::usage::UsageTone::Crit => hue(Hue::Red),
                    };
                    vec![seg(fg, format!("{:.0}%", w.used_percent))]
                }
                None => vec![seg(g2(), "\u{2014}")],
            }
        }
        Section::Media => match &model.panel.media {
            Some(m) => {
                use thegn_core::media::PlaybackState;
                let fg = match m.state {
                    PlaybackState::Playing => hue(Hue::Green),
                    PlaybackState::Paused => hue(Hue::Amber),
                    PlaybackState::Stopped => g2(),
                };
                vec![
                    seg(fg, format!("{} ", m.state.glyph())),
                    seg(g(), truncate_summary(&m.now_playing(), 22)),
                ]
            }
            None => vec![seg(g2(), "—")],
        },
        Section::Share => {
            let up = model.shares.iter().filter(|s| s.url.is_some()).count();
            let failed = model.shares.iter().filter(|s| s.failed).count();
            if up > 0 {
                vec![seg(hue(Hue::Teal), format!("\u{21c5} {up}"))]
            } else if failed > 0 {
                vec![seg(hue(Hue::Red), "✗ failed".to_string())]
            } else {
                vec![seg(g2(), "off")]
            }
        }
        Section::Forward => {
            if let Some(preview) = &model.preview {
                let tone = match preview.status {
                    thegn_core::preview::PreviewStatus::Up => hue(Hue::Green),
                    thegn_core::preview::PreviewStatus::Seen => hue(Hue::Amber),
                    thegn_core::preview::PreviewStatus::Down => hue(Hue::Red),
                    thegn_core::preview::PreviewStatus::Unknown => hue(Hue::Amber),
                };
                vec![seg(
                    tone,
                    format!(
                        ":{} {}",
                        preview.port,
                        thegn_core::preview::status_label(preview.status, preview.source)
                    ),
                )]
            } else if !model.forwards.is_empty() {
                vec![seg(
                    hue(Hue::Teal),
                    format!("\u{21c5} {}", model.forwards.len()),
                )]
            } else {
                vec![seg(g2(), "—")]
            }
        }
    }
}

fn pr_state_hue(state: &str, draft: bool) -> Tok {
    if draft {
        return hue(Hue::Amber);
    }
    match state {
        "OPEN" => hue(Hue::Green),
        "MERGED" | "CLOSED" => hue(Hue::Purple),
        _ => hue(Hue::Amber),
    }
}

/// Clip a summary string to `max` chars with an ellipsis.
fn truncate_summary(s: &str, max: usize) -> String {
    display_clip(s, max)
}

fn compact_count(n: u64) -> String {
    // Promote at the rounding edge: 999_950 rounds to "1000.0k" otherwise.
    if n >= 999_950 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

// ---- content dispatch -------------------------------------------------------

/// Whether a section's builder branches on `ctx.deep()` / `ctx.full()` — i.e.
/// has a richer view one `e` keypress away. Exhaustive on purpose: a new
/// section must decide.
pub(crate) fn has_deep_view(section: Section) -> bool {
    match section {
        Section::Changes
        | Section::Commits
        | Section::Branches
        | Section::Stash
        | Section::Pr
        | Section::Ci
        | Section::MergeQueue
        | Section::Files
        | Section::Problems
        | Section::Jobs
        | Section::Tests
        | Section::Symbols
        | Section::Sandbox
        | Section::Hosts
        | Section::Environments
        | Section::Share
        | Section::Forward
        | Section::Telemetry
        | Section::Keys
        | Section::Mine
        | Section::Pipeline
        | Section::Across
        | Section::Issues
        | Section::Notifications
        | Section::Logs
        | Section::Media
        | Section::Usage => true,
        Section::PrQueue | Section::Help => false,
    }
}

/// A section's content rows for the current view.
pub fn content(section: Section, ctx: &SectionCtx) -> Vec<PanelRow> {
    if let Some(reason) = ctx.ui.off_reason(section) {
        return vec![PanelRow::plain(Line::segs(vec![seg(
            g2(),
            format!("{} is off: {reason}", section.label()),
        )]))];
    }
    match section {
        Section::Changes => changes::content(ctx),
        Section::Commits => commits::content(ctx),
        Section::Branches => branches::content(ctx),
        Section::Stash => stash::content(ctx),
        Section::Pr => git::content(ctx),
        Section::Ci => ci::content(ctx),
        Section::MergeQueue => merge_queue::content(ctx),
        Section::PrQueue => pr_queue::content(ctx),
        Section::Files => misc::files(ctx),
        Section::Problems => problems::content(ctx),
        Section::Jobs => tasks::content(ctx),
        Section::Tests => misc::tests(ctx),
        Section::Symbols => symbols::content(ctx),
        Section::Sandbox => misc::sandbox(ctx),
        Section::Hosts => hosts::content(ctx),
        Section::Environments => environments::content(ctx),
        Section::Share => misc::share(ctx),
        Section::Forward => misc::forward(ctx),
        Section::Telemetry => telemetry::content(ctx),
        Section::Keys => keys::content(ctx),
        Section::Help => help::content(ctx),
        Section::Pipeline => pipeline::content(ctx),
        Section::Mine => my_work::content(ctx),
        Section::Across => across::content(ctx),
        Section::Issues => issues::content(ctx),
        Section::Notifications => notifications::content(ctx),
        Section::Logs => logs::content(ctx),
        Section::Media => media::content(ctx),
        Section::Usage => usage::content(ctx),
    }
}

/// The scroll bounds and navigation ownership for hitless panel bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollExtent {
    pub max: usize,
    pub owns_nav: bool,
}

/// The body height shared by rendering and scroll routing.
pub fn scroll_viewport(
    model: &crate::chrome::FrameModel,
    ui: &PanelUi,
    cols: usize,
    rows: usize,
) -> usize {
    let header_rows = crate::panel::frame::header_rows(model, false, cols).len();
    if ui.width == crate::layout::PanelWidth::Full {
        crate::panel::budget::allocate_full(
            rows.saturating_sub(1),
            header_rows,
            rail_row_count(ui, cols),
        )
        .body_rows
    } else {
        rows.saturating_sub(1 + header_rows + ui.visible_section_count() + 2)
    }
}

fn rail_row_count(ui: &PanelUi, cols: usize) -> usize {
    let visible: Vec<_> = ui
        .tab_sections()
        .into_iter()
        .map(|section| section.label())
        .collect();
    let mut rows = 0;
    let mut x = 1usize;
    for (i, label) in visible.iter().enumerate() {
        let entry_width = crate::panel::section_digit(i).map_or(0, |_| 2) + label.chars().count();
        let separator_width = if x > 1 { 3 } else { 0 };
        if x + separator_width + entry_width > cols.saturating_sub(1) && x > 1 {
            rows += 1;
            x = 1;
        } else if separator_width > 0 {
            x += separator_width;
        }
        x += entry_width;
    }
    if visible.is_empty() { rows } else { rows + 1 }
}

pub fn scroll_moves(ext: ScrollExtent, up: bool, scroll: usize) -> bool {
    if up { scroll > 0 } else { scroll < ext.max }
}

/// Apply one body-scroll key, returning the clamped target when the key belongs
/// to this scroll extent.
pub fn scroll_step(
    ext: ScrollExtent,
    key: &termwiz::input::KeyCode,
    mods: termwiz::input::Modifiers,
    scroll: usize,
    page: usize,
) -> Option<usize> {
    let amount = match *key {
        termwiz::input::KeyCode::PageDown if mods.is_empty() => page,
        termwiz::input::KeyCode::PageUp if mods.is_empty() => page,
        termwiz::input::KeyCode::Char('d') if mods == termwiz::input::Modifiers::CTRL => {
            (page / 2).max(1)
        }
        termwiz::input::KeyCode::Char('u') if mods == termwiz::input::Modifiers::CTRL => {
            (page / 2).max(1)
        }
        termwiz::input::KeyCode::Home if mods.is_empty() && ext.owns_nav => {
            return Some(0);
        }
        termwiz::input::KeyCode::End if mods.is_empty() && ext.owns_nav => {
            return Some(ext.max);
        }
        termwiz::input::KeyCode::Char('g') if mods.is_empty() && ext.owns_nav => {
            return Some(0);
        }
        termwiz::input::KeyCode::Char('G')
            if !mods.contains(termwiz::input::Modifiers::CTRL)
                && !mods.contains(termwiz::input::Modifiers::ALT)
                && ext.owns_nav =>
        {
            return Some(ext.max);
        }
        termwiz::input::KeyCode::Char('j') if mods.is_empty() && ext.owns_nav => 1,
        termwiz::input::KeyCode::Char('k') if mods.is_empty() && ext.owns_nav => 1,
        _ => return None,
    };
    let up = matches!(
        *key,
        termwiz::input::KeyCode::PageUp
            | termwiz::input::KeyCode::Char('u')
            | termwiz::input::KeyCode::Char('k')
    );
    if up {
        Some(scroll.min(ext.max).saturating_sub(amount))
    } else {
        Some(scroll.saturating_add(amount).min(ext.max))
    }
}

/// Returns the viewport's maximum scroll and whether it owns j/k and g/G.
pub fn scroll_extent(
    section: Section,
    model: &crate::chrome::FrameModel,
    ui: &PanelUi,
    cols: usize,
    rows: usize,
) -> Option<ScrollExtent> {
    let ctx = SectionCtx {
        pipeline_lane: crate::panel::scope::pipeline_lane(),
        model,
        ui,
        cols: cols.saturating_sub(if ui.width == crate::layout::PanelWidth::Full {
            2
        } else {
            3
        }),
        rows,
    };
    let viewport = scroll_viewport(model, ui, cols, rows);
    match section {
        Section::Help => Some(ScrollExtent {
            max: help::line_count(&ctx).saturating_sub(viewport.saturating_sub(2)),
            owns_nav: true,
        }),
        Section::Telemetry => Some(ScrollExtent {
            max: telemetry::row_count(&ctx).saturating_sub(viewport.saturating_sub(1)),
            owns_nav: true,
        }),
        Section::Keys
            if matches!(
                ui.width,
                crate::layout::PanelWidth::Half | crate::layout::PanelWidth::Full
            ) =>
        {
            let lines = keys::line_count(&ctx);
            let visible = if ui.width == crate::layout::PanelWidth::Full {
                viewport.saturating_sub(2)
            } else {
                viewport
            };
            Some(ScrollExtent {
                max: lines.saturating_sub(visible),
                owns_nav: true,
            })
        }
        Section::Stash | Section::Commits
            if matches!(
                ui.width,
                crate::layout::PanelWidth::Half | crate::layout::PanelWidth::Full
            ) =>
        {
            let max = if section == Section::Stash {
                ui.git
                    .stash_diff
                    .as_ref()
                    .map(|(_, text)| text.lines().count().saturating_sub(1))
                    .unwrap_or(0)
            } else if matches!(
                ui.git.focus,
                super::gitui::GitView::CommitFiles | super::gitui::GitView::PatchBuilding
            ) {
                ui.git
                    .commit_files
                    .get(ui.git.cur.commit_files)
                    .and_then(|(path, _, _)| ui.git.patch_docs.get(path))
                    .map(|doc| doc.diff.lines().count().saturating_sub(1))
                    .unwrap_or(0)
            } else {
                ui.git
                    .commit_show
                    .as_ref()
                    .filter(|(key, _)| ui.git.commit_show_key.as_ref() == Some(key))
                    .and_then(|(_, result)| result.as_ref().ok())
                    .map(|text| text.lines().count().saturating_sub(1))
                    .unwrap_or(0)
            };
            Some(ScrollExtent {
                max,
                owns_nav: false,
            })
        }
        _ => None,
    }
}

/// The review threads the git section displays for a view — render and the
/// loop's Enter handler share this filter so they can never drift.
pub fn visible_threads(
    data: &PanelData,
    deep: bool,
) -> impl Iterator<Item = &thegn_core::forge::model::ReviewThreadRow> {
    let cap = if deep { 4 } else { 2 };
    data.threads
        .iter()
        .filter(move |t| !t.resolved || deep)
        .take(cap)
}

#[cfg(test)]
mod spec {
    use super::*;
    use crate::chrome::FrameModel;
    use crate::layout::PanelWidth;
    use crate::panel::docs::{GitDocs, PanelDocs};

    #[test]
    fn has_deep_view_marks_sections_with_richer_views() {
        assert!(has_deep_view(Section::Changes));
        assert!(has_deep_view(Section::Commits));
        assert!(has_deep_view(Section::Usage));
        assert!(!has_deep_view(Section::Help));
        assert!(!has_deep_view(Section::PrQueue));
    }

    fn model() -> FrameModel {
        let mut m = FrameModel::default();
        m.panel.branch = "feat/views".into();
        m.panel.symbols_file = "src/lib.rs".into();
        m.panel.symbols = vec![
            crate::panel::SymbolRow {
                kind: "struct".into(),
                name: "Views".into(),
                file: "src/lib.rs".into(),
                line: 1,
                col: 7,
                depth: 0,
            },
            crate::panel::SymbolRow {
                kind: "fn".into(),
                name: "render".into(),
                file: "src/lib.rs".into(),
                line: 12,
                col: 7,
                depth: 1,
            },
        ];
        m.panel.changes = vec![ChangeRow {
            status: "M".into(),
            stage: Stage::Unstaged,
            dir: "src/".into(),
            name: "lib.rs".into(),
            path: "src/lib.rs".into(),
            added: 10,
            deleted: 2,
            count: thegn_svc::git::DiffCount::Exact(12),
            submodule: None,
            added_in_index: false,
            incoming: false,
        }];
        m.panel.ci_runs = vec![thegn_core::ci::CiRun {
            id: "100".into(),
            name: "CI".into(),
            event: "push".into(),
            branch: "feat/views".into(),
            state: thegn_core::ci::CiState::Fail,
            started_at: Some("2026-06-25T10:00:00Z".into()),
            finished_at: Some("2026-06-25T10:02:00Z".into()),
            jobs: vec![thegn_core::ci::CiJob {
                id: "1".into(),
                name: "build".into(),
                state: thegn_core::ci::CiState::Pass,
                steps: vec![thegn_core::ci::CiStep {
                    name: "compile".into(),
                    state: thegn_core::ci::CiState::Pass,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }];
        m.panel.log = vec![thegn_svc::git::LogRow {
            graph: "*".into(),
            sha: "abc1234".into(),
            subject: "feat: land".into(),
            refs: "HEAD -> main".into(),
        }];
        m.panel.tests = Some(crate::panel::TestsLite {
            passed: 18,
            failed: 1,
            skipped: 2,
            error: None,
            failures: vec![(
                "flaky::case".into(),
                Some(crate::testkit::model::TestLocation {
                    path: "src/lib.rs".into(),
                    line: 42,
                    column: None,
                }),
                "src/lib.rs:42".into(),
            )],
            history: vec![
                crate::testkit::model::TestRunRec {
                    at: 200,
                    passed: 18,
                    failed: 1,
                    skipped: 2,
                    duration_ms: 1200,
                    branch: "feat/views".into(),
                },
                crate::testkit::model::TestRunRec {
                    at: 100,
                    passed: 19,
                    failed: 0,
                    skipped: 2,
                    duration_ms: 1100,
                    branch: "main".into(),
                },
            ],
        });
        m.containers = vec![
            thegn_core::sandbox::ContainerInfo {
                name: "tg-feat-views".into(),
                image: "rust:1".into(),
                status: "Up 3m".into(),
                ours: true,
                backend: "podman".into(),
                cpu: "4%".into(),
                mem: "120MiB".into(),
                net: "1.2kB".into(),
                containment: "rootless".into(),
                mounts: "/work → /repo".into(),
            },
            thegn_core::sandbox::ContainerInfo {
                name: "other-svc".into(),
                image: "postgres:16".into(),
                status: "Up 1h".into(),
                ours: false,
                backend: "docker".into(),
                cpu: "1%".into(),
                mem: "60MiB".into(),
                net: "0.4kB".into(),
                containment: String::new(),
                mounts: String::new(),
            },
        ];
        m.stats.cpu_pct = Some(42);
        m.stats.cpu_cores = vec![10, 90];
        m.stats.mem_gib = Some((8.0, 16.0));
        m.stats.net_bps = Some((2048, 1024));
        m.panel.commits = vec![crate::panel::CommitRow {
            sha: "abc1234def".into(),
            short: "abc1234".into(),
            subject: "feat: land the views".into(),
            author: "Blake Ashley".into(),
            date: 1,
            refs: "HEAD -> main".into(),
            parents: vec![],
        }];
        m.panel.branches = vec![crate::panel::BranchRow {
            kind: thegn_svc::git::BranchRefKind::Local,
            full_ref: "refs/heads/feat/views".into(),
            name: "feat/views".into(),
            is_head: true,
            held_by: vec![],
            upstream: Some("origin/feat/views".into()),
            ahead: 2,
            behind: 1,
            upstream_gone: false,
            sha: "abc1234def".into(),
            date: 1,
            subject: "feat: land the views".into(),
            pr: Some(crate::panel::PrBadge {
                number: 7,
                state: "OPEN".into(),
                is_draft: false,
                url: "https://github.com/o/r/pull/7".into(),
            }),
        }];
        m.panel.stashes = vec![crate::panel::StashRow {
            index: 0,
            sha: "abc1234def".into(),
            date: 1,
            message: "WIP on main: tinkering".into(),
        }];
        m.panel.notifications = vec![thegn_core::notification::Notification {
            id: 1,
            kind: thegn_core::notification::NotificationKind::AgentDone,
            source_ref: "linear:ABC-42".into(),
            message: "agent finished in feat/views".into(),
            created_at_ms: 1_700_000_000_000,
            read: false,
            worktree_path: "/repo/feat-views".into(),
        }];
        m.panel.task_specs = vec![thegn_core::config::Task {
            name: "build".into(),
            command: "cargo build".into(),
            args: vec![],
            cwd: None,
            env: Default::default(),
            kind: thegn_core::config::TaskKind::Build,
            matcher: None,
            scope: None,
        }];
        m.panel.task_last_runs = {
            let mut h = std::collections::HashMap::new();
            h.insert(
                "build".into(),
                crate::panel::TaskRunRecord {
                    name: "build".into(),
                    exit_code: 0,
                    duration_ms: 2_340,
                    finished_at: 1_700_000_000_000,
                    output_tail: "Compiling thegn v0.1.0\nFinished dev profile".into(),
                    running: false,
                    end: Default::default(),
                },
            );
            h
        };
        m.panel.hosts = vec![
            crate::host_ui::HostSnapshot {
                name: "build-box".into(),
                id: "host:build-box".into(),
                reach: "ssh".into(),
                state: "ready".into(),
                runtime: "podman 5.0".into(),
                arch_os: "x86_64 linux".into(),
                image: "ghcr.io/x/base:v1".into(),
                consent: "granted".into(),
                last_probe: Some(thegn_core::util::now() - 60),
                inventory: vec!["image 11111111 ghcr.io/x/base:v1".into()],
                events: vec!["deliver — delivered 11111111 via oci".into()],
                ..Default::default()
            },
            crate::host_ui::HostSnapshot {
                name: "flaky".into(),
                id: "host:flaky".into(),
                reach: "iroh".into(),
                state: "failed".into(),
                error: "host connect: timeout".into(),
                consent: "unset — will ask".into(),
                image: "ghcr.io/x/base:v1".into(),
                ..Default::default()
            },
        ];
        m.panel.unread_notifications = 1;
        m.panel.log_lines_structured = vec![
            thegn_core::log::parser::parse_log(
                "2026-06-05T12:00:00  INFO thegn::db connection opened",
            ),
            thegn_core::log::parser::parse_log("2026-06-05T12:00:01 ERROR thegn::host fatal error"),
        ];
        m.panel.merge_queue = vec![
            thegn_core::db::MergeQueueRow {
                worktree: "/repo/feat-views".into(),
                branch: "feat/views".into(),
                target_branch: "main".into(),
                status: "queued".into(),
                queued_at: 1,
                updated_at: 1,
                result_oid: None,
                conflict_paths: None,
                error_detail: None,
                location: String::new(),
                agent_attempts: 0,
                isolated: false,
            },
            thegn_core::db::MergeQueueRow {
                worktree: "/repo/fix-panel".into(),
                branch: "fix/panel".into(),
                target_branch: "main".into(),
                status: "gate_failed".into(),
                queued_at: 1,
                updated_at: 2,
                result_oid: None,
                conflict_paths: None,
                error_detail: Some("test flaky::case failed\nassertion left == right".into()),
                location: String::new(),
                agent_attempts: 1,
                isolated: false,
            },
        ];
        m.panel.across = thegn_core::aggregate::Aggregation::from_excerpts(vec![
            thegn_core::aggregate::Excerpt {
                worktree: "/repo/feat-views".into(),
                worktree_label: "feat-views".into(),
                kind: thegn_core::aggregate::ExcerptKind::CiFailure,
                file: String::new(),
                line: None,
                text: "CI failing".into(),
                detail: "build job".into(),
            },
        ]);
        m.shares = vec![crate::share::ShareView {
            worktree: "/repo/feat-views".into(),
            port: 3000,
            url: Some("https://abc.example.dev".into()),
            endpoint: Some(
                thegn_svc::share::PublicEndpoint::parse_url("https://abc.example.dev")
                    .expect("valid endpoint"),
            ),
            failed: false,
            stopping: false,
            error: None,
            provider: "bore",
            public: true,
        }];
        m.forwards = vec![crate::forward::ForwardView {
            worktree: "/repo/feat-views".into(),
            container_port: 5173,
            host_port: 5174,
            url: "http://localhost:5174".into(),
            remapped: true,
        }];
        m.preview = Some(crate::chrome::PreviewView {
            worktree: "/repo/feat-views".into(),
            port: 5173,
            url: "http://localhost:5174".into(),
            source: thegn_core::preview::PortHintSource::PaneOutput,
            status: thegn_core::preview::PreviewStatus::Up,
        });
        m.active_container_name = "tg-feat-views".into();
        m.timeline = vec![thegn_core::models::TimelineEvent {
            ts_ms: 1_700_000_000_000,
            source: thegn_core::models::TimelineSource::Sandbox,
            kind: "network".into(),
            detail: "connect 1.2.3.4:443".into(),
        }];
        // One pipeline lane so the Pipeline section's half (lane + stage)
        // and full (lane + rows) views have content to differ on.
        m.dispatches.lanes = vec![crate::sidebar_pipeline::Lane {
            key: "THE-1".into(),
            label: "THE-1".into(),
            finished: false,
            last_ms: 0,
            worktrees: Vec::new(),
        }];
        m
    }

    fn docs() -> PanelDocs {
        let mut docs = PanelDocs {
            git: Some(GitDocs {
                weekly: vec![3; 36],
                log: vec![thegn_svc::git::LogRow {
                    graph: "*".into(),
                    sha: "abc1234".into(),
                    subject: "feat: land".into(),
                    refs: "HEAD -> main".into(),
                }],
                total: 108,
                error: None,
            }),
            cfg_keys: crate::keyhint::cheatsheet_groups(&thegn_core::config::Config::default()),
            ..Default::default()
        };
        // Fixed stamp: these are golden-style render fixtures, so the sample
        // time must not vary between runs.
        docs.telemetry.push(&model().stats, 1_000);
        docs
    }

    fn ui(width: PanelWidth, open: Section) -> PanelUi {
        PanelUi {
            open,
            width,
            docs: docs(),
            // The loop installs the embedded help registry at startup; give
            // the Help section the same so its views render real content.
            help: crate::panel::HelpPanelState {
                page: String::new(),
                reg: Some(std::sync::Arc::new(crate::help::pages::registry_logged(
                    &thegn_core::config::Config::default(),
                ))),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn text(rows: &[PanelRow]) -> String {
        let segs = |v: &[Seg]| v.iter().map(|s| s.text.clone()).collect::<String>();
        rows.iter()
            .map(|r| match &r.line {
                Line::Blank => String::new(),
                Line::Fill { ch, .. } => ch.to_string(),
                Line::Segs(v) => segs(v),
                Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => {
                    format!("{} {}", segs(l), segs(r))
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn split_bar_handles_combined_counts_above_u32_without_wrapping() {
        let bars = split_bar(u32::MAX, 1, 8);
        assert_eq!(bars[0].text, "████████");
        assert_eq!(bars[1].text, "");
    }

    #[test]
    fn changes_summary_reports_capped_when_file_totals_overflow() {
        let mut model = model();
        model.panel.changes = vec![
            ChangeRow {
                added: u32::MAX,
                count: thegn_svc::git::DiffCount::Exact(u32::MAX),
                ..Default::default()
            },
            ChangeRow {
                added: 1,
                count: thegn_svc::git::DiffCount::Exact(1),
                ..Default::default()
            },
        ];

        let rendered = text(&[PanelRow::plain(Line::segs(summary(
            Section::Changes,
            &model,
        )))]);

        assert!(rendered.contains("capped"), "summary: {rendered}");
    }

    #[test]
    fn changes_summary_propagates_unavailable_file_counts() {
        let mut model = model();
        model.panel.changes = vec![ChangeRow {
            count: thegn_svc::git::DiffCount::Unavailable,
            ..Default::default()
        }];

        let rendered = text(&[PanelRow::plain(Line::segs(summary(
            Section::Changes,
            &model,
        )))]);

        assert!(rendered.contains("unavailable"), "summary: {rendered}");
    }

    fn render(section: Section, width: PanelWidth) -> String {
        let m = model();
        render_model(section, width, &m)
    }

    fn render_model(section: Section, width: PanelWidth, m: &FrameModel) -> String {
        let u = ui(width, section);
        let (cols, rows) = match width {
            PanelWidth::Normal => (39, 28),
            PanelWidth::Half => (75, 32),
            PanelWidth::Full => (150, 38),
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: m,
            ui: &u,
            cols,
            rows,
        };
        text(&content(section, &ctx))
    }

    #[test]
    fn notifications_summary_flags_alerts_not_info() {
        let seg_text = |segs: &[Seg]| segs.iter().map(|s| s.text.clone()).collect::<String>();
        let mut m = FrameModel::default();
        let notification = |id, kind| thegn_core::notification::Notification {
            id,
            kind,
            source_ref: format!("ref:{id}"),
            message: "notification".into(),
            created_at_ms: id,
            read: false,
            worktree_path: String::new(),
        };

        // Info-only unread inbox: count it quietly without raising a flag.
        m.panel.notifications = vec![notification(
            1,
            thegn_core::notification::NotificationKind::WorktreeCreated,
        )];
        let s = seg_text(&summary(Section::Notifications, &m));
        assert_eq!(s, "1 low");
        assert!(!s.contains('⚑'));

        // Notice-priority unread: a neutral count, still no red flag.
        m.panel.notifications = vec![
            notification(2, thegn_core::notification::NotificationKind::Assigned),
            notification(3, thegn_core::notification::NotificationKind::Assigned),
        ];
        let s = seg_text(&summary(Section::Notifications, &m));
        assert_eq!(s, "2 unread");
        assert!(!s.contains('⚑'));

        // An Alert raises the red flag and wins precedence over the unread count.
        m.panel.notifications.push(notification(
            4,
            thegn_core::notification::NotificationKind::TestFailed,
        ));
        let s = seg_text(&summary(Section::Notifications, &m));
        assert_eq!(s, "⚑ 1");
    }

    #[test]
    fn jobs_summary_does_not_count_stopped_runs_as_failed() {
        let mut model = FrameModel::default();
        model.panel.task_specs = vec![thegn_core::config::Task {
            name: "build".into(),
            command: "cargo".into(),
            args: vec!["build".into()],
            cwd: None,
            env: Default::default(),
            kind: thegn_core::config::TaskKind::Build,
            matcher: None,
            scope: None,
        }];
        model.panel.task_last_runs.insert(
            "build".into(),
            crate::panel::TaskRunRecord {
                name: "build".into(),
                exit_code: -1,
                end: crate::task::RunEnd::Stopped,
                ..Default::default()
            },
        );

        let rendered = summary(Section::Jobs, &model)
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<String>();
        assert_eq!(rendered, "1");
        assert!(!rendered.contains('✗'), "summary: {rendered}");
    }

    #[test]
    fn merge_queue_summary_classifies_typed_statuses_and_unknowns() {
        let seg_text = |segs: &[Seg]| segs.iter().map(|s| s.text.clone()).collect::<String>();
        let mut model = FrameModel::default();
        let row = |status: &str| thegn_core::db::MergeQueueRow {
            worktree: "/repo/branch".into(),
            branch: "branch".into(),
            target_branch: "main".into(),
            status: status.into(),
            queued_at: 1,
            updated_at: 1,
            result_oid: None,
            conflict_paths: None,
            error_detail: None,
            location: String::new(),
            agent_attempts: 0,
            isolated: false,
        };

        model.panel.merge_queue = vec![row("needs_human")];
        assert_eq!(seg_text(&summary(Section::MergeQueue, &model)), "⚑1");

        model.panel.merge_queue = vec![row("agent_blocked"), row("gate_error")];
        assert_eq!(seg_text(&summary(Section::MergeQueue, &model)), "⚑2");

        model.panel.merge_queue = vec![row("agent_running")];
        assert_eq!(seg_text(&summary(Section::MergeQueue, &model)), "●1");

        for status in thegn_core::attention::MqStatus::ALL {
            model.panel.merge_queue = vec![row(status.as_str())];
            let rendered = seg_text(&summary(Section::MergeQueue, &model));
            assert_ne!(rendered, "—", "status {} was hidden", status.as_str());
        }

        model.panel.merge_queue = vec![row("future_state")];
        assert_eq!(seg_text(&summary(Section::MergeQueue, &model)), "⚑1");
    }

    #[test]
    fn stash_summary_reads_count_not_lazy_list() {
        let seg_text = |segs: &[Seg]| segs.iter().map(|s| s.text.clone()).collect::<String>();
        let mut m = FrameModel::default();

        // No stashes: em dash.
        assert_eq!(seg_text(&summary(Section::Stash, &m)), "—");

        // The count is fetched unconditionally, while the list stays lazily
        // empty for a closed section — the summary must still show the count.
        m.panel.stash_count = 3;
        assert!(m.panel.stashes.is_empty());
        assert_eq!(seg_text(&summary(Section::Stash, &m)), "3");
    }

    #[test]
    fn problems_summary_with_only_info_and_hints_is_not_a_zero_warning() {
        let seg_text = |segs: &[Seg]| segs.iter().map(|s| s.text.clone()).collect::<String>();
        let mut m = FrameModel::default();
        let diag = |severity| crate::panel::DiagnosticItem {
            file: "src/lib.rs".into(),
            line: 1,
            col: None,
            severity,
            message: "note".into(),
            source: "cargo clippy".into(),
            code: None,
        };
        m.panel.diagnostics = vec![
            diag(crate::panel::Severity::Info),
            diag(crate::panel::Severity::Hint),
        ];
        let s = seg_text(&summary(Section::Problems, &m));
        assert!(!s.contains('⚠'), "{s:?}");
        assert_eq!(s, "2");

        m.panel
            .diagnostics
            .push(diag(crate::panel::Severity::Warning));
        assert_eq!(seg_text(&summary(Section::Problems, &m)), "⚠ 1");
    }

    #[test]
    fn jobs_summary_ignores_run_records_for_unconfigured_tasks() {
        let seg_text = |segs: &[Seg]| segs.iter().map(|s| s.text.clone()).collect::<String>();
        let mut m = model(); // one `build` spec with a passing run
        let stale = |name: &str, running: bool, exit_code: i32| crate::panel::TaskRunRecord {
            name: name.into(),
            exit_code,
            duration_ms: 1,
            finished_at: 1,
            output_tail: String::new(),
            running,
            end: Default::default(),
        };
        // Records left behind by another worktree's (or a removed) task.
        m.panel
            .task_last_runs
            .insert("lint".into(), stale("lint", true, 0));
        m.panel
            .task_last_runs
            .insert("deploy".into(), stale("deploy", false, 1));
        assert_eq!(seg_text(&summary(Section::Jobs, &m)), "1");

        m.panel
            .task_last_runs
            .insert("build".into(), stale("build", false, 2));
        assert_eq!(seg_text(&summary(Section::Jobs, &m)), "✗ 1/1");
    }

    #[test]
    fn compact_count_promotes_at_the_rounding_edge() {
        assert_eq!(compact_count(999), "999");
        assert_eq!(compact_count(1_000), "1.0k");
        assert_eq!(compact_count(999_949), "999.9k");
        assert_eq!(compact_count(999_950), "1.0M");
        assert_eq!(compact_count(999_999), "1.0M");
        assert_eq!(compact_count(1_240_000), "1.2M");
    }

    #[test]
    fn wrap_text_skips_whitespace_only_wrap_chunk() {
        let out = wrap_text("  alphabet", 8);
        assert!(out.iter().all(|line| !line.is_empty()), "{out:?}");
        assert_eq!(out, vec!["alphabet".to_string()]);
    }

    #[test]
    fn wrap_text_preserves_indentation_when_line_fits() {
        assert_eq!(wrap_text("  short", 8), vec!["  short".to_string()]);
        assert_eq!(wrap_text("   ", 8), vec!["   ".to_string()]);
    }

    #[test]
    fn jobs_summary_counts_duplicate_specs_once_per_run_record() {
        let seg_text = |segs: &[Seg]| segs.iter().map(|s| s.text.clone()).collect::<String>();
        let mut m = model(); // one `build` spec with a passing run
        let duplicate = m.panel.task_specs[0].clone();
        m.panel.task_specs.push(duplicate);
        if let Some(run) = m.panel.task_last_runs.get_mut("build") {
            run.running = true;
        }
        assert_eq!(seg_text(&summary(Section::Jobs, &m)), "… 1/2");
    }

    #[test]
    fn branches_summary_has_no_oversized_bullet() {
        let seg_text = |segs: &[Seg]| segs.iter().map(|s| s.text.clone()).collect::<String>();
        let m = model(); // one branch, carrying PR #7 (OPEN)
        let s = seg_text(&summary(Section::Branches, &m));
        assert_eq!(s, "1 · 1 pr");
        // U+2B24 draws wider than its one-cell advance (and has no ASCII
        // fallback), so it bled into the count. The green hue is the signal.
        assert!(!s.contains('⬤'));
    }

    #[test]
    fn forward_section_projects_target_status_source_and_url_hits() {
        let rendered = render(Section::Forward, PanelWidth::Normal);
        assert!(rendered.contains("5173 up"), "status/port: {rendered}");
        assert!(rendered.contains("pane-output"), "source: {rendered}");
        assert!(
            rendered.contains("http://localhost:5174"),
            "url: {rendered}"
        );

        let m = model();
        let u = ui(PanelWidth::Normal, Section::Forward);
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 39,
            rows: 28,
        };
        let hits: Vec<PanelHit> = content(Section::Forward, &ctx)
            .into_iter()
            .filter_map(|row| row.hit)
            .collect();
        assert_eq!(
            hits,
            vec![
                PanelHit::Row(Section::Forward, 0),
                PanelHit::Row(Section::Forward, 1),
            ],
            "preview and existing forward share one cursor/URL ordering"
        );

        let mut seen = model();
        seen.preview.as_mut().unwrap().status = thegn_core::preview::PreviewStatus::Seen;
        for width in [PanelWidth::Normal, PanelWidth::Full] {
            assert!(render_model(Section::Forward, width, &seen).contains("seen"));
        }

        let mut configured = model();
        configured.preview.as_mut().unwrap().status = thegn_core::preview::PreviewStatus::Unknown;
        configured.preview.as_mut().unwrap().source = thegn_core::preview::PortHintSource::Config;
        for width in [PanelWidth::Normal, PanelWidth::Full] {
            assert!(render_model(Section::Forward, width, &configured).contains("configured"));
        }
    }

    #[test]
    fn share_hint_row_includes_panel_add_key() {
        assert!(render(Section::Share, PanelWidth::Normal).contains("n share port"));
    }

    #[test]
    fn changes_section_shows_entity_impact_and_headers() {
        use thegn_core::semantic::{EntityChange, EntityKind, EntitySummary, Touch};
        let mut m = model(); // includes a change row at src/lib.rs
        m.panel.entities = Some(EntitySummary::new(vec![(
            "src/lib.rs".into(),
            vec![EntityChange {
                kind: EntityKind::Function,
                name: "go".into(),
                added: 3,
                deleted: 1,
                touch: Touch::Modified,
                start_line: 1,
            }],
        )]));
        let mut u = ui(PanelWidth::Normal, Section::Changes);
        u.chg_sel = Some(0); // select the row so its entity header renders
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 39,
            rows: 28,
        };
        let rendered = text(&content(Section::Changes, &ctx));
        assert!(rendered.contains('◈'), "impact line: {rendered}");
        assert!(rendered.contains("semantic"), "relabeled line: {rendered}");
        assert!(rendered.contains("fn go"), "entity header: {rendered}");
        // The impact footer is the last actionable row: hit index == changes.len().
        let rows = content(Section::Changes, &ctx);
        let footer = rows
            .iter()
            .find(|r| r.hit == Some(PanelHit::Row(Section::Changes, m.panel.changes.len())))
            .expect("impact footer carries a hit at index changes.len()");
        assert!(
            text(std::slice::from_ref(footer)).contains('◈'),
            "footer is the impact row"
        );
        // It renders *after* the change row (footer, not header).
        let impact_pos = rendered.find('◈').unwrap();
        let file_pos = rendered.find("lib.rs").unwrap();
        assert!(impact_pos > file_pos, "impact is a footer: {rendered}");

        // Expanded: the per-file / per-entity breakdown + legend appears.
        let mut u = ui(PanelWidth::Normal, Section::Changes);
        u.impact_open = true;
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 39,
            rows: 28,
        };
        let rows = content(Section::Changes, &ctx);
        let rendered = text(&rows);
        assert!(
            rendered.contains("entity-level changes"),
            "legend: {rendered}"
        );
        assert!(rendered.contains("src/lib.rs"), "file header: {rendered}");
        assert!(
            rendered.contains("~ "),
            "touch glyph (modified): {rendered}"
        );
        assert!(rendered.contains("+3"), "churn added: {rendered}");
        // The footer row is tinted when expanded.
        let footer = rows
            .iter()
            .find(|r| r.hit == Some(PanelHit::Row(Section::Changes, m.panel.changes.len())))
            .unwrap();
        assert_eq!(
            footer.bg,
            Some(crate::seg::Tok::SelAccent),
            "expanded footer tint"
        );
    }

    #[test]
    fn changes_impact_footer_is_one_actionable_row_past_the_files() {
        use crate::layout::PanelWidth;
        use thegn_core::semantic::{EntityChange, EntityKind, EntitySummary, Touch};
        let mut m = model(); // one change row at src/lib.rs
        m.panel.entities = Some(EntitySummary::new(vec![(
            "src/lib.rs".into(),
            vec![EntityChange {
                kind: EntityKind::Enum,
                name: "V".into(),
                added: 8,
                deleted: 0,
                touch: Touch::Added,
                start_line: 1,
            }],
        )]));
        let n = m.panel.changes.len();
        // Even with the change row expanded (inline plain rows injected), the
        // actionable-row count is files + 1 and the footer's hit index stays
        // pinned at changes.len() — decoupled from screen position.
        for chg_sel in [None, Some(0)] {
            let mut u = ui(PanelWidth::Normal, Section::Changes);
            u.chg_sel = chg_sel;
            let ctx = SectionCtx {
                pipeline_lane: None,
                model: &m,
                ui: &u,
                cols: 39,
                rows: 40,
            };
            let rows = content(Section::Changes, &ctx);
            let actionable = rows
                .iter()
                .filter(|r| matches!(r.hit, Some(PanelHit::Row(_, _))))
                .count();
            assert_eq!(
                actionable,
                n + 1,
                "files + impact footer (chg_sel={chg_sel:?})"
            );
            assert!(
                rows.iter()
                    .any(|r| r.hit == Some(PanelHit::Row(Section::Changes, n))),
                "footer hit pinned at changes.len() (chg_sel={chg_sel:?})"
            );
        }
    }

    #[test]
    fn expanded_entity_rows_are_actionable_jump_targets() {
        use crate::layout::PanelWidth;
        use thegn_core::semantic::{EntityChange, EntityKind, EntitySummary, Touch};
        let mut m = model(); // one change row at src/lib.rs
        m.panel.entities = Some(EntitySummary::new(vec![(
            "src/lib.rs".into(),
            vec![
                EntityChange {
                    kind: EntityKind::Function,
                    name: "go".into(),
                    added: 3,
                    deleted: 1,
                    touch: Touch::Modified,
                    start_line: 12,
                },
                EntityChange {
                    kind: EntityKind::Enum,
                    name: "V".into(),
                    added: 8,
                    deleted: 0,
                    touch: Touch::Added,
                    start_line: 40,
                },
            ],
        )]));
        let n = m.panel.changes.len();
        let mut u = ui(PanelWidth::Normal, Section::Changes);
        u.impact_open = true;
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 39,
            rows: 40,
        };
        let rows = content(Section::Changes, &ctx);
        // Each rendered entity row carries a sequential hit one past the footer,
        // aligned one-for-one with `entity_targets()` so the drill-in resolves
        // the right (file, line).
        let targets = m.panel.entities.as_ref().unwrap().entity_targets();
        assert_eq!(targets.len(), 2, "two entity targets");
        for ord in 0..targets.len() {
            let want = PanelHit::Row(Section::Changes, n + 1 + ord);
            assert!(
                rows.iter().any(|r| r.hit == Some(want)),
                "entity row {ord} actionable at index {}",
                n + 1 + ord
            );
        }
        // Files + footer + the two entity rows are all actionable, contiguous.
        let actionable = rows
            .iter()
            .filter(|r| matches!(r.hit, Some(PanelHit::Row(Section::Changes, _))))
            .count();
        assert_eq!(actionable, n + 1 + targets.len());
    }

    #[test]
    fn commits_section_shows_loading_while_cache_is_empty() {
        let mut m = model();
        m.panel.commits.clear();
        m.panel.commits_loading = true;
        let u = ui(PanelWidth::Normal, Section::Commits);
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 39,
            rows: 28,
        };
        let rendered = text(&content(Section::Commits, &ctx));
        assert!(rendered.contains("loading commits…"), "{rendered}");
    }

    #[test]
    fn sandbox_section_prefers_active_worktree_container() {
        let mut m = model();
        m.active_container_name = "thegn-active-worktree".into();
        m.containers = vec![
            thegn_core::sandbox::ContainerInfo {
                name: "thegn-other-worktree".into(),
                image: "rust:1".into(),
                status: "Up 1h".into(),
                ours: true,
                backend: "podman".into(),
                cpu: "9%".into(),
                mem: "300MiB".into(),
                net: "9kB".into(),
                containment: "other-policy".into(),
                mounts: String::new(),
            },
            thegn_core::sandbox::ContainerInfo {
                name: "thegn-active-worktree".into(),
                image: "rust:1".into(),
                status: "Up 2m".into(),
                ours: true,
                backend: "podman".into(),
                cpu: "2%".into(),
                mem: "120MiB".into(),
                net: "2kB".into(),
                containment: "active-policy".into(),
                mounts: String::new(),
            },
        ];
        let u = ui(PanelWidth::Normal, Section::Sandbox);
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 39,
            rows: 28,
        };
        let rendered = text(&content(Section::Sandbox, &ctx));
        assert!(rendered.contains("thegn-active-worktree"), "{rendered}");
        // (The old `policy <containment>` row printed a hardcoded constant
        // and was removed — status + cpu/mem/net are the live fields.)
        assert!(rendered.contains("Up 2m"), "{rendered}");
        assert!(!rendered.contains("thegn-other-worktree"), "{rendered}");
    }

    #[test]
    fn hosts_section_lists_hosts_with_cursor_details_and_actions() {
        let m = model();
        let u = ui(PanelWidth::Normal, Section::Hosts); // cursor = 0
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 39,
            rows: 28,
        };
        let rows = content(Section::Hosts, &ctx);
        let rendered = text(&rows);
        // One row per [host.*] entry: glyph + name + reach + runtime + status.
        assert!(rendered.contains("● build-box"), "{rendered}");
        assert!(rendered.contains("ssh · podman 5.0"), "{rendered}");
        assert!(rendered.contains("ready"), "{rendered}");
        assert!(rendered.contains("✗ flaky"), "{rendered}");
        // The cursor host (index 0) expands its detail block.
        assert!(rendered.contains("ghcr.io/x/base:v1"), "{rendered}");
        assert!(rendered.contains("x86_64 linux"), "{rendered}");
        assert!(rendered.contains("granted"), "{rendered}");
        assert!(rendered.contains("ago"), "probe age: {rendered}");
        assert!(rendered.contains("image 11111111"), "inventory: {rendered}");
        // The non-cursor host's failure is NOT expanded in the compact view…
        assert!(!rendered.contains("host connect: timeout"), "{rendered}");
        // …and the action hints mirror the statusbar strip (`section_keys::HOSTS`)
        // — the two surfaces used to advertise different key sets.
        for hint in [
            "n add host",
            "p provision",
            "r re-probe",
            "m more",
            "c allow install",
            "x forget state",
        ] {
            assert!(rendered.contains(hint), "{hint}: {rendered}");
        }
        // Host rows (and only host rows) are cursor targets, aligned by index.
        let hits: Vec<_> = rows.iter().filter_map(|r| r.hit).collect();
        assert_eq!(
            hits,
            vec![
                PanelHit::Row(Section::Hosts, 0),
                PanelHit::Row(Section::Hosts, 1)
            ]
        );

        // Cursor on the failed host: its error + (deep) events expand.
        let mut u = ui(PanelWidth::Half, Section::Hosts);
        u.cursor = 1;
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 75,
            rows: 32,
        };
        let rendered = text(&content(Section::Hosts, &ctx));
        assert!(rendered.contains("host connect: timeout"), "{rendered}");
        // Deep view of host 0 (not cursor) hides its events; switch cursor back.
        let mut u0 = ui(PanelWidth::Half, Section::Hosts);
        u0.cursor = 0;
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u0,
            cols: 75,
            rows: 32,
        };
        let rendered = text(&content(Section::Hosts, &ctx));
        assert!(rendered.contains("EVENTS"), "{rendered}");
        assert!(rendered.contains("deliver — delivered"), "{rendered}");

        // Summary rolls up ready/failed counts.
        let s = summary(Section::Hosts, &m)
            .iter()
            .map(|s| s.text.clone())
            .collect::<String>();
        assert!(s.contains("1/2"), "{s}");
        assert!(s.contains("✗1"), "{s}");
        // No hosts configured ⇒ em-dash summary + a pointer body.
        let empty = FrameModel::default();
        let s = summary(Section::Hosts, &empty)
            .iter()
            .map(|s| s.text.clone())
            .collect::<String>();
        assert_eq!(s, "—");
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &empty,
            ui: &u,
            cols: 39,
            rows: 28,
        };
        // The empty state still exposes placement inspection: plans can help
        // explain why a worktree has no eligible host, even with no [host.*]
        // entries configured yet.
        let rendered = text(&content(Section::Hosts, &ctx));
        assert!(rendered.contains("no hosts — n adds one"), "{rendered}");
        for hint in ["n new host", "P worktree plan", "D last decision"] {
            assert!(rendered.contains(hint), "{hint}: {rendered}");
        }
    }

    #[test]
    fn off_section_renders_banner_only() {
        let m = model();
        let reason = "set [pr_queue] enabled = true";
        let u = PanelUi {
            off: vec![(Section::PrQueue, reason)],
            ..ui(PanelWidth::Normal, Section::PrQueue)
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 39,
            rows: 28,
        };
        let rows = content(Section::PrQueue, &ctx);
        assert_eq!(rows.len(), 1);
        let rendered = text(&rows);
        assert!(rendered.contains("prq is off: set [pr_queue] enabled = true"));
        assert!(!rendered.contains("off: off"));
        assert!(
            rows.iter()
                .all(|row| !matches!(row.hit, Some(PanelHit::Row(_, _))))
        );
    }

    #[test]
    fn every_section_renders_three_distinct_views() {
        for section in crate::panel::SECTION_ORDER {
            let n = render(section, PanelWidth::Normal);
            let h = render(section, PanelWidth::Half);
            let f = render(section, PanelWidth::Full);
            assert!(!n.is_empty(), "{section:?} normal");
            assert!(!h.is_empty(), "{section:?} half");
            assert!(!f.is_empty(), "{section:?} full");
            // PrQueue is a flat list whose empty/default render has no
            // width-specific full view. Changes' accordion body is
            // Half == Full by design: the production Full view is the
            // git-family frame (`gitfull`), not this renderer. Everything else
            // — including the once-waived logs/share/forward/merge-queue/across
            // /sandbox — now renders a real list+detail Full body over the
            // populated fixture.
            if matches!(section, Section::Changes | Section::PrQueue) {
                continue;
            }
            assert_ne!(n, f, "{section:?}: normal vs full");
            assert_ne!(h, f, "{section:?}: half vs full");
        }
    }

    /// Every section's cursor-hit space is contiguous from 0: the distinct
    /// `Row(section, i)` indices a populated render emits must be exactly
    /// `0..n`. A hole (a row the renderer skips while the hit index keeps
    /// counting the source list) strands the cursor on invisible rows — the
    /// merge-collapse / notifications-offset class of bug.
    #[test]
    fn section_hits_are_contiguous_from_zero() {
        for section in crate::panel::SECTION_ORDER {
            for width in [PanelWidth::Normal, PanelWidth::Half, PanelWidth::Full] {
                let m = model();
                let u = ui(width, section);
                let (cols, rows) = match width {
                    PanelWidth::Normal => (39, 28),
                    PanelWidth::Half => (75, 32),
                    PanelWidth::Full => (150, 38),
                };
                let ctx = SectionCtx {
                    pipeline_lane: None,
                    model: &m,
                    ui: &u,
                    cols,
                    rows,
                };
                let mut idx: Vec<usize> = content(section, &ctx)
                    .iter()
                    .filter_map(|r| match r.hit {
                        Some(PanelHit::Row(s, i)) if s == section => Some(i),
                        _ => None,
                    })
                    .collect();
                idx.sort_unstable();
                idx.dedup();
                let expect: Vec<usize> = (0..idx.len()).collect();
                assert_eq!(
                    idx, expect,
                    "{section:?} at {width:?}: hit indices must be contiguous from 0"
                );
            }
        }
    }

    #[test]
    fn full_views_carry_the_overlay_signatures() {
        let f = render(Section::Telemetry, PanelWidth::Full);
        assert!(
            f.contains("CPU") && f.contains("MEM") && f.contains("NET"),
            "{f}"
        );
        assert!(f.contains("c0") && f.contains("c1"), "core sparkrow: {f}");
        let mut pr_model = model();
        pr_model.panel.pr = Some(crate::panel::PrSummary {
            number: 7,
            title: "Views page".into(),
            state: "OPEN".into(),
            url: "https://github.com/o/r/pull/7".into(),
            is_draft: false,
            review_decision: None,
        });
        pr_model.panel.checks.push(crate::panel::CheckLine {
            name: "build".into(),
            state: crate::panel::CheckState::Pass,
            duration_secs: None,
            details_url: None,
        });
        pr_model
            .panel
            .open_prs
            .push(thegn_core::forge::model::PrHeader {
                number: 8,
                head_ref: "other-topic".into(),
                state: "OPEN".into(),
                url: "https://github.com/o/r/pull/8".into(),
                is_draft: false,
            });
        let mut pr_ui = ui(PanelWidth::Full, Section::Pr);
        pr_ui.docs.git = None;
        let pr_ctx = SectionCtx {
            pipeline_lane: None,
            model: &pr_model,
            ui: &pr_ui,
            cols: 150,
            rows: 38,
        };
        let f = text(&content(Section::Pr, &pr_ctx));
        assert!(f.contains("CHECKS") && f.contains("OPEN PRS"), "{f}");
        assert!(f.contains("Views page"), "{f}");
        assert!(!f.contains("VELOCITY") && !f.contains("LOG"), "{f}");
        // (Changes at Full is rendered by the git-family frame, not this
        // module — its old side-by-side body was removed.)
        let f = render(Section::Keys, PanelWidth::Full);
        assert!(f.contains("PANEL"), "{f}");
        assert!(
            f.to_uppercase().contains("NAVIGATION"),
            "cheatsheet group: {f}"
        );
    }

    #[test]
    fn full_bodies_load_gracefully_without_docs() {
        let m = model();
        let mut u = ui(PanelWidth::Full, Section::Pr);
        u.docs.git = None;
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 150,
            rows: 38,
        };
        let rendered = text(&content(Section::Pr, &ctx));
        assert!(!rendered.contains("loading"), "{rendered}");
        assert!(
            !rendered.contains("VELOCITY") && !rendered.contains("LOG"),
            "{rendered}"
        );
        // (Changes-at-Full no longer has a doc-backed body here — the
        // git-family frame owns that width.)
    }

    // ── Suite B: sandbox section rendering ────────────────────────────────

    fn sandbox_rows(m: &FrameModel, width: PanelWidth) -> String {
        let u = ui(width, Section::Sandbox);
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: m,
            ui: &u,
            cols: match width {
                PanelWidth::Normal => 39,
                PanelWidth::Half => 75,
                PanelWidth::Full => 150,
            },
            rows: 28,
        };
        text(&content(Section::Sandbox, &ctx))
    }

    fn container_info(name: &str, status: &str) -> thegn_core::sandbox::ContainerInfo {
        thegn_core::sandbox::ContainerInfo {
            name: name.into(),
            image: "alpine:latest".into(),
            status: status.into(),
            ours: true,
            backend: "podman".into(),
            cpu: String::new(),
            mem: String::new(),
            net: String::new(),
            containment: String::new(),
            mounts: String::new(),
        }
    }

    #[test]
    fn b1_healthy_container_renders_green_bullet() {
        let mut m = model();
        m.active_container_name = "thegn-wt-feat".into();
        m.container_health = crate::chrome::ContainerHealth::Healthy;
        m.containers = vec![container_info("thegn-wt-feat", "Up 3 hours")];
        let rendered = sandbox_rows(&m, PanelWidth::Normal);
        assert!(
            rendered.contains("● running"),
            "expected running bullet: {rendered}"
        );
        assert!(!rendered.contains('⚠'), "unexpected warning: {rendered}");
    }

    #[test]
    fn b2_degraded_container_renders_amber_warning() {
        let mut m = model();
        m.active_container_name = "thegn-wt-feat".into();
        m.container_health =
            crate::chrome::ContainerHealth::Degraded("stale mount: /wt/feat".into());
        m.containers = vec![container_info("thegn-wt-feat", "Up 1 hour (degraded)")];
        let rendered = sandbox_rows(&m, PanelWidth::Normal);
        assert!(rendered.contains("⚠ degraded"), "expected ⚠: {rendered}");
        assert!(
            rendered.contains("stale mount: /wt/feat"),
            "expected degradation reason: {rendered}"
        );
    }

    #[test]
    fn b3_no_container_shows_not_sandboxed() {
        let mut m = model();
        m.active_container_name = "thegn-wt-feat".into();
        m.container_health = crate::chrome::ContainerHealth::Unknown;
        m.containers = vec![];
        m.active_sandbox_backend = String::new();
        let rendered = sandbox_rows(&m, PanelWidth::Normal);
        assert!(
            rendered.contains("○ not sandboxed"),
            "expected not-sandboxed: {rendered}"
        );
    }

    #[test]
    fn b4_bwrap_backend_shows_active() {
        let mut m = model();
        m.active_container_name = String::new();
        m.containers = vec![];
        m.active_sandbox_backend = "bwrap".into();
        let rendered = sandbox_rows(&m, PanelWidth::Normal);
        assert!(
            rendered.contains("● active"),
            "expected active bullet: {rendered}"
        );
        assert!(
            rendered.contains("bwrap"),
            "expected backend name: {rendered}"
        );
    }

    #[test]
    fn b5_startup_orphans_notice() {
        let mut m = model();
        m.active_container_name = String::new();
        m.containers = vec![];
        m.active_sandbox_backend = String::new();
        m.startup_orphans_removed = vec!["thegn-old-wt".into(), "thegn-stale".into()];
        let rendered = sandbox_rows(&m, PanelWidth::Normal);
        assert!(rendered.contains('⚠'), "expected warning: {rendered}");
        assert!(
            rendered.contains("removed 2 orphan container(s) at startup"),
            "expected orphan notice: {rendered}"
        );
        assert!(
            rendered.contains("thegn-old-wt"),
            "expected first name: {rendered}"
        );
        assert!(
            rendered.contains("thegn-stale"),
            "expected second name: {rendered}"
        );
    }

    #[test]
    fn b6_timeline_section_in_deep_view() {
        let mut m = model();
        m.active_container_name = "thegn-wt-feat".into();
        m.containers = vec![container_info("thegn-wt-feat", "Up 5m")];
        let events = vec![
            thegn_core::models::ContainerEvent {
                id: 1,
                worktree: "/wt/feat".into(),
                ts: 1000,
                kind: "exec".into(),
                detail: Some("cargo build".into()),
                exit_code: None,
            },
            thegn_core::models::ContainerEvent {
                id: 2,
                worktree: "/wt/feat".into(),
                ts: 2000,
                kind: "network".into(),
                detail: Some("eth0".into()),
                exit_code: None,
            },
            thegn_core::models::ContainerEvent {
                id: 3,
                worktree: "/wt/feat".into(),
                ts: 3000,
                kind: "die".into(),
                detail: None,
                exit_code: Some(0),
            },
        ];
        m.timeline = thegn_core::models::merge_timeline(&events, 20);
        // Half width → deep() == true
        let rendered = sandbox_rows(&m, PanelWidth::Half);
        assert!(
            rendered.contains("TIMELINE"),
            "expected TIMELINE: {rendered}"
        );
        assert!(rendered.contains("exec"), "expected exec event: {rendered}");
        assert!(
            rendered.contains("network"),
            "expected network event: {rendered}"
        );
        assert!(rendered.contains("die"), "expected die event: {rendered}");
    }

    #[test]
    fn b7_deep_view_shows_timeline_not_fictional_mounts() {
        // The MOUNTS block read a field nothing ever populated in production
        // (`ContainerInfo.mounts` was always empty) — it was removed rather
        // than rendering fiction. The deep view's real extra is the TIMELINE.
        let mut m = model();
        m.active_container_name = "thegn-wt-feat".into();
        m.containers = vec![container_info("thegn-wt-feat", "Up 5m")];
        m.timeline = vec![thegn_core::models::TimelineEvent {
            source: thegn_core::models::TimelineSource::Sandbox,
            kind: "exec".into(),
            detail: "3f8a1c".into(),
            ts_ms: thegn_core::util::now().saturating_mul(1000),
        }];
        let rendered = sandbox_rows(&m, PanelWidth::Half);
        assert!(!rendered.contains("MOUNTS"), "{rendered}");
        assert!(rendered.contains("TIMELINE"), "{rendered}");
        assert!(rendered.contains("exec"), "{rendered}");
    }

    #[test]
    fn two_col_pads_clips_and_zips() {
        let left = vec![
            vec![seg(t(), "left")],
            vec![seg(t(), "a-very-long-left-row")],
        ];
        let right = vec![vec![seg(t(), "right")]];
        let lines = two_col(&left, &right, 8, 2);
        assert_eq!(lines.len(), 2);
        let segs = |l: &Line| match l {
            Line::Segs(v) => v.iter().map(|s| s.text.clone()).collect::<String>(),
            _ => String::new(),
        };
        assert_eq!(segs(&lines[0]), "left      right");
        // The long left row clips with an ellipsis and the right stays put.
        assert!(segs(&lines[1]).starts_with("a-very-"));
        assert!(segs(&lines[1]).contains('…'));
    }

    #[test]
    fn list_detail_windows_list_and_pins_detail() {
        let list: Vec<(Vec<Seg>, Option<usize>)> = (0..40)
            .map(|i| (vec![seg(t(), format!("item-{i}"))], Some(i)))
            .collect();
        let detail: Vec<Vec<Seg>> = (0..20)
            .map(|i| vec![seg(t(), format!("detail-{i}"))])
            .collect();
        let rows = list_detail(Section::Problems, &list, &detail, 30, 30, 12);
        assert_eq!(rows.len(), 12);
        let hits: Vec<usize> = rows
            .iter()
            .filter_map(|row| match row.hit {
                Some(PanelHit::Row(Section::Problems, i)) => Some(i),
                _ => None,
            })
            .collect();
        assert_eq!(hits, (25..35).collect::<Vec<_>>());
        let rendered = text(&rows);
        assert!(
            rendered.lines().next().unwrap().contains("detail-0"),
            "{rendered}"
        );
        assert!(rendered.contains("↑25 above"), "{rendered}");
        assert!(rendered.contains("+5 more"), "{rendered}");
        assert!(rendered.contains("item-30"), "{rendered}");
        assert!(
            rendered.contains("+9 lines"),
            "clipped detail has a marker: {rendered}"
        );
    }

    #[test]
    fn one_row_list_window_keeps_the_cursor_hit() {
        let list: Vec<(Vec<Seg>, Option<usize>)> = (0..5)
            .map(|i| (vec![seg(t(), format!("item-{i}"))], Some(i)))
            .collect();
        let rows = list_detail(Section::Problems, &list, &[], 4, 30, 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hit, Some(PanelHit::Row(Section::Problems, 4)));
        assert!(text(&rows).contains("item-4"));
    }

    #[test]
    fn long_problem_job_symbol_and_ci_lists_keep_all_cursor_hits() {
        let mut m = model();
        m.panel.diagnostics = (0..40)
            .map(|i| crate::panel::DiagnosticItem {
                file: format!("src/{i}.rs"),
                line: i,
                col: None,
                severity: crate::panel::Severity::Error,
                message: format!("diagnostic-{i}"),
                source: "test".into(),
                code: None,
            })
            .collect();
        let task = m.panel.task_specs[0].clone();
        m.panel.task_specs = (0..40)
            .map(|i| {
                let mut value = task.clone();
                value.name = format!("job-{i}");
                value
            })
            .collect();
        let symbol = m.panel.symbols[0].clone();
        m.panel.symbols = (0..40)
            .map(|i| {
                let mut value = symbol.clone();
                value.name = format!("symbol-{i}");
                value
            })
            .collect();
        m.panel.my_work = (0..40)
            .map(|i| thegn_core::work::WorkRow {
                number: format!("work-{i}"),
                title: format!("work item {i}"),
                ..Default::default()
            })
            .collect();
        m.panel.tracker_issues = (0..40)
            .map(|i| thegn_core::issue::Issue {
                id: format!("linear:issue-{i}"),
                number: format!("ISSUE-{i}"),
                provider: "linear".into(),
                title: format!("issue {i}"),
                ..Default::default()
            })
            .collect();
        m.panel.issues_configured = true;
        m.panel.ci_runs = (0..40)
            .map(|i| thegn_core::ci::CiRun {
                id: format!("run-{i}"),
                name: format!("workflow-{i}"),
                ..Default::default()
            })
            .collect();

        for width in [PanelWidth::Normal, PanelWidth::Half] {
            for section in [
                Section::Problems,
                Section::Jobs,
                Section::Symbols,
                Section::Mine,
                Section::Issues,
            ] {
                let mut u = ui(width, section);
                u.problems_cursor = 39;
                u.tasks_cursor = 39;
                u.symbols_cursor = 39;
                u.cursor = 39;
                let ctx = SectionCtx {
                    pipeline_lane: None,
                    model: &m,
                    ui: &u,
                    cols: if width == PanelWidth::Normal { 39 } else { 75 },
                    rows: 10,
                };
                let hits = content(section, &ctx)
                    .iter()
                    .filter(|row| matches!(row.hit, Some(PanelHit::Row(s, _)) if s == section))
                    .count();
                assert_eq!(hits, 40, "{section:?} {width:?}");
            }
        }
        let u = ui(PanelWidth::Normal, Section::Ci);
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 39,
            rows: 10,
        };
        let hits = content(Section::Ci, &ctx)
            .iter()
            .filter(|row| matches!(row.hit, Some(PanelHit::Row(Section::Ci, _))))
            .count();
        assert_eq!(hits, 40, "CI Normal");
    }

    #[test]
    fn full_problem_and_job_details_follow_cursor_and_hits_are_only_list_rows() {
        let mut m = model();
        m.panel.diagnostics = (0..40)
            .map(|i| crate::panel::DiagnosticItem {
                file: format!("src/{i}.rs"),
                line: i,
                col: None,
                severity: crate::panel::Severity::Error,
                message: format!("diagnostic-{i}"),
                source: "test".into(),
                code: None,
            })
            .collect();
        let mut u = ui(PanelWidth::Full, Section::Problems);
        u.problems_cursor = 30;
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 150,
            rows: 22,
        };
        assert_eq!(
            crate::panel::frame::section_rows(Section::Problems, &m, &u, 150, 22),
            40
        );
        let rows = content(Section::Problems, &ctx);
        assert!(rows.len() <= ctx.rows);
        assert!(text(&rows).contains("diagnostic-30"));
        assert_eq!(
            rows.iter()
                .filter(|row| matches!(row.hit, Some(PanelHit::Row(Section::Problems, _))))
                .count(),
            16
        );

        let mut m = model();
        let template = m.panel.task_specs[0].clone();
        m.panel.task_specs = (0..40)
            .map(|i| {
                let mut task = template.clone();
                task.name = format!("job-{i}");
                task
            })
            .collect();
        let mut u = ui(PanelWidth::Full, Section::Jobs);
        u.tasks_cursor = 30;
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 150,
            rows: 22,
        };
        assert_eq!(
            crate::panel::frame::section_rows(Section::Jobs, &m, &u, 150, 22),
            40
        );
        let rows = content(Section::Jobs, &ctx);
        assert!(rows.len() <= ctx.rows);
        assert!(text(&rows).contains("job-30"));
        assert!(
            rows.iter()
                .filter(|row| matches!(row.hit, Some(PanelHit::Row(Section::Jobs, _))))
                .count()
                < rows.len()
        );
    }

    /// Tasks carry no lane identity, so standalone Jobs keeps listing the specs
    /// its keys act on while a pipeline lane is selected.
    #[test]
    fn jobs_ignores_a_selected_lane_when_open_standalone() {
        let m = model();
        for width in [PanelWidth::Normal, PanelWidth::Half, PanelWidth::Full] {
            let u = ui(width, Section::Jobs);
            let rows = content(
                Section::Jobs,
                &SectionCtx {
                    pipeline_lane: Some("THE-ISO-1".into()),
                    model: &m,
                    ui: &u,
                    cols: 80,
                    rows: 30,
                },
            );
            let rendered = text(&rows);
            assert!(rendered.contains(&m.panel.task_specs[0].name), "{rendered}");
            assert!(!rendered.contains("no task run is linked to this lane"));
            assert!(
                rows.iter()
                    .any(|row| matches!(row.hit, Some(PanelHit::Row(Section::Jobs, 0))))
            );
        }
    }

    #[test]
    fn ci_detail_tracks_the_cursor_run_at_half_and_full() {
        let mut m = model();
        let mut second = m.panel.ci_runs[0].clone();
        second.id = "200".into();
        second.name = "deploy".into();
        second.jobs[0].name = "deploy-job".into();
        m.panel.ci_runs.push(second);
        for width in [PanelWidth::Half, PanelWidth::Full] {
            let mut u = ui(width, Section::Ci);
            u.cursor = 1;
            let ctx = SectionCtx {
                pipeline_lane: None,
                model: &m,
                ui: &u,
                cols: if width == PanelWidth::Full { 150 } else { 75 },
                rows: 30,
            };
            let rendered = text(&content(Section::Ci, &ctx));
            assert!(rendered.contains("deploy-job"), "{width:?}: {rendered}");
            if width == PanelWidth::Full {
                assert!(rendered.contains("RUN JOBS"), "{rendered}");
            }
            assert!(
                !rendered.contains("LATEST RUN JOBS"),
                "{width:?}: {rendered}"
            );
        }
    }

    #[test]
    fn full_hosts_show_cursor_target_and_detail_beside_list() {
        let mut m = model();
        m.panel.hosts[1].target = "flaky.example".into();
        let mut u = ui(PanelWidth::Full, Section::Hosts);
        u.cursor = 1;
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 150,
            rows: 30,
        };
        let rows = content(Section::Hosts, &ctx);
        let rendered = text(&rows);
        assert!(rendered.contains("host connect: timeout"), "{rendered}");
        assert!(rendered.contains("ghcr.io/x/base:v1"), "{rendered}");
        assert!(rendered.contains("address  flaky.example"), "{rendered}");
        assert_eq!(
            rows.iter()
                .filter(|row| matches!(row.hit, Some(PanelHit::Row(Section::Hosts, _))))
                .count(),
            2
        );
        assert!(rows.len() <= ctx.rows);
    }

    #[test]
    fn notification_half_wraps_the_cursor_message() {
        let mut m = model();
        m.panel.notifications[0].message = format!("{}TAILMARKER", "message-word ".repeat(35));
        let mut u = ui(PanelWidth::Half, Section::Notifications);
        u.notifications_cursor = 0;
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 75,
            rows: 30,
        };
        let rows = content(Section::Notifications, &ctx);
        let rendered = text(&rows);
        assert!(
            rendered.contains("TAILMARKER"),
            "the cursor row must wrap the whole message: {rendered}"
        );
        for row in rows.iter().filter(|row| {
            row.hit.is_none()
                && matches!(
                    &row.line,
                    Line::Segs(segs) if segs
                        .first()
                        .is_some_and(|seg| seg.text == "  ")
                )
        }) {
            if let Line::Segs(segs) = &row.line {
                assert!(
                    crate::seg::seg_width(segs) <= ctx.cols,
                    "wrapped notification row exceeds {} columns: {:?}",
                    ctx.cols,
                    segs
                );
            }
        }
    }

    #[test]
    fn files_section_renders_inline_file_preview_when_set() {
        let m = model();
        let mut u = ui(PanelWidth::Full, Section::Files);
        u.file_preview = Some(crate::panel::FilePreview {
            path: "src/main.rs".into(),
            lines: (0..50).map(|i| format!("code line {i}")).collect(),
            loading: false,
            error: None,
            scroll: 10,
        });
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 150,
            rows: 38,
        };
        let out = text(&content(Section::Files, &ctx));
        // Header names the file; the close hint is present.
        assert!(out.contains("src/main.rs"), "{out}");
        assert!(out.contains("esc/q close"), "{out}");
        // Scrolled to line 10 (0-based) → the first body line is "11 …".
        assert!(out.contains("code line 10"), "{out}");
        assert!(out.contains("11"), "line numbers shown: {out}");
        // Content above the scroll point is not shown.
        assert!(
            !out.contains("code line 0\n") && !out.contains("code line 9 "),
            "{out}"
        );
    }

    #[test]
    fn files_section_preview_shows_loading_then_error() {
        let m = model();
        let mut u = ui(PanelWidth::Full, Section::Files);
        u.file_preview = Some(crate::panel::FilePreview::loading("big.bin"));
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 80,
            rows: 20,
        };
        assert!(text(&content(Section::Files, &ctx)).contains("loading"));

        u.file_preview = Some(crate::panel::FilePreview {
            path: "big.bin".into(),
            error: Some("binary file".into()),
            ..Default::default()
        });
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &m,
            ui: &u,
            cols: 80,
            rows: 20,
        };
        assert!(text(&content(Section::Files, &ctx)).contains("binary file"));
    }
}
