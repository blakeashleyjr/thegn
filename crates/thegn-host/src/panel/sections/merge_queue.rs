//! The merge-queue section (the fold-actor): per-branch land/defer status from
//! the `merge_queue` cache, with the queue-management action keys. Reads
//! `model.panel.merge_queue` (populated from the `merge_queue` table each model
//! build, and patched in place by the live drain — see
//! `handlers::merge_queue`). Each queue row carries a cursor hit aligned with
//! `ui.cursor`; the action keys (`a/A/x/l/r/c/D`) are dispatched by the loop's
//! section-key arm to `handlers::merge_queue::section_key`, so the hint row
//! below can never drift from the dispatch.

use thegn_core::attention::MqStatus;
use thegn_core::pipeline_report::display_cell;
use thegn_core::remote::GitLoc;
use thegn_core::theme::Hue;

use crate::seg::{Line, Seg, seg};

use super::{
    PanelHit, PanelRow, Section, SectionCtx, d, g, g2, hint_row, hue, list_detail, t, wrap_text,
};

/// A short host label for a queue row whose branch lives off this host, or
/// `None` for a local (same-store) branch. Derived from the row's `location`
/// descriptor (mirrored from `worktrees.location`): the ssh host, or the
/// provider's exec prefix head — so the reader can see, at a glance, which
/// queued branches sit on another machine (they get their tip bundle-fetched
/// into the target store at drain time; see `crate::merge_remote`).
fn host_label(location: &str) -> Option<String> {
    let loc = location.trim();
    if loc.is_empty() || loc == "local" {
        return None;
    }
    match GitLoc::from_db("", Some(loc)) {
        GitLoc::Local(_) => None,
        GitLoc::Remote { ssh, .. } => Some(ssh.host.clone()),
        GitLoc::Provider { control_prefix, .. } => control_prefix.first().cloned(),
    }
}

/// The hued glyph for a queue row's status string: the shared
/// [`thegn_core::attention::MqStatus::glyph`] vocabulary (also the sidebar
/// detail chip's), capability-degraded like the rest of the chrome. Unknown
/// statuses are flagged with the attention glyph.
pub(super) fn status_glyph_typed(status: MqStatus) -> Seg {
    let gl = crate::caps::active_glyphs();
    let (glyph, h) = status.glyph(gl);
    seg(hue(h), glyph)
}

fn unknown_status_glyph() -> Seg {
    seg(hue(Hue::Red), crate::caps::active_glyphs().attention)
}

/// Indices into `model.panel.merge_queue` of the rows the section shows: all
/// of them, or only the selected pipeline lane's worktrees. The renderer, the
/// cursor-list length, and the action keys all read this one list, so the row
/// a key acts on is the row under the highlighted cursor.
pub(crate) fn visible_indices(model: &crate::chrome::FrameModel, lane: Option<&str>) -> Vec<usize> {
    let paths = super::pipeline::lane_worktree_paths(model, lane);
    model
        .panel
        .merge_queue
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            paths.as_ref().is_none_or(|paths| {
                paths.contains(&crate::sidebar_pipeline::path_identity(&row.worktree))
            })
        })
        .map(|(i, _)| i)
        .collect()
}

/// The queue row under visible cursor position `cursor`, honouring the
/// selected pipeline lane (see [`visible_indices`]).
pub(crate) fn row_at_cursor<'a>(
    model: &'a crate::chrome::FrameModel,
    lane: Option<&str>,
    cursor: usize,
) -> Option<&'a thegn_core::db::MergeQueueRow> {
    visible_indices(model, lane)
        .get(cursor)
        .and_then(|&i| model.panel.merge_queue.get(i))
}

