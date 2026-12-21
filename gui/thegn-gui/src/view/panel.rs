//! The right panel: the selected worktree's changes, pull request and CI.

use thegn_gfx::{ListId, Rect, Rgba};

use super::ids;
use crate::app::overlay_data::UNREADABLE_TEXT;
use crate::app::panel_focus::{self, MAX_FILES, MAX_RUNS, PanelItem};
use crate::app::panel_git;
use crate::app::panel_scroll::{self, PanelExtent};
use crate::app::{Focus, PanelState};
use crate::hit::Hit;
use crate::net::{PanelErr, PanelErrKind};
use crate::surfaces::SurfaceHit;
use crate::surfaces::stale;
use crate::ui::hash::InputHasher;
use crate::ui::painter::Painter;
use crate::ui::painter::Sense;
use crate::ui::tokens::{Tone, Type, radius, size, space, z};
use crate::ui::widgets::{ButtonKind, Control};
use crate::ui::zone::{BuildCx, Placement, Tracked, Zone};

/// The panel zone.
pub struct Panel {
    state: Tracked<Option<PanelState>>,
}

impl Default for Panel {
    fn default() -> Self {
        Self {
            state: Tracked::new(),
        }
    }
}

impl Panel {
    fn current(cx: &BuildCx<'_>) -> (Option<String>, Option<PanelState>, Option<String>) {
        let a = cx.app;
        let wt = a.panel_worktree();
        let state = wt.as_ref().and_then(|w| a.panel.get(w)).cloned();
        let branch = wt
            .as_ref()
            .and_then(|w| a.worktrees.iter().find(|x| &x.path == w))
            .map(|w| w.branch.clone());
        (wt, state, branch)
    }
}

/// Where the keyboard items were put, in content space (unscrolled), for the
/// app to keep the focused one on screen (see `app::panel_scroll`).
struct Placed {
    /// Added to a painted `y` to get its content-space `y`.
    shift: f32,
    items: Vec<(PanelItem, f32, f32)>,
}

impl Placed {
    fn note(&mut self, item: PanelItem, r: Rect) {
        self.items.push((item, r.y + self.shift, r.h));
    }
}

/// An item of the panel the keyboard can visit: a hit region over `rect` that
/// carries the item's hit (so a click and the keyboard reach the same item), a
/// name for the accessibility tree, the pointer wash and the focus ring.
fn item_row(
    p: &mut Painter<'_>,
    key: &impl std::hash::Hash,
    item: PanelItem,
    rect: Rect,
    name: &str,
    placed: &mut Placed,
) {
    placed.note(item, rect);
    // Wider than the text it holds, so the ring does not touch it.
    let pad = p.sp(space::XS);
    let rect = Rect::new(rect.x - pad, rect.y, rect.w + 2.0 * pad, rect.h);
    let id = p.id(key);
    let r = p.interactive(
        id,
        rect,
        Hit::Surface(panel_focus::hit_of(item)),
        Sense::CONTROL,
    );
    p.name(id, name);
    p.state_wash(&r, radius::SM);
    if r.focused {
        p.focus_ring(rect, radius::SM);
    }
}

/// A part's failure: a short state, plus (for "unavailable") the detail
/// wrapped on the lines below. Returns the next y.
fn panel_err(p: &mut Painter<'_>, e: &PanelErr, x: f32, y: f32, w: f32, line: f32) -> f32 {
    let roles = p.roles();
    let (ui, small) = (p.style(Type::Body), p.style(Type::Label));
    let color = if e.kind == PanelErrKind::Unavailable {
        roles.warn.fg
    } else {
        roles.text_3
    };
    p.text(e.kind.label(), &ui, x, y, line, color);
    let mut y = y + line;
    if e.kind == PanelErrKind::Unavailable && !e.detail.is_empty() {
        let lh = p.line(Type::Label) + p.sp(space::XXS);
        for l in p.wrap(&e.detail, &small, w, 3) {
            p.text_fit(&l, &small, x, y, lh, w, roles.text_3);
            y += lh;
        }
    }
    y
}

fn tone_for_state(roles: &crate::ui::tokens::Roles, state: &str) -> Tone {
    match state {
        "success" | "completed" | "passed" => roles.success,
        "failure" | "failed" | "cancelled" | "timed_out" => roles.error,
        "in_progress" | "running" | "pending" => roles.warn,
        _ => Tone {
            fg: roles.text_3,
            fill: roles.text_3,
            bg: Rgba::TRANSPARENT,
            line: Rgba::TRANSPARENT,
        },
    }
}

