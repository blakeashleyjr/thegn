//! The loading-screen BODY layout: gauge rule, timeline-rail step rows with a
//! right-aligned elapsed column, reserved progress/hint/error sub-lines, and
//! the context block — everything below the wordmark while `load_steps` is
//! non-empty. Pure surface painting: a function of (rect, steps, context,
//! caps, ambient clock); the splash-scoped ticker merely causes repaints.
//!
//! Layout contract (the no-bounce guarantee, locked by tests): for a given
//! plan the block height is CONSTANT — `steps.len()` rows plus a fixed
//! fixed sub-line reserve after the steps (progress bar, hint, or wrapped
//! error). State transitions can never change step positions or height, so the
//! wordmark above never re-centers.
//!
//! ```text
//! ─────────────── 3/5 · 0:41 ───────────────      gauge
//! ✓ connect podman                     0.3s
//! ✓ resolve image                      0.8s
//! ◐ pull ghcr.io/blake/dev:latest       38s       ← cursor
//! ◇ create container
//! ◇ shell
//! │   ▓▓▓▓▓▓▓░░░░░░░░░░  142 MB / 380 MB          ← reserved sub-lines
//! │   network-bound — a cold pull can …
//!
//!   env        gpu-sprite                          context block
//!   placement  provider:sprites
//! ```

use termwiz::color::ColorAttribute;
use termwiz::surface::Surface;
use unicode_width::UnicodeWidthStr;

use crate::chrome::{self, LoadStep, S, StepState, col};
use crate::compositor::Rect;
use crate::loading::{catalog, plan};

/// Minimum sub-line rows for an active step's progress bar and live detail.
pub(crate) const SUBLINE_RESERVE: usize = 2;
/// A FAILED step wraps its full error, which is often long (a provider HTTP
/// error like `machine0 mcp vm_list: HTTP 429 Too Many Requests: {…}` used to
/// clip mid-message at "HTTP"). Give it more lines so the actual cause is
/// readable; `reserved_rows` reserves for this worst case so the anchor doesn't
/// jump when a step fails.
const ERROR_SUBLINE_RESERVE: usize = 6;
/// Fixed width of the right-aligned elapsed column (fits `12m34s`).
const ELAPSED_W: usize = 6;
/// Content-height floor: absorbs the generic materialize seed (3 steps) being
/// replaced by a longer backend-aware plan without the wordmark jumping.
const RESERVE_MIN: usize = 12;
/// Progress-bar cell budget.
const BAR_W: usize = 20;
/// Max content width for a floating sub-line (error / slow hint / progress
/// detail). Sub-lines are NOT bound by the label-column `block_w` — an exit
/// error or a slow hint gets the full centered content width (up to this cap)
/// so it wraps instead of clipping to the short step-label column.
const SUBLINE_MAX: usize = 60;

/// Total body rows the loading layout will occupy for this plan in `rect` —
/// the value the splash reserves so its vertical anchor is a pure function of
/// the plan and the rect (not of tick-by-tick state). A failed step's error is
/// measured at the width `draw_body` wraps it to, so an error that fits the
/// fixed error reserve does not move the anchor.
pub(crate) fn reserved_rows(rect: Rect, steps: &[LoadStep], ctx: &[(String, String)]) -> usize {
    let ctx_rows = if ctx.is_empty() { 0 } else { 1 + ctx.len() };
    let sub_w = Columns::new(rect, steps).sub_w;
    let error_rows = steps
        .iter()
        .filter(|step| step.state == StepState::Failed)
        .filter_map(|step| step.detail.as_deref())
        .map(|detail| wrap(detail, sub_w, usize::MAX).len())
        .max()
        .unwrap_or(ERROR_SUBLINE_RESERVE)
        .max(ERROR_SUBLINE_RESERVE);
    (1 + steps.len() + SUBLINE_RESERVE.max(error_rows) + ctx_rows).max(RESERVE_MIN)
}