pub(super) fn content(ctx: &SectionCtx) -> Vec<PanelRow> {
    let rows: Vec<thegn_core::db::MergeQueueRow> =
        visible_indices(ctx.model, ctx.pipeline_lane.as_deref())
            .into_iter()
            .map(|i| ctx.model.panel.merge_queue[i].clone())
            .collect();
    let scope_tail = if crate::panel::scope::merge_all() {
        "merge queue empty (all projects)"
    } else {
        "merge queue empty (this project · g = all)"
    };
    if rows.is_empty() {
        let mut out = Vec::new();
        if let Some(notice) = claim_unavailable_notice(ctx.model.panel.merge_claim_error.as_deref())
        {
            out.push(notice);
        }
        out.push(PanelRow::plain(Line::segs(vec![seg(d(), scope_tail)])));
        out.push(mq_hint_row());
        return out;
    }
    if ctx.full() {
        return full_view(ctx, &rows);
    }
    let mut out: Vec<PanelRow> = Vec::new();
    if crate::panel::scope::merge_all() {
        out.push(PanelRow::plain(Line::segs(vec![seg(
            g2(),
            "all projects (g = this project)",
        )])));
    }
    if let Some(notice) = claim_unavailable_notice(ctx.model.panel.merge_claim_error.as_deref()) {
        out.push(notice);
    }
    for (i, r) in rows.iter().enumerate() {
        let status = MqStatus::parse(&r.status);
        let mut left = vec![
            status
                .map(status_glyph_typed)
                .unwrap_or_else(unknown_status_glyph),
            seg(d(), format!(" {}", display_cell(&r.branch))),
        ];
        // Off-host branches get a host chip so the reader sees which rows live on
        // another machine (their tips are bundle-fetched into the target store).
        if let Some(host) = host_label(&r.location) {
            left.push(seg(hue(Hue::Blue), format!(" @{}", display_cell(&host))));
        }
        if let Some(view) = claim_for_row(ctx, &r.worktree)
            && let Some(chip) = row_claim_chip(Some(view), thegn_core::util::now_ms())
        {
            left.push(seg(g(), "  "));
            left.push(chip);
        }
        // Blocked rows carry the reason recorded on the row. The gate branch
        // used to hardcode "breaks build" here, ignoring `error_detail` — so the
        // panel could never show WHICH test failed, and an environment failure
        // read as a verdict about the code. Always prefer the recorded detail;
        // only the headline's first line is shown (the log tail is in the row).
        if let Some((reason, tone)) = held_reason(r) {
            left.push(seg(g(), "  "));
            left.push(seg(hue(tone), display_cell(&reason)));
        }
        // A landed row under `on_landed = "expire"` is on a clock, so say so:
        // an expiry the reader cannot see is one they cannot act on before it
        // fires. The right column carries the countdown in place of the bare
        // "landed", which the ✓ glyph already conveys.
        let right = right_label(r);
        // Each queue row carries a `Row` hit so the enumerate index lines up
        // with `ui.cursor` and with `row_at_cursor` (the lane-scoped list).
        out.push(
            PanelRow::plain(Line::split(left, vec![seg(g2(), right)]))
                .with_hit(PanelHit::Row(Section::MergeQueue, i)),
        );
    }
    out.push(mq_hint_row());
    out
}

fn right_label(r: &thegn_core::db::MergeQueueRow) -> String {
    expiry_label(
        r,
        crate::panel::scope::merged_ttl_secs(),
        thegn_core::util::now(),
    )
    .unwrap_or_else(|| crate::merge_sweep::safe_display(&r.status))
}

fn held_reason(r: &thegn_core::db::MergeQueueRow) -> Option<(String, Hue)> {
    let Some(status) = MqStatus::parse(&r.status) else {
        return Some((
            format!(
                "unrecognised queue status '{}'",
                crate::merge_sweep::safe_display(&r.status)
            ),
            Hue::Red,
        ));
    };
    if !status.is_held() {
        return None;
    }
    let reason = if let Some(d) = r.error_detail.as_deref().filter(|s| !s.is_empty()) {
        let reason = d.lines().next().unwrap_or(d);
        if status == MqStatus::AgentBlocked
            && let Some(headline) = thegn_core::merge_identity_drift::hold_headline(reason)
        {
            crate::merge_sweep::safe_display(&headline)
        } else if status == MqStatus::AgentBlocked {
            match r.headless_hold_code() {
                Some(code) => format!("environment/policy blocked [{}] — {reason}", code.as_str()),
                None => format!("environment/policy blocked — {reason}"),
            }
        } else {
            reason.to_string()
        }
    } else {
        match r.conflict_paths.as_deref() {
            Some(p) if !p.is_empty() => p.replace('\n', ", "),
            _ if status == MqStatus::GateFailed => "breaks build".to_string(),
            _ if status == MqStatus::GateError => "gate could not run".to_string(),
            _ if status == MqStatus::AgentBlocked => {
                "agent blocked by environment or isolation policy".to_string()
            }
            _ => "conflict".to_string(),
        }
    };
    // Amber for an environment failure: nothing is wrong with the branch.
    let tone = if status.is_infrastructure() {
        Hue::Amber
    } else {
        Hue::Red
    };
    Some((reason, tone))
}