impl Zone for Panel {
    fn list(&self) -> ListId {
        ids::PANEL
    }

    fn name(&self) -> &'static str {
        "panel"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        cx.layout.panel.map(|r| Placement {
            z: z::CHROME,
            clip: Some(r),
            translate: [0.0, 0.0],
        })
    }

    /// Slides in from the right edge when just shown (a uniform, not a rebuild).
    fn motion_offset(&mut self, cx: &BuildCx<'_>) -> [f32; 2] {
        [
            cx.layout
                .panel
                .map_or(0.0, |r| cx.app.motion.panel_offset(r.w)),
            0.0,
        ]
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let (wt, state, branch) = Self::current(cx);
        h.opt_rect(cx.layout.panel)
            .put(&wt)
            .put(&branch)
            .put(&self.state.observe(&state))
            .put(&cx.app.surfaces.git_busy)
            .put(&cx.app.daemon_features.git_index_v1)
            .put(&(cx.app.focus == Focus::Panel))
            .put(&cx.app.panel_focus_hit())
            .put(&cx.app.panel_scroll.offset.get().to_bits());
        // Hover washes on the rows it owns.
        super::ix_hash(
            h,
            cx,
            |x| matches!(x, Hit::Surface(s) if panel_focus::item_of_hit(s).is_some()),
        );
        // The age text itself, so the stale caption rebuilds when it changes.
        h.put(
            &wt.as_deref()
                .and_then(|w| cx.app.panel_stale(w))
                .map(|st| stale::as_of(st.since_ms, cx.app.wall_now_ms())),
        )
        .put(&wt.as_deref().is_some_and(|w| cx.app.git_stale(w).is_some()))
        .put(&wt.as_deref().is_some_and(|w| cx.app.panel_unreadable(w)));
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let Some(r) = cx.layout.panel else { return };
        let (wt, state, branch) = Self::current(cx);
        let roles = p.roles();
        p.fill(r, roles.panel);
        p.vline(r.x, r.y, r.h, roles.border);
        if cx.app.focus == Focus::Panel {
            // The keyboard is here: the panel's edge takes the accent, and
            // while no row holds the ring (nothing to walk yet) the whole
            // panel wears it, so the focus is never invisible.
            p.fill(Rect::new(r.x, r.y, p.px(2.0), r.h), roles.accent);
            if cx.app.panel_focus_hit().is_none() {
                let w = p.tokens().focus_w();
                let ring = Rect::new(
                    r.x + w,
                    r.y + w,
                    (r.w - 2.0 * w).max(0.0),
                    (r.h - 2.0 * w).max(0.0),
                );
                p.rquad(
                    ring,
                    thegn_gfx::Rgba::TRANSPARENT,
                    roles.focus_ring,
                    w,
                    radius::SM,
                );
            }
        }
        let id = p.id("panel");
        p.area(id, r, Hit::Panel);
        p.name(id, "Worktree panel");
        let (ui, small, mono) = (
            p.style(Type::Body),
            p.style(Type::Label),
            p.style(Type::MonoLabel),
        );
        let pad = p.sp(space::LG);
        let x = r.x + pad;
        let w = r.w - 2.0 * pad;
        let line = p.line(Type::Body) + p.sp(space::SM);
        let hh = p.px(size::SECTION_HEADER_H);
        p.section_header("WORKTREE", None, x, r.y, w, hh, roles.text_3);
        let mut y = r.y + hh;
        let Some(wt) = wt else {
            p.empty_state(
                Rect::new(r.x, y, r.w, r.h - hh),
                "No worktree selected",
                &["Pick one in the sidebar"],
                roles.text_2,
            );
            *cx.app.panel_scroll.extent.borrow_mut() = PanelExtent::default();
            cx.app.panel_scroll.offset.set(0.0);
            return;
        };
        // Everything below the header scrolls; the header stays. Rows are
        // drawn whole or not at all inside the viewport (see `Painter::set_cull`).
        let viewport = Rect::new(r.x, r.y + hh, r.w, (r.h - hh).max(0.0));
        let scroll = &cx.app.panel_scroll;
        let mut offset = {
            let ext = scroll.extent.borrow();
            if ext.worktree.as_deref() == Some(wt.as_str()) {
                panel_scroll::clamp(scroll.offset.get(), ext.content_h, ext.viewport_h)
            } else {
                0.0
            }
        };
        scroll.offset.set(offset);
        offset = offset.round();
        let mut placed = Placed {
            shift: offset - viewport.y,
            items: Vec::new(),
        };
        y -= offset;
        p.set_cull(Some(viewport));
        let title = p.bold(Type::Body);
        p.text_fit(
            branch.as_deref().unwrap_or("?"),
            &title,
            x,
            y,
            line,
            w,
            roles.text,
        );
        y += line;
        let mono_h = p.line(Type::MonoLabel) + p.sp(space::XS);
        p.text_fit(&wt, &mono, x, y, mono_h, w, roles.text_3);
        y += mono_h + p.sp(space::MD);
        let panel_stale = cx.app.panel_stale(&wt);
        let git_stale = cx.app.git_stale(&wt).is_some();
        // Stale data is shown, dimmed, and says so: the figures are the last
        // ones known, not a live reading (and pull/push wait for a live one).
        // The daemon's newest body of a section could not be read: say so
        // above what is drawn (the last readable copy, dimmed, if there is one).
        let unreadable = cx.app.panel_unreadable(&wt);
        if unreadable && panel_stale.is_some() {
            let lh = p.line(Type::Label) + p.sp(space::XXS);
            for l in p.wrap(UNREADABLE_TEXT, &small, w, 2) {
                p.text_fit(&l, &small, x, y, lh, w, roles.warn.fg);
                y += lh;
            }
        }
        if let Some(st) = panel_stale {
            let now = cx.app.wall_now_ms();
            let note = if git_stale {
                format!(
                    "{} · Pull and Push off: {}",
                    stale::caption(st.since_ms, now),
                    stale::MUTATION_REASON
                )
            } else {
                stale::caption(st.since_ms, now)
            };
            let lh = p.line(Type::Label) + p.sp(space::XXS);
            for l in p.wrap(&note, &small, w, 3) {
                p.text_fit(&l, &small, x, y, lh, w, roles.warn.fg);
                y += lh;
            }
            y += p.sp(space::XS);
        }
        if panel_stale.is_some() {
            // Everything below is the last known state: drawn dimmer.
            p.set_dim(size::STALE_DIM);
        }

        let section = |p: &mut Painter<'_>, y: &mut f32, name: &str| {
            let roles = p.roles();
            p.hline(x, *y, w, roles.border_soft);
            *y += p.sp(space::SM);
            let hh = p.line(Type::Overline) + p.sp(space::SM);
            p.section_header(name, None, x, *y, w, hh, roles.text_3);
            *y += hh + p.sp(space::XS);
        };
        match state {
            None | Some(PanelState::Loading) if unreadable => {
                for l in p.wrap(UNREADABLE_TEXT, &ui, w, 3) {
                    p.text_fit(&l, &ui, x, y, line, w, roles.warn.fg);
                    y += line;
                }
            }
            None | Some(PanelState::Loading) => {
                p.text("Loading…", &ui, x, y, line, roles.text_3);
            }
            Some(PanelState::Ready(data)) => {
                section(p, &mut y, "CHANGES");
                let action_h = p.line(Type::Label) + p.sp(space::MD);
                let diff_button = Rect::new(x, y, w, action_h);
                let diff_id = p.id("show-diff");
                p.button(
                    Control::new(diff_id, diff_button, Hit::Surface(SurfaceHit::Action(8))),
                    "Open full diff…",
                    ButtonKind::Outline,
                );
                placed.note(PanelItem::Diff, diff_button);
                y += action_h + p.sp(space::XS);
                let sync_w = (w - p.sp(space::SM) * 2.0) / size::SYNC_BUTTONS;
                for (i, label) in ["Fetch", "Pull", "Push"].iter().enumerate() {
                    let rect = Rect::new(
                        x + i as f32 * (sync_w + p.sp(space::SM)),
                        y,
                        sync_w,
                        action_h,
                    );
                    let id = p.id(&("git-sync", i));
                    placed.note(PanelItem::Sync(u8::try_from(i).unwrap_or(0)), rect);
                    let hit = Hit::Surface(SurfaceHit::Action(10 + u8::try_from(i).unwrap_or(0)));
                    p.button(
                        Control::new(id, rect, hit)
                            .enabled(cx.app.surfaces.git_busy.is_none() && !(git_stale && i > 0)),
                        label,
                        ButtonKind::Outline,
                    );
                }
                y += action_h + p.sp(space::XS);
                if let Some(op) = &cx.app.surfaces.git_busy {
                    p.text_fit(
                        &format!("{op} in progress…"),
                        &small,
                        x,
                        y,
                        line,
                        w,
                        roles.warn.fg,
                    );
                    y += line;
                }
                let penv = panel_git::Env {
                    index_v1: cx.app.daemon_features.git_index_v1,
                    reviewed_discard: cx.app.daemon_features.git_discard_v1,
                    stale: git_stale,
                    git_busy: cx.app.surfaces.git_busy.as_deref(),
                };
                match &data.git {
                    Ok(files) if files.is_empty() => {
                        p.text("Clean", &ui, x, y, line, roles.success.fg);
                        y += line;
                    }
                    Ok(files) => {
                        // How many files wait in each column of the status,
                        // and the one button that clears the index.
                        let any_staged = files.iter().any(crate::net::GitFile::is_staged);
                        let unstage_w = p.measure("Unstage all", &small) + p.sp(space::MD) * 2.0;
                        let row = Rect::new(x, y, w, action_h);
                        let counts_w = (w - unstage_w - p.sp(space::SM)).max(0.0);
                        p.text_fit(
                            &panel_git::counts(files),
                            &small,
                            x,
                            y,
                            action_h,
                            if any_staged { counts_w } else { w },
                            roles.text_3,
                        );
                        if any_staged {
                            let button =
                                Rect::new(row.x + row.w - unstage_w, y, unstage_w, action_h);
                            let id = p.id("unstage-all");
                            placed.note(PanelItem::UnstageAll, button);
                            p.button(
                                Control::new(id, button, Hit::Surface(SurfaceHit::Action(14)))
                                    .enabled(panel_git::unstage_all(files, &penv).is_ok()),
                                "Unstage all",
                                ButtonKind::Outline,
                            );
                        }
                        y += action_h + p.sp(space::XS);
                        let max = MAX_FILES;
                        // Two status columns, as git's own short status has them.
                        let code_w = p.measure("MM", &mono) + p.sp(space::SM);
                        let chip = p.px(size::ICON_BUTTON);
                        let chip_gap = p.sp(space::XXS);
                        let chips_fit = w >= p.px(size::PANEL_CHIPS_MIN_W);
                        for (i, f) in files.iter().take(max).enumerate() {
                            let ops = panel_git::file_ops(f, &penv);
                            let chips: Vec<(&str, bool, &Result<(), String>)> = [
                                f.is_unstaged().then_some(("+", false, &ops.stage)),
                                f.is_staged().then_some(("−", true, &ops.unstage)),
                            ]
                            .into_iter()
                            .flatten()
                            .filter(|_| chips_fit)
                            .collect();
                            let chips_w = chips.len() as f32 * (chip + chip_gap);
                            item_row(
                                p,
                                &("panel-file", i),
                                PanelItem::File(i as u16),
                                Rect::new(x, y, w - chips_w, line),
                                &format!("{}, {}", f.path, panel_git::status_words(&f.code)),
                                &mut placed,
                            );
                            let mut cs = f.code.chars();
                            let (staged, unstaged) =
                                (cs.next().unwrap_or(' '), cs.next().unwrap_or(' '));
                            let tone_of = |c: char, staged_col: bool| match c {
                                ' ' => roles.text_off,
                                _ if staged_col => roles.success.fg,
                                'D' => roles.error.fg,
                                '?' => roles.info.fg,
                                _ => roles.warn.fg,
                            };
                            let glyph = |c: char| {
                                if c == ' ' {
                                    "·".to_owned()
                                } else {
                                    c.to_string()
                                }
                            };
                            let cw = p.measure("M", &mono);
                            p.text(&glyph(staged), &mono, x, y, line, tone_of(staged, true));
                            p.text(
                                &glyph(unstaged),
                                &mono,
                                x + cw,
                                y,
                                line,
                                tone_of(unstaged, false),
                            );
                            p.text_fit(
                                &f.path,
                                &small,
                                x + code_w,
                                y,
                                line,
                                (w - code_w - chips_w).max(0.0),
                                roles.text_2,
                            );
                            let mut cx_ = x + w - chips_w;
                            for (label, unstage, verdict) in chips {
                                let rect = Rect::new(cx_, y + (line - chip) / 2.0, chip, chip);
                                let hit = if unstage {
                                    SurfaceHit::PanelUnstage(i as u16)
                                } else {
                                    SurfaceHit::PanelStage(i as u16)
                                };
                                let id = p.id(&("panel-chip", i, unstage));
                                let sense = Sense {
                                    enabled: verdict.is_ok(),
                                    ..Sense::CONTROL
                                };
                                let r = p.interactive(id, rect, Hit::Surface(hit), sense);
                                p.name(
                                    id,
                                    &format!(
                                        "{} {}",
                                        if unstage { "Unstage" } else { "Stage" },
                                        f.path
                                    ),
                                );
                                p.rquad(rect, roles.panel, roles.border, p.hair(), radius::SM);
                                p.state_wash(&r, radius::SM);
                                let color = if verdict.is_ok() {
                                    p.content_color(&r, roles.text_2)
                                } else {
                                    roles.text_off
                                };
                                p.text_center(label, &mono, rect.x, rect.w, rect.y, rect.h, color);
                                cx_ += chip + chip_gap;
                            }
                            y += line;
                        }
                        if files.len() > max {
                            p.text(
                                &format!("+{} more", files.len() - max),
                                &small,
                                x,
                                y,
                                line,
                                roles.text_3,
                            );
                            y += line;
                        }
                    }
                    Err(e) => y = panel_err(p, e, x, y, w, line),
                }
                y += p.sp(space::SM);
                section(p, &mut y, "PULL REQUEST");
                match &data.pr {
                    Ok(Some(pr)) => {
                        let (word, tone) = match pr.state.as_str() {
                            "MERGED" => ("merged", roles.purple),
                            "CLOSED" => ("closed", roles.error),
                            _ if pr.draft => ("draft", tone_for_state(roles, "")),
                            _ => ("open", roles.success),
                        };
                        item_row(
                            p,
                            &"panel-pr",
                            PanelItem::Pr,
                            Rect::new(x, y, w, 2.0 * line),
                            &format!("Pull request #{}, {}, {word}", pr.number, pr.title),
                            &mut placed,
                        );
                        let b = p.badge(word, &small, x, y, line, tone);
                        p.text(
                            &format!("#{}", pr.number),
                            &ui,
                            b.x + b.w + p.sp(space::SM),
                            y,
                            line,
                            roles.text_2,
                        );
                        y += line;
                        p.text_fit(&pr.title, &ui, x, y, line, w, roles.text);
                        y += line;
                    }
                    Ok(None) => {
                        p.text("No pull request", &ui, x, y, line, roles.text_3);
                        y += line;
                    }
                    Err(e) => y = panel_err(p, e, x, y, w, line),
                }
                y += p.sp(space::SM);
                section(p, &mut y, "CI");
                match &data.ci {
                    Ok(runs) if runs.is_empty() => {
                        p.text("No runs", &ui, x, y, line, roles.text_3);
                        y += line;
                    }
                    Ok(runs) => {
                        for (i, run) in runs.iter().take(MAX_RUNS).enumerate() {
                            item_row(
                                p,
                                &("panel-run", i),
                                PanelItem::Run(i as u16),
                                Rect::new(x, y, w, line),
                                &format!("{}, {}", run.name, run.state),
                                &mut placed,
                            );
                            let tone = tone_for_state(roles, &run.state);
                            let d = p.px(size::DOT);
                            p.dot(x + d / 2.0, y + line / 2.0, d, tone.fill);
                            let state_w = p.text_right(&run.state, &small, x + w, y, line, tone.fg);
                            let tx = x + d + p.sp(space::SM);
                            p.text_fit(
                                &run.name,
                                &ui,
                                tx,
                                y,
                                line,
                                x + w - state_w - p.sp(space::SM) - tx,
                                roles.text_2,
                            );
                            y += line;
                        }
                    }
                    Err(e) => {
                        y = panel_err(p, e, x, y, w, line);
                    }
                }
            }
        }
        // The ledger of this frame, for the key handler and the scrollbar.
        p.set_cull(None);
        let content_h = (y + offset - viewport.y + p.sp(space::LG)).max(0.0);
        let next = panel_scroll::clamp(offset, content_h, viewport.h);
        scroll.offset.set(next);
        *scroll.extent.borrow_mut() = PanelExtent {
            worktree: Some(wt.clone()),
            content_h,
            viewport_h: viewport.h,
            items: placed.items,
        };
        p.scrollbar(viewport, content_h, offset, true);
    }
}