/// Horizontal layout of the body, shared by `reserved_rows` and
/// `draw_body` so the reservation measures text at the drawn width.
struct Columns {
    /// Left edge of the step block.
    bx: usize,
    /// Width of the step block (glyph, label, elapsed column).
    block_w: usize,
    /// Left edge of a sub-line's text.
    sub_x: usize,
    /// Width a sub-line wraps to.
    sub_w: usize,
}

impl Columns {
    fn new(rect: Rect, steps: &[LoadStep]) -> Self {
        let max_label = steps
            .iter()
            .map(|s| UnicodeWidthStr::width(s.label.as_str()))
            .max()
            .unwrap_or(0);
        // glyph(1) + space(1) + label + gap(2) + elapsed column.
        let needed = (2 + max_label + 2 + ELAPSED_W).max(26);
        let cap = rect.cols.saturating_sub(4).clamp(12, 56);
        let block_w = needed.min(cap);
        let bx = rect.x + rect.cols.saturating_sub(block_w) / 2;
        // Sub-lines start under the timeline rail (`bx + 4`) and may run wider
        // than the label column — out to a small right gutter, capped at
        // SUBLINE_MAX — so a git error / slow hint wraps rather than clipping.
        let sub_x = bx + 4;
        let sub_w = (rect.x + rect.cols)
            .saturating_sub(sub_x + 2)
            .min(SUBLINE_MAX);
        Self {
            bx,
            block_w,
            sub_x,
            sub_w,
        }
    }
}

/// The cursor step: the running one, else the failure, else none. Its detail
/// is rendered in the fixed reserve after the step rows.
fn cursor(steps: &[LoadStep]) -> Option<usize> {
    steps
        .iter()
        .position(|s| s.state == StepState::Active)
        .or_else(|| steps.iter().position(|s| s.state == StepState::Failed))
}

/// One sub-line: colored segments drawn after the rail glyph.
struct SubLine {
    segs: Vec<(String, ColorAttribute)>,
}

/// Sub-lines for the cursor step: a failed step wraps its error in red; an
/// active step shows its progress bar and detail (or its slow-step hint).
fn sublines(step: &LoadStep, accent: ColorAttribute, width: usize) -> Vec<SubLine> {
    let mut out = Vec::new();
    if step.state == StepState::Failed {
        let err = step.detail.clone().unwrap_or_else(|| "failed".into());
        let red = chrome::theme_color(thegn_core::theme::RED);
        for line in wrap(&err, width, usize::MAX) {
            out.push(SubLine {
                segs: vec![(line, red)],
            });
        }
        return out;
    }
    if step.state != StepState::Active {
        return out;
    }
    if let Some((done, total)) = step.progress {
        let bytes = match total {
            Some(t) => format!("  {} / {}", plan::fmt_bytes(done), plan::fmt_bytes(t)),
            None => format!("  {}", plan::fmt_bytes(done)),
        };
        let bar_w = BAR_W.min(width.saturating_sub(UnicodeWidthStr::width(bytes.as_str())));
        let frac = total.filter(|t| *t > 0).map(|t| done as f64 / t as f64);
        let (fill, empty) = plan::bar(bar_w, frac);
        out.push(SubLine {
            segs: vec![(fill, accent), (empty, col(S::Ghost)), (bytes, col(S::Dim))],
        });
    }
    // Detail (live status) wins over the generic slow hint; either renders
    // dim. The hint appears once the step's elapsed crosses its threshold —
    // sampled at draw time, so the ticker surfaces it with no extra state.
    let text = match &step.detail {
        // The byte progress already renders on the bar line — don't repeat it.
        Some(d) if step.progress.is_none() => Some(d.clone()),
        _ => step
            .started_at
            .and_then(|t| catalog::slow_hint(step.kind, t.elapsed()))
            .map(str::to_string),
    };
    if let Some(t) = text {
        // Wrap across the active-step reserve still free after its progress
        // bar (the whole reserve when there is no progress bar), so a hint —
        // "…it may be wedged; press Esc to cancel" — shows its actionable tail
        // instead of clipping to one truncated line.
        let remaining = SUBLINE_RESERVE.saturating_sub(out.len());
        for line in wrap(&t, width, remaining) {
            out.push(SubLine {
                segs: vec![(line, col(S::Faint))],
            });
        }
    }
    out.truncate(SUBLINE_RESERVE);
    out
}