/// Full: queue list + a detail column for the cursor row — the one place the
/// FULL `error_detail` (gate log tail) and conflict-path list are readable
/// instead of clipped to the row's first line.
fn full_view(ctx: &SectionCtx, rows: &[thegn_core::db::MergeQueueRow]) -> Vec<PanelRow> {
    let cols = ctx.cols;
    let mut out: Vec<PanelRow> = Vec::new();
    let scope = if crate::panel::scope::merge_all() {
        "all projects (g = this project)"
    } else {
        "this project (g = all)"
    };
    out.push(PanelRow::plain(Line::segs(vec![
        seg(d(), "MERGE QUEUE"),
        seg(g2(), format!(" · {} branches · {scope}", rows.len())),
    ])));
    out.push(super::rule());

    let cursor = ctx.ui.cursor.min(rows.len().saturating_sub(1));
    let list_w = 45_usize.min(cols / 2);
    let list_rows: Vec<(Vec<Seg>, Option<usize>)> = rows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let sel = if i == cursor { "▶ " } else { "  " };
            let status = MqStatus::parse(&r.status);
            let mut l = vec![
                seg(if i == cursor { t() } else { g() }, sel),
                status
                    .map(status_glyph_typed)
                    .unwrap_or_else(unknown_status_glyph),
                seg(
                    if i == cursor { t() } else { d() },
                    format!(" {}", display_cell(&r.branch)),
                ),
            ];
            if let Some(host) = host_label(&r.location) {
                l.push(seg(hue(Hue::Blue), format!(" @{}", display_cell(&host))));
            }
            (l, Some(i))
        })
        .collect();

    let detail_w = cols.saturating_sub(list_w + 2);
    let r = &rows[cursor];
    let status = MqStatus::parse(&r.status);
    let mut detail: Vec<Vec<Seg>> = vec![
        vec![
            status
                .map(status_glyph_typed)
                .unwrap_or_else(unknown_status_glyph),
            seg(
                t(),
                format!(" {}", crate::merge_sweep::safe_display(&r.status)),
            )
            .bold(),
        ],
        vec![
            seg(d(), display_cell(&r.branch)),
            seg(g2(), " → "),
            seg(d(), display_cell(&r.target_branch)),
        ],
    ];
    if let Some(expiry) = expiry_label(
        r,
        crate::panel::scope::merged_ttl_secs(),
        thegn_core::util::now(),
    ) {
        detail.push(vec![seg(g2(), "expiry  "), seg(g2(), expiry)]);
    }
    if let Some(host) = host_label(&r.location) {
        detail.push(vec![
            seg(g2(), "host  "),
            seg(hue(Hue::Blue), display_cell(&host)),
        ]);
    }
    if let Some((label, tone)) = claim_detail_line(
        claim_for_row(ctx, &r.worktree),
        ctx.model.panel.merge_claim_error.as_deref(),
        thegn_core::util::now_ms(),
    ) {
        detail.push(vec![seg(g2(), "claim  "), seg(hue(tone), label)]);
    }
    if r.agent_attempts > 0 {
        detail.push(vec![seg(
            g2(),
            format!("agent attempts  {}", r.agent_attempts),
        )]);
    }
    if let Some(code) = r.headless_hold_code() {
        detail.push(vec![
            seg(g2(), "capability  "),
            seg(hue(Hue::Amber), code.as_str()),
        ]);
    }
    if let Some(paths) = r.conflict_paths.as_deref().filter(|s| !s.is_empty()) {
        detail.push(Vec::new());
        detail.push(vec![seg(hue(Hue::Red), "conflicts".to_string()).bold()]);
        for p in paths.lines() {
            detail.push(vec![seg(g(), "  "), seg(d(), display_cell(p))]);
        }
    }
    if let Some(err) = r.error_detail.as_deref().filter(|s| !s.is_empty()) {
        let trusted_headless_hold = r.headless_hold_code().is_some();
        detail.push(Vec::new());
        detail.push(vec![seg(g2(), "detail".to_string()).bold()]);
        // The whole recorded detail (gate log tail), line by line, wrapped —
        // the Normal row shows only the first line.
        for line in err.lines() {
            if trusted_headless_hold && line.starts_with("[thegn-headless-hold:v1:") {
                continue;
            }
            if line.is_empty() {
                detail.push(Vec::new());
            } else {
                for chunk in wrap_text(&display_cell(line), detail_w) {
                    detail.push(vec![seg(d(), chunk)]);
                }
            }
        }
    }
    out.extend(list_detail(
        Section::MergeQueue,
        &list_rows,
        &detail,
        cursor,
        list_w,
        ctx.rows.saturating_sub(out.len() + 1),
    ));
    out.push(mq_hint_row());
    out
}

fn claim_for_row<'a>(
    ctx: &SectionCtx<'a>,
    worktree: &str,
) -> Option<&'a thegn_core::store::MergeClaimView> {
    ctx.model
        .panel
        .merge_claims
        .iter()
        .find(|view| view.worktree == worktree)
}

fn claim_live(view: &thegn_core::store::MergeClaimView, now_ms: i64) -> bool {
    view.phase != "unclaimed" && view.lease_until_ms.is_some_and(|until| until > now_ms)
}

fn row_claim_chip(view: Option<&thegn_core::store::MergeClaimView>, now_ms: i64) -> Option<Seg> {
    view.filter(|view| claim_live(view, now_ms))
        .map(|_| seg(hue(Hue::Blue), "claimed"))
}

fn claim_label(
    view: Option<&thegn_core::store::MergeClaimView>,
    now_ms: i64,
) -> Option<(String, Hue)> {
    let view = view.filter(|view| view.phase != "unclaimed")?;
    let owner = view
        .owner_hint
        .as_deref()
        .filter(|hint| !hint.is_empty())
        .map(crate::merge_sweep::safe_display)
        .unwrap_or_else(|| "unknown owner".to_owned());
    let phase = crate::merge_sweep::safe_display(&view.phase);
    match view.lease_until_ms {
        Some(until) if until > now_ms => Some((
            format!(
                "claimed by {owner} · {phase} · lease {}s left",
                until.saturating_sub(now_ms) / 1000
            ),
            Hue::Blue,
        )),
        Some(until) => Some((
            format!(
                "claim by {owner} expired {}s ago · recoverable",
                now_ms.saturating_sub(until) / 1000
            ),
            Hue::Amber,
        )),
        None => Some((
            format!("claim by {owner} · {phase} · lease unavailable"),
            Hue::Amber,
        )),
    }
}

fn claim_detail_line(
    view: Option<&thegn_core::store::MergeClaimView>,
    error: Option<&str>,
    now_ms: i64,
) -> Option<(String, Hue)> {
    if let Some(error) = error {
        return Some((
            format!(
                "claim state unavailable: {}",
                crate::merge_sweep::safe_display(error)
            ),
            Hue::Amber,
        ));
    }
    claim_label(view, now_ms)
}

fn claim_unavailable_notice(error: Option<&str>) -> Option<PanelRow> {
    error.map(|_| {
        PanelRow::plain(Line::segs(vec![seg(
            hue(Hue::Amber),
            "claim state unavailable",
        )]))
    })
}