/// The elapsed-column text for a step: live for the running one, the frozen
/// duration for finished ones, blank for pending.
fn elapsed_text(step: &LoadStep) -> Option<String> {
    match step.state {
        StepState::Active => step.started_at.map(|t| plan::fmt_elapsed(t.elapsed())),
        StepState::Done | StepState::Failed => step.took.map(plan::fmt_elapsed),
        StepState::Pending => None,
    }
}

/// Total splash elapsed time: live while a step is Active, then frozen at the
/// latest recorded completion instant. A terminal splash can remain drawn for
/// a long time without making its gauge jump on an unrelated repaint.
fn gauge_elapsed(steps: &[LoadStep]) -> Option<std::time::Duration> {
    let first_start = steps.iter().filter_map(|step| step.started_at).min()?;
    if steps.iter().any(|step| step.state == StepState::Active) {
        return Some(first_start.elapsed());
    }
    steps
        .iter()
        .filter_map(|step| step.started_at.zip(step.took))
        .map(|(started_at, took)| started_at + took)
        .max()
        .map(|finished_at| finished_at.saturating_duration_since(first_start))
}

/// Draw the loading body into `rect` starting at row `y0`. Returns nothing;
/// clamps to the rect. `y0` comes from the splash's centering math (which
/// used [`reserved_rows`], so the body always fits its reservation).
pub(crate) fn draw_body(
    surface: &mut Surface,
    rect: Rect,
    y0: usize,
    steps: &[LoadStep],
    ctx: &[(String, String)],
    accent: ColorAttribute,
    bg: ColorAttribute,
) {
    if steps.is_empty() {
        return;
    }
    let g = crate::caps::active_glyphs();
    let bottom = rect.y + rect.rows;
    let Columns {
        bx,
        block_w,
        sub_x,
        sub_w,
    } = Columns::new(rect, steps);
    let label_budget = block_w.saturating_sub(2 + 2 + ELAPSED_W);

    // ── gauge ────────────────────────────────────────────────────────────
    let done = steps.iter().filter(|s| s.state == StepState::Done).count();
    let failed = steps.iter().any(|s| s.state == StepState::Failed);
    let total_elapsed = gauge_elapsed(steps).map(plan::fmt_elapsed);
    let mid = match (failed, &total_elapsed) {
        (true, Some(e)) => format!(" {} failed · {} ", g.cross, e),
        (true, None) => format!(" {} failed ", g.cross),
        (false, Some(e)) => format!(" {}/{} · {} ", done, steps.len(), e),
        (false, None) => format!(" {}/{} ", done, steps.len()),
    };
    let mid_fg = if failed {
        chrome::theme_color(thegn_core::theme::RED)
    } else {
        col(S::Dim)
    };
    if y0 < bottom {
        let mid_w = UnicodeWidthStr::width(mid.as_str()).min(block_w);
        let side = block_w.saturating_sub(mid_w);
        let (l, r) = (side / 2, side - side / 2);
        chrome::draw_text(surface, bx, y0, &g.box_h.repeat(l), col(S::Ghost), bg, l);
        chrome::draw_text(surface, bx + l, y0, &mid, mid_fg, bg, mid_w);
        chrome::draw_text(
            surface,
            bx + l + mid_w,
            y0,
            &g.box_h.repeat(r),
            col(S::Ghost),
            bg,
            r,
        );
    }

    // ── fixed step rows + reserved sub-lines ────────────────────────────
    let cur = cursor(steps);
    let mut y = y0 + 1;
    for step in steps {
        if y >= bottom {
            break;
        }
        let (glyph, glyph_fg) = plan::visual_glyph_live(step.state, accent, true);
        chrome::draw_text(surface, bx, y, glyph, glyph_fg, bg, 1);
        let label = truncate(&step.label, label_budget);
        chrome::draw_text(
            surface,
            bx + 2,
            y,
            &label,
            plan::label_color(step.state),
            bg,
            label_budget,
        );
        if let Some(e) = elapsed_text(step) {
            let w = UnicodeWidthStr::width(e.as_str()).min(ELAPSED_W);
            let fg = if step.state == StepState::Active {
                col(S::Dim)
            } else {
                col(S::Ghost)
            };
            chrome::draw_text(surface, bx + block_w - w, y, &e, fg, bg, w);
        }
        y += 1;
    }
    let subline_start = y;
    let detail_lines = cur
        .map(|index| sublines(&steps[index], accent, sub_w))
        .unwrap_or_default();
    let reserve = SUBLINE_RESERVE
        .max(ERROR_SUBLINE_RESERVE)
        .max(detail_lines.len());
    for (j, line) in detail_lines.iter().take(reserve).enumerate() {
        let row = subline_start + j;
        if row >= bottom {
            break;
        }
        chrome::draw_text(surface, bx, row, g.box_v, col(S::Ghost), bg, 1);
        let mut x = sub_x;
        for (text, fg) in &line.segs {
            chrome::draw_text(
                surface,
                x,
                row,
                text,
                *fg,
                bg,
                (sub_x + sub_w).saturating_sub(x),
            );
            x += UnicodeWidthStr::width(text.as_str());
        }
    }
    y = subline_start + reserve;

    // ── context block ────────────────────────────────────────────────────
    if ctx.is_empty() {
        return;
    }
    y += 1; // gap
    let key_w = ctx
        .iter()
        .map(|(k, _)| UnicodeWidthStr::width(k.as_str()))
        .max()
        .unwrap_or(0);
    for (k, v) in ctx {
        if y >= bottom {
            break;
        }
        let kx = bx + 2;
        chrome::draw_text(surface, kx, y, k, col(S::Ghost), bg, key_w);
        let vx = kx + key_w + 2;
        chrome::draw_text(
            surface,
            vx,
            y,
            v,
            col(S::Dim),
            bg,
            (rect.x + rect.cols).saturating_sub(vx),
        );
        y += 1;
    }
}