/// The right-column countdown for a landed row under `on_landed = "expire"`:
/// `✓ 6d` while the grace period runs, `✓ due` once it is up and the row is
/// waiting on the next sweep.
///
/// `None` for anything that is not a landed row on a clock, so the caller falls
/// back to the plain status text. A zero TTL means "no expiry", which correctly
/// yields no countdown.
fn expiry_label(r: &thegn_core::db::MergeQueueRow, ttl: u64, now: i64) -> Option<String> {
    if MqStatus::parse(&r.status) != Some(MqStatus::Landed) {
        return None;
    }
    if ttl == 0 {
        return None;
    }
    let gl = crate::caps::active_glyphs();
    Some(
        match thegn_core::merge_sweep::remaining_secs(r.updated_at, now, ttl) {
            Some(left) => format!(
                "{} {}",
                gl.check,
                thegn_core::merge_sweep::humanize_remaining(left)
            ),
            None => format!("{} due", gl.check),
        },
    )
}

/// The per-section key hints (the same keys the event loop dispatches to
/// `handlers::merge_queue::section_key`, so they can't drift).
fn mq_hint_row() -> PanelRow {
    hint_row(&[
        ("a/A", "add"),
        ("x", "remove"),
        ("l", "land"),
        ("r", "retry"),
        // Under `on_landed = "expire"` this also sweeps the merged worktrees, so
        // the hint says "sweep", not "clear rows" — the visible effect is the
        // worktrees leaving the sidebar, not a row count changing.
        ("c", "sweep ✓"),
        ("D", "drain"),
    ])
}

#[cfg(test)]
mod expiry_tests {
    use super::*;
    use thegn_core::store::{MergeRetryOutcome, MergeStatusFields, WorktreeAuxStore};

    fn row(status: &str, updated_at: i64) -> thegn_core::db::MergeQueueRow {
        thegn_core::db::MergeQueueRow {
            worktree: "/wt/a".into(),
            branch: "feat".into(),
            target_branch: "main".into(),
            status: status.into(),
            queued_at: updated_at,
            updated_at,
            result_oid: None,
            conflict_paths: None,
            error_detail: None,
            location: String::new(),
            agent_attempts: 0,
            isolated: false,
        }
    }

    /// Only a landed row is on a clock; everything else keeps its status text.
    #[test]
    fn only_landed_rows_get_a_countdown() {
        let now = thegn_core::util::now();
        for s in ["queued", "deferred", "gate_failed", "ready", "needs_human"] {
            assert_eq!(expiry_label(&row(s, now), 7 * 24 * 3600, now), None, "{s}");
        }
        assert!(expiry_label(&row("landed", now), 7 * 24 * 3600, now).is_some());
    }

    /// A zero mirror means no grace period at all (`move`/`remove`/ttl 0), so
    /// the row must not claim to be expiring.
    #[test]
    fn no_countdown_without_a_grace_period() {
        let now = thegn_core::util::now();
        assert_eq!(expiry_label(&row("landed", now), 0, now), None);
    }

    #[test]
    fn countdown_uses_explicit_ttl_without_shared_state() {
        let now = thegn_core::util::now();
        let landed = row("landed", now);
        assert_eq!(expiry_label(&landed, 0, now), None);
        assert!(expiry_label(&landed, 7 * 24 * 3600, now).is_some());
    }

    #[test]
    fn the_countdown_reads_down_then_says_due() {
        let ttl = 7 * 24 * 3600u64;
        let now = thegn_core::util::now();
        // Just landed ⇒ the full window, in days.
        let fresh = expiry_label(&row("landed", now), ttl, now).unwrap();
        assert!(fresh.ends_with("7d"), "{fresh}");
        // Past the window ⇒ waiting on the next sweep.
        let old = expiry_label(&row("landed", now - ttl as i64 - 1), ttl, now).unwrap();
        assert!(old.ends_with("due"), "{old}");
    }

    #[test]
    fn landed_countdown_is_visible_in_normal_half_and_full_details() {
        crate::panel::scope::set_merged_ttl_secs(7 * 24 * 3600);
        // Landed an hour ago, not "now": a label computed exactly at the 7d boundary flips to 6d if rendering
        // crosses the next second (flaked in gate p-fint-33-8).
        let landed = row("landed", thegn_core::util::now() - 3600);
        let expected = expiry_label(
            &landed,
            crate::panel::scope::merged_ttl_secs(),
            thegn_core::util::now(),
        )
        .unwrap();
        let model = crate::chrome::FrameModel {
            panel: crate::panel::PanelData {
                merge_queue: vec![landed],
                ..Default::default()
            },
            ..Default::default()
        };
        let render_width = |width| {
            let ui = crate::panel::PanelUi {
                open: Section::MergeQueue,
                width,
                ..Default::default()
            };
            let ctx = SectionCtx {
                pipeline_lane: None,
                model: &model,
                ui: &ui,
                cols: 150,
                rows: 30,
            };
            content(&ctx)
                .iter()
                .map(|row| match &row.line {
                    Line::Blank => String::new(),
                    Line::Fill { ch, .. } => ch.to_string(),
                    Line::Segs(parts) => parts
                        .iter()
                        .map(|part| part.text.clone())
                        .collect::<String>(),
                    Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => format!(
                        "{} {}",
                        l.iter().map(|part| part.text.clone()).collect::<String>(),
                        r.iter().map(|part| part.text.clone()).collect::<String>()
                    ),
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        for width in [
            crate::layout::PanelWidth::Normal,
            crate::layout::PanelWidth::Half,
            crate::layout::PanelWidth::Full,
        ] {
            let rendered = render_width(width);
            assert!(rendered.contains(&expected), "{width:?}: {rendered}");
        }
    }

    #[test]
    fn full_view_shows_typed_headless_hold_code() {
        let mut held = row("agent_blocked", thegn_core::util::now());
        held.error_detail = Some(
            thegn_core::agent_task::HeadlessCapabilityCode::UnsupportedHeadlessPlatform
                .hold_detail("headless agent handoff is unsupported; held"),
        );
        let model = crate::chrome::FrameModel {
            panel: crate::panel::PanelData {
                merge_queue: vec![held],
                ..Default::default()
            },
            ..Default::default()
        };
        let ui = crate::panel::PanelUi {
            open: Section::MergeQueue,
            width: crate::layout::PanelWidth::Full,
            ..Default::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: None,
            model: &model,
            ui: &ui,
            cols: 150,
            rows: 30,
        };

        let rendered = content(&ctx)
            .iter()
            .filter_map(|row| match &row.line {
                Line::Segs(parts) => Some(
                    parts
                        .iter()
                        .map(|part| part.text.as_str())
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            rendered.contains("unsupported_headless_platform"),
            "{rendered}"
        );
        assert!(!rendered.contains("[thegn-headless-hold:v1:"), "{rendered}");
    }

    #[test]
    fn held_reason_uses_the_complete_typed_status_table() {
        for status in MqStatus::ALL {
            assert_eq!(
                held_reason(&row(status.as_str(), 1)).is_some(),
                status.is_held(),
                "reason column for {}",
                status.as_str()
            );
        }
        assert_eq!(
            held_reason(&row("unknown-status", 1)),
            Some((
                "unrecognised queue status 'unknown-status'".into(),
                Hue::Red
            ))
        );
    }

    #[test]
    fn unknown_status_is_flagged_with_its_raw_value() {
        let (reason, tone) = held_reason(&row("future_status", 1)).unwrap();
        assert_eq!(tone, Hue::Red);
        assert!(reason.contains("future_status"));
    }

    #[test]
    fn right_column_status_is_sanitized() {
        let label = right_label(&row("evil\u{1b}[2J\u{202e}", 1));
        assert!(!label.contains('\u{1b}'));
        assert!(!label.contains('\u{202e}'));
        assert!(label.starts_with("evil"));
    }

    #[test]
    fn held_reason_uses_identity_drift_label_for_a_drift_hold() {
        let mut row = row("agent_blocked", 1);
        row.error_detail = Some(thegn_core::merge_identity_drift::candidate_drift_detail(
            "registration changed",
        ));

        let (reason, tone) = held_reason(&row).unwrap();
        assert!(reason.starts_with("identity drift — registration changed"));
        assert!(!reason.contains("environment/policy"));
        assert_eq!(tone, Hue::Amber);
    }

    #[test]
    fn persisted_agent_blocked_row_keeps_its_reason_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("q.db");
        let db = thegn_core::db::Db::open_at(&path).unwrap();
        db.enqueue_merge("/wt/a", "feat", "main").unwrap();
        db.replace_merge_status(
            "/wt/a",
            "agent_blocked",
            &MergeStatusFields {
                error_detail: Some("sandbox floor not met".into()),
                ..Default::default()
            },
        )
        .unwrap();
        drop(db);

        let db = thegn_core::db::Db::open_at(&path).unwrap();
        let rows = db.list_merge_queue().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            held_reason(&rows[0]),
            Some((
                "environment/policy blocked — sandbox floor not met".into(),
                Hue::Amber
            ))
        );
    }

    #[test]
    fn agent_blocked_retry_rearms_with_attempts_unspent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("q.db");
        let db = thegn_core::db::Db::open_at(&path).unwrap();
        db.enqueue_merge("/wt/a", "feat", "main").unwrap();
        db.replace_merge_status(
            "/wt/a",
            "agent_blocked",
            &MergeStatusFields {
                error_detail: Some("sandbox floor not met".into()),
                ..Default::default()
            },
        )
        .unwrap();
        drop(db);

        let db = thegn_core::db::Db::open_at(&path).unwrap();
        let rows = db.list_merge_queue().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "agent_blocked");
        db.set_merge_agent_attempts("/wt/a", 2).unwrap();
        assert_eq!(
            db.retry_held_merge_entry("/wt/a").unwrap(),
            MergeRetryOutcome::Rearmed
        );
        let rows = db.list_merge_queue().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "queued");
        assert_eq!(rows[0].agent_attempts, 0);
    }
}