/// The one-line status for the Small/Text splash variants:
/// `◐ 3/5 pull image · 37% · 38s`, parts dropped right-to-left elsewhere by
/// clipping. Returns colored segments for `centered_parts`-style rendering.
pub(crate) fn compact_line(
    steps: &[LoadStep],
    accent: ColorAttribute,
) -> Vec<(String, ColorAttribute)> {
    let Some(step) = cursor(steps).map(|i| &steps[i]).or_else(|| steps.last()) else {
        return Vec::new();
    };
    let done = steps.iter().filter(|s| s.state == StepState::Done).count();
    let (glyph, glyph_fg) = plan::visual_glyph_live(step.state, accent, true);
    let mut parts = vec![
        (format!("{glyph} "), glyph_fg),
        (format!("{}/{} ", done, steps.len()), col(S::Dim)),
        (step.label.clone(), plan::label_color(step.state)),
    ];
    let middot = crate::caps::active_glyphs().middot;
    if step.state == StepState::Failed {
        parts.push((
            format!(" {middot} failed"),
            chrome::theme_color(thegn_core::theme::RED),
        ));
        return parts;
    }
    if let Some((d, Some(t))) = step.progress
        && t > 0
    {
        let percent = (d as f64 / t as f64).clamp(0.0, 1.0) * 100.0;
        parts.push((
            format!(" {middot} {}%", percent.round() as u64),
            col(S::Dim),
        ));
    }
    if let Some(e) = elapsed_text(step) {
        parts.push((format!(" {middot} {e}"), col(S::Ghost)));
    }
    parts
}