#[cfg(test)]
mod claim_tests {
    use super::*;

    fn claim(
        phase: &str,
        lease_until_ms: Option<i64>,
        owner_hint: Option<&str>,
    ) -> thegn_core::store::MergeClaimView {
        thegn_core::store::MergeClaimView {
            worktree: "/wt/a".to_owned(),
            generation: 1,
            phase: phase.to_owned(),
            lease_until_ms,
            owner_hint: owner_hint.map(str::to_owned),
        }
    }

    #[test]
    fn claim_label_covers_unclaimed_live_expired_and_missing_hint() {
        let now = 10_000;
        assert_eq!(
            claim_label(Some(&claim("unclaimed", None, None)), now),
            None
        );

        let live = claim("claimed_no_child", Some(now + 60_000), Some("thegn pid 7"));
        let (label, tone) = claim_label(Some(&live), now).unwrap();
        assert_eq!(tone, Hue::Blue);
        assert!(label.contains("claimed by thegn pid 7"), "{label}");
        assert!(label.contains("60s left"), "{label}");

        let expired = claim("settled", Some(now - 5_000), Some("drain-a"));
        let (label, tone) = claim_label(Some(&expired), now).unwrap();
        assert_eq!(tone, Hue::Amber);
        assert!(label.contains("expired 5s ago"), "{label}");
        assert!(label.contains("recoverable"), "{label}");

        let missing_hint = claim("claimed_no_child", None, None);
        let (label, _) = claim_label(Some(&missing_hint), now).unwrap();
        assert!(label.contains("unknown owner"), "{label}");
        assert!(label.contains("lease unavailable"), "{label}");
    }

    #[test]
    fn full_view_says_claim_state_unavailable_on_a_read_error() {
        let line = claim_detail_line(None, Some("boom"), 10_000).unwrap();
        assert_eq!(line.1, Hue::Amber);
        assert!(
            line.0.contains("claim state unavailable: boom"),
            "{}",
            line.0
        );
        assert!(!line.0.contains("claimed by"), "{}", line.0);
    }

    #[test]
    fn unavailable_claim_state_has_one_panel_notice_without_row_chip_text() {
        let notice = claim_unavailable_notice(Some("boom")).unwrap();
        let Line::Segs(segments) = notice.line else {
            panic!("claim notice should be a text row");
        };
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "claim state unavailable");
        assert!(claim_unavailable_notice(None).is_none());
    }

    #[test]
    fn normal_row_marks_a_live_claim() {
        let live = claim("claimed_no_child", Some(70_000), Some("test-drain"));
        let chip = row_claim_chip(Some(&live), 10_000).unwrap();
        assert_eq!(chip.text, "claimed");
    }
}

#[cfg(test)]
mod lane_scope_tests {
    use super::*;

    fn queue_row(worktree: &str, branch: &str) -> thegn_core::db::MergeQueueRow {
        thegn_core::db::MergeQueueRow {
            worktree: worktree.into(),
            branch: branch.into(),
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
        }
    }

    /// Two queued branches; the only pipeline lane (`THE-1`) owns the second.
    fn lane_model() -> crate::chrome::FrameModel {
        let mut model = crate::chrome::FrameModel::default();
        model.panel.merge_queue = vec![
            queue_row("/wt/a", "branch-a"),
            queue_row("/wt/b", "branch-b"),
        ];
        model.dispatches.rows = vec![thegn_core::issue::AgentDispatch {
            id: 1,
            issue_id: "THE-1".to_string(),
            worktree_path: "/wt/b".to_string(),
            agent_name: "worker".to_string(),
            dispatched_at_ms: 1_000,
            status: thegn_core::issue::AgentDispatchStatus::Running,
            stage: Some("code".to_string()),
            parent_id: None,
            session_id: None,
            artifact_path: None,
            note: None,
            chunk_path: None,
            report: None,
            exit_code: None,
            exited_at_ms: None,
        }];
        model.dispatches.lanes = crate::sidebar_pipeline::lanes(&model.dispatches.rows);
        model
    }

    fn row_text(line: &Line) -> String {
        match line {
            Line::Segs(parts) => parts.iter().map(|part| part.text.as_str()).collect(),
            Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => l
                .iter()
                .chain(r.iter())
                .map(|part| part.text.as_str())
                .collect(),
            Line::Blank | Line::Fill { .. } => String::new(),
        }
    }

    /// Regression: with a lane selected the section shows only that lane's
    /// rows, but the action keys indexed the UNFILTERED queue, so `x`/`l` on
    /// the highlighted `branch-b` (visible row 0) acted on `branch-a`.
    #[test]
    fn lane_scoped_cursor_resolves_to_the_highlighted_row() {
        let model = lane_model();
        let lane = Some("THE-1");
        assert_eq!(visible_indices(&model, lane), vec![1]);
        let row = row_at_cursor(&model, lane, 0).expect("lane row at cursor 0");
        assert_eq!(row.branch, "branch-b");
        assert!(row_at_cursor(&model, lane, 1).is_none());

        let ui = crate::panel::PanelUi {
            open: Section::MergeQueue,
            ..Default::default()
        };
        let ctx = SectionCtx {
            pipeline_lane: lane.map(str::to_string),
            model: &model,
            ui: &ui,
            cols: 80,
            rows: 30,
        };
        let rendered = content(&ctx);
        let hit_row = rendered
            .iter()
            .find(|r| r.hit == Some(PanelHit::Row(Section::MergeQueue, 0)))
            .expect("visible row 0 has a cursor hit");
        assert!(row_text(&hit_row.line).contains("branch-b"));
        assert_eq!(
            super::super::list_len(Section::MergeQueue, &ctx),
            Some(1),
            "cursor list length must match the lane-scoped rows"
        );
    }

    #[test]
    fn no_lane_keeps_every_row_in_queue_order() {
        let model = lane_model();
        assert_eq!(visible_indices(&model, None), vec![0, 1]);
        assert_eq!(
            row_at_cursor(&model, None, 1).map(|r| r.branch.as_str()),
            Some("branch-b")
        );
    }

    #[test]
    fn a_vanished_lane_scopes_to_nothing() {
        let model = lane_model();
        assert!(visible_indices(&model, Some("THE-404")).is_empty());
        assert!(row_at_cursor(&model, Some("THE-404"), 0).is_none());
    }
}