/// Truncate `s` to `width` display columns, ellipsized via the caps glyph.
fn truncate(s: &str, width: usize) -> String {
    if UnicodeWidthStr::width(s) <= width {
        return s.to_string();
    }
    ellipsize(s, width)
}

/// Keep a prefix of `s` that fits before the caps ellipsis, then add it.
fn ellipsize(s: &str, width: usize) -> String {
    let ell = crate::caps::active_glyphs().ellipsis;
    let ell_w = UnicodeWidthStr::width(ell);
    if width < ell_w {
        return ell.chars().take(width).collect();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = UnicodeWidthStr::width(c.to_string().as_str());
        if w + cw > width.saturating_sub(ell_w) {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push_str(ell);
    out
}

/// Greedy word-wrap into at most `max_lines` lines of `width` columns; the
/// last line is truncated if the text keeps going.
fn wrap(s: &str, width: usize, max_lines: usize) -> Vec<String> {
    if width == 0 || max_lines == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    'words: for word in s.split_whitespace() {
        if UnicodeWidthStr::width(word) > width {
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
                if lines.len() > max_lines {
                    break;
                }
            }
            let mut part = String::new();
            for ch in word.chars() {
                let ch_width = UnicodeWidthStr::width(ch.to_string().as_str());
                if !part.is_empty() && UnicodeWidthStr::width(part.as_str()) + ch_width > width {
                    lines.push(std::mem::take(&mut part));
                    if lines.len() > max_lines {
                        break 'words;
                    }
                }
                part.push(ch);
            }
            if !part.is_empty() {
                lines.push(part);
                if lines.len() > max_lines {
                    break;
                }
            }
            continue;
        }
        let need = if cur.is_empty() { 0 } else { 1 } + UnicodeWidthStr::width(word);
        if !cur.is_empty() && UnicodeWidthStr::width(cur.as_str()) + need > width {
            lines.push(std::mem::take(&mut cur));
            if lines.len() > max_lines {
                break;
            }
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        if let Some(last) = lines.last_mut() {
            *last = ellipsize(last, width);
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome::StepKind;

    fn lines(s: &mut Surface) -> Vec<String> {
        s.screen_cells()
            .iter()
            .map(|row| row.iter().map(|c| c.str()).collect::<String>())
            .collect()
    }

    fn rect(cols: usize, rows: usize) -> Rect {
        Rect {
            x: 0,
            y: 0,
            cols,
            rows,
        }
    }

    fn plan_steps(cursor: usize, failed: bool) -> Vec<LoadStep> {
        let labels = ["connect", "image", "container", "shell"];
        crate::loading::plan::LoadPlan::from_cursor(&labels, cursor, failed).into_steps()
    }

    #[test]
    fn terminal_gauge_freezes_at_the_latest_step_completion() {
        let first_start = std::time::Instant::now() - std::time::Duration::from_secs(30);
        let mut first = LoadStep::done("resolve");
        first.started_at = Some(first_start);
        first.took = Some(std::time::Duration::from_secs(2));
        let mut last = LoadStep::failed("create");
        last.started_at = Some(first_start + std::time::Duration::from_secs(5));
        last.took = Some(std::time::Duration::from_secs(3));

        assert_eq!(
            gauge_elapsed(&[first, last]),
            Some(std::time::Duration::from_secs(8))
        );
    }

    fn draw(steps: &[LoadStep], ctx: &[(String, String)]) -> Vec<String> {
        let mut s = Surface::new(60, 20);
        draw_body(
            &mut s,
            rect(60, 20),
            0,
            steps,
            ctx,
            ColorAttribute::Default,
            ColorAttribute::Default,
        );
        lines(&mut s)
    }

    #[test]
    fn reserve_is_constant_across_cursor_and_failure() {
        // The no-bounce contract: same plan, any state ⇒ same reservation.
        let ctx = vec![("env".to_string(), "local".to_string())];
        let r = rect(60, 20);
        let r0 = reserved_rows(r, &plan_steps(0, false), &ctx);
        let rmid = reserved_rows(r, &plan_steps(2, false), &ctx);
        let rdone = reserved_rows(r, &plan_steps(9, false), &ctx);
        let rfail = reserved_rows(r, &plan_steps(1, true), &ctx);
        assert!(r0 == rmid && rmid == rdone && rdone == rfail, "constant");
        // Floor absorbs the short generic seed.
        assert!(reserved_rows(r, &plan_steps(0, false), &[]) >= RESERVE_MIN);
    }

    /// The error reserve is measured at the width the error is drawn at. It
    /// was measured at 6 columns, so any error over a few words grew the
    /// reservation on failure (moving the wordmark) though it fit the fixed
    /// six-line reserve when drawn.
    #[test]
    fn an_error_that_fits_the_reserve_does_not_move_the_anchor() {
        let ctx = vec![("env".to_string(), "local".to_string())];
        let r = rect(60, 20);
        let running = reserved_rows(r, &plan_steps(1, false), &ctx);
        let mut failed = plan_steps(1, true);
        failed[1] = failed[1]
            .clone()
            .with_detail("Host key verification failed while reading from origin");
        assert_eq!(reserved_rows(r, &failed, &ctx), running);
        // The drawn error really does fit the fixed reserve at this width.
        let sub_w = Columns::new(r, &failed).sub_w;
        let drawn = wrap(failed[1].detail.as_deref().unwrap(), sub_w, usize::MAX);
        assert!(drawn.len() <= ERROR_SUBLINE_RESERVE, "{drawn:?}");
    }

    /// An error longer than the fixed reserve still grows the reservation to
    /// the number of rows it is drawn on, so the context block is not pushed
    /// past the reserved area.
    #[test]
    fn an_error_longer_than_the_reserve_reserves_its_drawn_rows() {
        let r = rect(60, 20);
        let mut failed = plan_steps(1, true);
        failed[1] = failed[1].clone().with_detail("word ".repeat(80));
        let sub_w = Columns::new(r, &failed).sub_w;
        let drawn = wrap(failed[1].detail.as_deref().unwrap(), sub_w, usize::MAX).len();
        assert!(drawn > ERROR_SUBLINE_RESERVE);
        assert_eq!(reserved_rows(r, &failed, &[]), 1 + failed.len() + drawn);
    }

    #[test]
    fn gauge_shows_progress_and_elapsed() {
        let steps = plan_steps(2, false);
        let all = draw(&steps, &[]).join("\n");
        assert!(all.contains("2/4"), "done/total on the gauge: {all}");
    }

    #[test]
    fn gauge_flips_to_failed() {
        let steps = plan_steps(1, true);
        let all = draw(&steps, &[]).join("\n");
        assert!(all.contains("failed"), "{all}");
    }

    #[test]
    fn progress_bar_and_bytes_render_under_the_active_step() {
        let mut steps = plan_steps(1, false);
        steps[1].progress = Some((142_000_000, Some(380_000_000)));
        let l = draw(&steps, &[]);
        // The fixed step rows follow the gauge; reserved sub-lines follow all
        // step rows, so the bar remains below the active step.
        let g = crate::caps::active_glyphs();
        assert!(l[5].contains(g.bar_fill), "bar fill: {:?}", l[5]);
        assert!(l[5].contains(g.bar_empty), "bar empty: {:?}", l[5]);
        assert!(l[5].contains("142 MB / 380 MB"), "bytes: {:?}", l[5]);
        assert!(l[5].trim_start().starts_with(g.box_v), "rail: {:?}", l[5]);
    }

    #[test]
    fn failure_wraps_error_into_the_reserve() {
        let mut steps = plan_steps(1, true);
        // A long error wraps in the fixed reserve after the steps. The
        // sub-line runs wider than the short label column, so a real git error
        // isn't clipped mid-word.
        steps[1] = steps[1].clone().with_detail(
            "Clone repository (exit 128): Host key verification failed while reading from origin — retry",
        );
        let l = draw(&steps, &[]);
        let detail = l[5..11]
            .iter()
            .map(|line| line.trim().trim_start_matches('│').trim())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(detail.contains("Clone repository"), "{detail:?}");
        assert!(
            detail.contains("Host key verification failed"),
            "{detail:?}"
        );
        assert!(
            detail.contains("retry"),
            "error tail was clipped: {detail:?}"
        );
    }

    #[test]
    fn rows_below_the_cursor_hold_position_as_it_advances() {
        // The sub-line reserve follows the fixed step rows, so a pending step
        // stays in the same place as the cursor advances.
        let find_step_row = |steps: &[LoadStep], label: &str| {
            draw(steps, &[])
                .iter()
                .position(|l| l.contains(label))
                .unwrap()
        };
        assert_eq!(
            find_step_row(&plan_steps(0, false), "shell"),
            find_step_row(&plan_steps(2, false), "shell"),
            "a pending step's row is cursor-independent while the cursor is above it"
        );
        // And the failure state keeps the same geometry as the running state.
        assert_eq!(
            find_step_row(&plan_steps(1, false), "shell"),
            find_step_row(&plan_steps(1, true), "shell"),
        );
    }

    #[test]
    fn context_block_renders_below_the_reserve() {
        let ctx = vec![
            ("env".to_string(), "gpu-sprite".to_string()),
            ("placement".to_string(), "provider:sprites".to_string()),
        ];
        let steps = plan_steps(1, false);
        let l = draw(&steps, &ctx);
        // gauge(1) + steps(4) + reserve(6) + gap(1) = context at row 12.
        assert!(l[12].contains("env"), "{:?}", l[12]);
        assert!(l[12].contains("gpu-sprite"));
        assert!(l[13].contains("placement"));
    }

    #[test]
    fn slow_hint_appears_past_threshold() {
        let mut steps = plan_steps(1, false);
        steps[1].kind = StepKind::Image;
        steps[1].started_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(20));
        let all = draw(&steps, &[]).join("\n");
        assert!(all.contains("network-bound"), "hint after 20s: {all}");
        // Elapsed column shows the running time.
        assert!(all.contains("20s"), "{all}");
    }

    #[test]
    fn slow_resolve_hint_wraps_and_offers_the_escape() {
        // The frozen-"sandbox" case: a Resolve step aged into its escalation
        // tier shows the hint AND its actionable "press Esc to run on host"
        // tail — wrapped across the reserve rows, never clipped mid-message.
        let mut steps = plan_steps(1, false);
        steps[1].kind = StepKind::Resolve;
        steps[1].started_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(60));
        let all = draw(&steps, &[]).join("\n");
        assert!(all.contains("Esc"), "escape affordance shown: {all}");
        assert!(all.contains("host"), "actionable tail not clipped: {all}");
    }

    #[test]
    fn detail_wins_over_hint_and_elapsed_freezes_for_done() {
        let mut steps = plan_steps(1, false);
        steps[1].kind = StepKind::Image;
        steps[1].started_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(20));
        steps[1].detail = Some("layer 3/7".into());
        let all = draw(&steps, &[]).join("\n");
        assert!(all.contains("layer 3/7"));
        assert!(!all.contains("network-bound"), "detail wins");
        // A done step shows its frozen `took`, not a live counter.
        let mut done = plan_steps(9, false);
        done[0].took = Some(std::time::Duration::from_millis(300));
        let all = draw(&done, &[]).join("\n");
        assert!(all.contains("0.3s"), "{all}");
    }

    #[test]
    fn ascii_terminal_renders_the_full_layout() {
        use thegn_core::termcaps::UnicodeLevel;
        crate::caps::test_override::with_unicode(UnicodeLevel::Ascii, || {
            let mut steps = plan_steps(1, false);
            steps[1].progress = Some((10, Some(100)));
            let l = draw(&steps, &[]);
            let all = l.join("\n");
            // The information-loss regression: steps stay visible on ASCII.
            assert!(all.contains("image"), "step labels visible: {all}");
            assert!(l[5].contains('='), "ascii bar fill: {:?}", l[5]);
            assert!(l[5].contains('-'), "ascii bar empty");
            assert!(!all.contains('▓') && !all.contains('│'), "no unicode leaks");
        });
    }

    #[test]
    fn compact_line_shape() {
        let mut steps = plan_steps(1, false);
        steps[1].progress = Some((37, Some(100)));
        let parts = compact_line(&steps, ColorAttribute::Default);
        let text: String = parts.iter().map(|(t, _)| t.as_str()).collect();
        assert!(text.contains("1/4"), "{text}");
        assert!(text.contains("image"));
        assert!(text.contains("37%"));
        // Failed variant says so.
        let parts = compact_line(&plan_steps(1, true), ColorAttribute::Default);
        let text: String = parts.iter().map(|(t, _)| t.as_str()).collect();
        assert!(text.contains("failed"), "{text}");
    }

    #[test]
    fn compact_progress_percent_is_clamped_to_the_estimate() {
        let mut steps = plan_steps(1, false);
        steps[1].progress = Some((137, Some(100)));
        let text: String = compact_line(&steps, ColorAttribute::Default)
            .iter()
            .map(|(part, _)| part.as_str())
            .collect();
        assert!(text.contains("100%"), "{text}");
        assert!(!text.contains("137%"), "{text}");
    }

    #[test]
    fn wrap_and_truncate_are_width_disciplined() {
        assert_eq!(wrap("a b c", 10, 2), vec!["a b c"]);
        let w = wrap("manifest unknown: tag not found in registry", 20, 2);
        assert_eq!(w.len(), 2);
        assert!(w.iter().all(|l| UnicodeWidthStr::width(l.as_str()) <= 20));
        let t = truncate("a-very-long-label-that-overflows", 10);
        assert!(UnicodeWidthStr::width(t.as_str()) <= 10);
        assert!(t.ends_with(crate::caps::active_glyphs().ellipsis));
    }

    #[test]
    fn wrap_ellipsizes_the_last_line_when_text_exceeds_the_line_limit() {
        let wrapped = wrap("one two three four", 7, 2);
        let ellipsis = crate::caps::active_glyphs().ellipsis;
        assert_eq!(wrapped.len(), 2);
        assert_eq!(wrapped[0], "one two");
        assert!(wrapped[1].ends_with(ellipsis), "{wrapped:?}");
        assert!(
            wrapped
                .iter()
                .all(|line| UnicodeWidthStr::width(line.as_str()) <= 7)
        );

        let split_word = wrap("abcdefghij", 4, 1);
        assert_eq!(split_word.len(), 1);
        assert!(split_word[0].ends_with(ellipsis), "{split_word:?}");
        assert!(UnicodeWidthStr::width(split_word[0].as_str()) <= 4);

        let narrow = wrap("a b", 1, 1);
        assert_eq!(narrow, vec![ellipsis.chars().take(1).collect::<String>()]);
        assert!(UnicodeWidthStr::width(narrow[0].as_str()) <= 1);
    }

    #[test]
    fn narrow_error_wrap_keeps_the_recovery_tail() {
        let message = "no Lead listener: daemon was started before [lead] was added; run thegn daemon stop, then reopen thegn";
        let wrapped = wrap(message, 12, usize::MAX);
        assert!(wrapped.len() > 6);
        assert!(
            wrapped
                .iter()
                .all(|line| UnicodeWidthStr::width(line.as_str()) <= 12)
        );
        assert!(wrapped.join(" ").contains("reopen thegn"));
    }
}
