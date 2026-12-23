//! The chrome surfaces' boxes: help, settings, the key-binding viewer and the
//! notification inbox. One modal zone: it holds every region of the open box
//! (the modal layer consults only its own zone, so the page, the list and the
//! controls all live here), over the shared scrim.
//!
//! Geometry comes from `surfaces::geom` (also what the keys and the wheel are
//! computed against), state from the overlay models, colours and sizes from
//! tokens. The help page is laid out here (it needs a text system) and what is
//! measured is written back to the model for scrolling to clamp against.

use thegn_gfx::{ListId, Rect, TextStyle};

use super::{ids, ix_hash};
use crate::app::App;
use crate::hit::Hit;
use crate::layout::inset;
use crate::surfaces::geom::{self, Geom};
use crate::surfaces::help::{self, HelpState, Measured};
use crate::surfaces::inbox::{self, InboxState};
use crate::surfaces::keymap_view::KeymapState;
use crate::surfaces::markdown::{self, Backing, Face, Laid, Look, Measure};
use crate::surfaces::settings::{self, Control as SettingControl, SettingsState, Tab, ThemeEntry};
use crate::surfaces::toast::Level;
use crate::surfaces::{Overlay, SurfaceHit};
use crate::theme::alpha;
use crate::ui::hash::InputHasher;
use crate::ui::painter::{Painter, Sense};
use crate::ui::text_input::TextInput;
use crate::ui::tokens::{Elevation, Tone, Type, opacity, radius, size, space, z};
use crate::ui::widgets::{ButtonKind, Control, Icon};
use crate::ui::zone::{BuildCx, Placement, Zone};

fn owns(h: Hit) -> bool {
    matches!(h, Hit::Surface(_))
}

fn idx(i: usize) -> u16 {
    u16::try_from(i).unwrap_or(u16::MAX)
}

/// The overlay box zone.
#[derive(Default)]
pub struct SurfaceBox {
    /// The help page's layout, kept while its page and width do not change.
    laid: Option<((usize, u32, u32), Laid)>,
}

impl Zone for SurfaceBox {
    fn list(&self) -> ListId {
        ids::SURFACE
    }

    fn name(&self) -> &'static str {
        "surface"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        cx.app.overlay().is_some().then_some(Placement {
            z: z::MODAL,
            clip: None,
            translate: [0.0, 0.0],
        })
    }

    fn opacity(&mut self, cx: &BuildCx<'_>) -> f32 {
        cx.app.motion.palette_opacity()
    }

    fn motion_offset(&mut self, cx: &BuildCx<'_>) -> [f32; 2] {
        [0.0, cx.app.motion.palette_offset(cx.layout.scale)]
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let a = cx.app;
        let Some(o) = a.overlay() else { return };
        h.rect(cx.layout.window).put(&a.scale.to_bits());
        o.hash_into(h);
        match o {
            Overlay::Settings(_) => {
                let v = a.prefs_values();
                h.put(&v.theme)
                    .f32(v.font_px)
                    .put(&format!("{:?}", v.latency))
                    .put(&(
                        v.reduced_motion,
                        v.cursor_blink,
                        v.copy_on_select,
                        v.osc52_write,
                        v.app_first,
                        v.option_as_meta,
                    ));
            }
            Overlay::Inbox(_) => {
                let i = &a.surfaces.inbox;
                h.put(&i.len())
                    .put(&i.unread())
                    .put(&i.busy())
                    .put(&a.notification_reason());
                for entry in i.newest_first() {
                    h.put(&entry.id)
                        .put(&entry.text)
                        .put(&entry.count)
                        .put(&entry.read)
                        .put(&entry.remote)
                        .put(&entry.url)
                        .put(&entry.worktree);
                }
            }
            Overlay::Diff(s) => {
                s.hash_into(h);
                h.put(&a.surfaces.git_busy)
                    .put(&a.daemon_features.git_index_v1)
                    .put(&(s.focus as u8))
                    .put(&s.message.caret())
                    .put(&s.message.selection())
                    .put(&a.staged_for(&s.worktree))
                    // The age text itself, so the caption rebuilds when it changes.
                    .put(
                        &a.git_stale(&s.worktree)
                            .map(|st| crate::surfaces::stale::as_of(st.since_ms, a.wall_now_ms())),
                    );
            }
            Overlay::PullRequest(s) => {
                s.hash_into(h);
                // The age text itself, so the caption rebuilds when it changes.
                h.put(
                    &a.review_stale(&s.worktree)
                        .map(|st| crate::surfaces::stale::as_of(st.since_ms, a.wall_now_ms())),
                )
                .put(&(a.wall_now_ms() / 60_000));
            }
            Overlay::Checks(s) => {
                s.hash_into(h);
                h.put(&a.daemon_features.ci_control_v1);
            }
            Overlay::Queues(s) => s.hash_into(h),
            Overlay::Bindings(s) => {
                s.hash_into(h);
                // The verification staleness flag flips with the injected wall
                // clock, so the minute is part of the identity.
                h.put(&(a.wall_now_ms() / 60_000));
            }
            Overlay::Search(s) => {
                s.hash_into(h);
                h.put(&a.daemon_features.search_v1)
                    .put(&a.worktrees_stale());
            }
            Overlay::Launch(s) => {
                s.hash_into(h);
                h.put(&a.launch_v1).put(&a.worktrees_stale());
            }
            Overlay::Calendar(s) => {
                h.put(&(a.wall_now_ms() / 60_000));
                h.put(&s.year)
                    .put(&s.month)
                    .put(&s.selected_day)
                    .put(&s.available)
                    .put(&s.refusal);
                h.put(&format!("{:?}", a.calendar_view(s.year, s.month)))
                    .put(&a.calendar_stale(s.year, s.month));
            }
            Overlay::Usage(_) => {
                // The refusal is read now, not when the overlay opened: a topic
                // the daemon refuses while it is open must not keep showing the
                // last data as if it were live.
                let refusal = a.topic_refusal("usage");
                let data = a.usage_snapshot();
                // Resets are shown as a countdown: a new minute is a new frame.
                h.put(&(a.wall_now_ms() / 60_000))
                    .put(&refusal)
                    .put(&format!("{:?}", data))
                    .put(&crate::surfaces::usage::status(
                        data.stale,
                        data.stale_since_ms,
                        a.wall_now_ms(),
                        refusal.as_deref(),
                    ));
            }
            Overlay::Monitor(_) => {
                let refusal = a.topic_refusal("metrics");
                let data = a.metrics_snapshot();
                h.put(&(a.wall_now_ms() / 60_000))
                    .put(&refusal)
                    .put(&format!("{:?}", data))
                    .put(&crate::surfaces::monitor::status(
                        data.stale,
                        data.stale_since_ms,
                        a.wall_now_ms(),
                        refusal.as_deref(),
                    ))
                    .put(&cx.facts.presented)
                    .put(&cx.facts.skipped)
                    .f32(cx.facts.cpu_p50_ms as f32)
                    .f32(cx.facts.cpu_p99_ms as f32)
                    .put(&cx.facts.cpu_samples)
                    .put(&cx.facts.backend)
                    .put(&cx.facts.last_draws)
                    .put(&cx.facts.last_bytes);
            }
            Overlay::Pipeline(_) => {
                h.put(&a.daemon_features.pipeline_v1)
                    .put(&a.topic_refusal("pipeline"))
                    .put(&a.topic_unreadable("pipeline"))
                    .put(&format!("{:?}", a.pipeline_snapshot()))
                    .put(&(a.wall_now_ms() / 1_000));
            }
            Overlay::Shares(_) => {
                h.put(&a.daemon_features.shares_v1)
                    .put(&a.topic_refusal("shares"))
                    .put(&a.topic_unreadable("shares"))
                    .put(&format!("{:?}", a.shares_snapshot()))
                    .put(&(a.wall_now_ms() / 60_000));
            }
            Overlay::Help(_)
            | Overlay::Keymap(_)
            | Overlay::ThemeBuilder(_)
            | Overlay::SetupWizard(_)
            | Overlay::Media(_)
            | Overlay::Replay(_)
            | Overlay::Gallery(_) => {}
        }
        ix_hash(h, cx, owns);
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let a = cx.app;
        let (Some(o), Some(g)) = (a.overlay(), a.surface_geom()) else {
            return;
        };
        match o {
            Overlay::Help(s) => self.help(p, &g, s),
            Overlay::Settings(s) => settings_box(p, &g, s, &a.prefs_values()),
            Overlay::Keymap(s) => keymap_box(p, &g, s),
            Overlay::Inbox(s) => inbox_box(p, &g, s, a),
            Overlay::Diff(s) => {
                let ctx = super::diff::DiffCtx {
                    git_busy: a.surfaces.git_busy.as_deref(),
                    stale: a.git_stale(&s.worktree),
                    now_ms: a.wall_now_ms(),
                    staged: a.staged_for(&s.worktree),
                    git_index_v1: a.daemon_features.git_index_v1,
                    git_discard_v1: a.daemon_features.git_discard_v1,
                };
                super::diff::paint(p, &g, s, &ctx)
            }
            Overlay::PullRequest(s) => super::pr::paint(
                p,
                &g,
                s,
                &super::pr::PrCtx {
                    stale: a.review_stale(&s.worktree),
                    now_ms: a.wall_now_ms(),
                },
            ),
            Overlay::Checks(s) => super::checks::paint(p, &g, s, a.daemon_features.ci_control_v1),
            Overlay::Queues(s) => super::queues::paint(p, &g, s),
            Overlay::Bindings(s) => super::bindings::paint(p, &g, s, a.wall_now_ms()),
            Overlay::Search(s) => {
                super::search_global::paint(p, &g, s, a.daemon_features.search_v1)
            }
            Overlay::Launch(s) => launch_box(p, &g, s, a.launch_v1, a.worktrees_stale()),
            Overlay::Usage(st) => {
                let refusal = a.topic_refusal("usage");
                let data = a.usage_snapshot();
                let status = crate::surfaces::usage::status(
                    data.stale,
                    data.stale_since_ms,
                    a.wall_now_ms(),
                    refusal.as_deref(),
                );
                super::usage::paint(
                    p,
                    &g,
                    &super::usage::UsageView {
                        facts: if refusal.is_some() {
                            None
                        } else {
                            data.data.as_ref()
                        },
                        status: &status,
                        refused: refusal.is_some(),
                        stale: data.stale == Some(true),
                        fresh: crate::surfaces::readout::freshness(data.stale, refusal.is_some()),
                        scroll: st.scroll,
                        now_ms: a.wall_now_ms(),
                    },
                );
            }
            Overlay::Monitor(st) => {
                let refusal = a.topic_refusal("metrics");
                let data = a.metrics_snapshot();
                let status = crate::surfaces::monitor::status(
                    data.stale,
                    data.stale_since_ms,
                    a.wall_now_ms(),
                    refusal.as_deref(),
                );
                super::monitor::paint(
                    p,
                    &g,
                    &super::monitor::MonitorView {
                        facts: if refusal.is_some() {
                            None
                        } else {
                            data.data.as_ref()
                        },
                        status: &status,
                        refused: refusal.is_some(),
                        stale: data.stale == Some(true),
                        stale_since_ms: data.stale_since_ms,
                        fresh: crate::surfaces::readout::freshness(data.stale, refusal.is_some()),
                        scroll: st.scroll,
                        now_ms: a.wall_now_ms(),
                        client: cx.facts,
                    },
                );
            }
            Overlay::Calendar(st) => super::calendar::paint(p, &g, st, a),
            Overlay::Pipeline(st) => super::pipeline::paint(p, &g, a, st),
            Overlay::Shares(st) => super::shares::paint(p, &g, a, st),
            Overlay::ThemeBuilder(b) => super::theme_builder::paint(p, &g, b, a),
            Overlay::SetupWizard(s) => setup_box(p, &g, s),
            Overlay::Media(s) => super::media::paint(p, &g, s),
            Overlay::Replay(s) => super::replay::paint(p, &g, s),
            Overlay::Gallery(s) => super::app_view::gallery::paint(p, &g, s),
        }
    }
}

// ---- shared pieces ---------------------------------------------------------------

/// The box, its title band with the close button, and the hint footer.
pub(super) fn frame(p: &mut Painter<'_>, g: &Geom, title: &str, crumb: Option<&str>, hint: &str) {
    let roles = p.roles();
    let hair = p.hair();
    p.shadow(g.panel, radius::LG, Elevation::E3);
    p.rquad(g.panel, roles.overlay, roles.border, hair, radius::LG);
    let bid = p.id("box");
    p.area(bid, g.panel, Hit::Surface(SurfaceHit::Panel));
    let pad = p.sp(space::LG);
    let (head, body, label) = (
        p.bold(Type::Title),
        p.style(Type::Body),
        p.style(Type::Label),
    );
    // The header's right side: the close button and any actions. The title
    // and its crumb live to their left and never run under them.
    let right = g.actions.iter().map(|a| a.x).fold(g.close.x, f32::min) - p.sp(space::SM);
    let mut x = g.header.x + pad;
    x += p.text_fit(
        title,
        &head,
        x,
        g.header.y,
        g.header.h,
        (right - x).max(0.0),
        roles.text,
    );
    if let Some(c) = crumb {
        x += p.sp(space::SM);
        // The crumb is context: elided to the room there is, but not drawn as
        // a stub (less than a few characters) that reads as noise.
        let text = format!("\u{203a} {c}");
        let stub = p
            .measure("\u{203a} abcdefgh", &body)
            .min(p.measure(&text, &body));
        if x + stub <= right {
            p.text_fit(
                &text,
                &body,
                x,
                g.header.y,
                g.header.h,
                (right - x).max(0.0),
                roles.text_3,
            );
        }
    }
    p.hline(
        g.header.x,
        g.header.y + g.header.h - hair,
        g.header.w,
        roles.border,
    );
    let cid = p.id("close");
    p.name(cid, "Close overlay");
    p.icon_button(
        Control::new(cid, g.close, Hit::Surface(SurfaceHit::Close)),
        Icon::Close,
        roles.text_2,
    );
    p.hline(g.footer.x, g.footer.y, g.footer.w, roles.border);
    p.text_fit(
        hint,
        &label,
        g.footer.x + pad,
        g.footer.y,
        g.footer.h,
        (g.footer.w - 2.0 * pad).max(0.0),
        roles.text_3,
    );
}

fn setup_box(p: &mut Painter<'_>, g: &Geom, state: &crate::surfaces::setup::SetupState) {
    let step = state.step();
    let index = state.current + 1;
    frame(
        p,
        g,
        "Setup wizard",
        Some(&format!("step {index} of 8")),
        "Enter activates the focused control · S skips this step · Esc cancels and keeps your place",
    );
    let roles = p.roles();
    let pad = p.sp(space::LG);
    let title = p.bold(Type::Title);
    let body = p.style(Type::Body);
    let label = p.style(Type::Label);
    let x = g.body.x;
    let w = g.body.w;
    let mut y = g.body.y + pad;
    let line = p.line(Type::Title);
    p.text_fit(step.title(), &title, x, y, line, w, roles.text);
    y += line + p.sp(space::MD);
    let h = p.px(size::CONTROL_H);
    let gap = p.sp(space::SM);
    let bottom = g.body.y + g.body.h - h;
    let appearance = step == crate::surfaces::setup::Step::Appearance;
    let content_bottom = bottom - if appearance { h + gap } else { 0.0 };
    let progress_h = p.line(Type::Label);
    let body_bottom = content_bottom - progress_h - p.sp(space::LG);
    for text in p.wrap(step.body(), &body, w, 8) {
        if y + p.line(Type::Body) > body_bottom {
            break;
        }
        p.text_fit(&text, &body, x, y, p.line(Type::Body), w, roles.text_2);
        y += p.line(Type::Body) + p.sp(space::SM);
    }
    let progress = format!(
        "Step {} of 8; checkpoint is kept if you cancel.",
        state.current + 1
    );
    let progress_y = (body_bottom + p.sp(space::SM)).max(y);
    if progress_y + progress_h <= content_bottom {
        p.text_fit(
            &progress,
            &label,
            x,
            progress_y,
            progress_h,
            w,
            roles.text_3,
        );
    }

    let next_label = if step == crate::surfaces::setup::Step::Tour {
        "Finish"
    } else {
        "Continue"
    };
    let buttons = [("Back", 10), (next_label, 11), ("Cancel", 12)];
    let button_w = ((w - 2.0 * gap) / buttons.len() as f32).max(0.0);
    for (i, (text, code)) in buttons.into_iter().enumerate() {
        let r = Rect::new(x + i as f32 * (button_w + gap), bottom, button_w, h);
        let id = p.id(&("setup-button", code));
        let control = Control::new(id, r, Hit::Surface(SurfaceHit::Action(code)));
        let control = if code == 10 && state.current == 0 {
            Control {
                sense: Sense {
                    enabled: false,
                    focusable: false,
                },
                ..control
            }
        } else {
            control
        };
        p.button(
            control,
            text,
            if code == 11 {
                ButtonKind::Filled
            } else {
                ButtonKind::Outline
            },
        );
    }
    if appearance {
        let r = Rect::new(x, bottom - h - gap, w, h);
        let id = p.id("setup-appearance");
        p.button(
            Control::new(id, r, Hit::Surface(SurfaceHit::Action(13))),
            "Open appearance settings",
            ButtonKind::Outline,
        );
    }
}

/// The search or filter field.
pub(super) fn field(p: &mut Painter<'_>, g: &Geom, input: &TextInput, placeholder: &str) {
    if g.search.is_empty() {
        return;
    }
    let roles = p.roles();
    let hair = p.hair();
    let r = inset(g.search, 0.0, p.sp(space::XS), 0.0, p.sp(space::XS));
    p.rquad(r, roles.base, roles.accent, hair, radius::MD);
    let id = p.id("search");
    p.area(id, r, Hit::Surface(SurfaceHit::Search));
    let pad = p.sp(space::MD);
    p.text_input(inset(r, pad, 0.0, pad, 0.0), input, placeholder, true);
}

// ---- help ---------------------------------------------------------------------------

/// A [`Measure`] over the painter's text system.
pub(super) struct PainterMeasure<'a, 'b> {
    pub(super) p: &'a mut Painter<'b>,
}

pub(super) fn face_type(f: Face) -> (Type, bool) {
    match f {
        Face::Body => (Type::Body, false),
        Face::Bold => (Type::Body, true),
        Face::Heading(1) => (Type::Heading, true),
        Face::Heading(2) => (Type::Title, true),
        Face::Heading(_) => (Type::Body, true),
        Face::Mono => (Type::Mono, false),
    }
}

impl PainterMeasure<'_, '_> {
    fn style(&self, f: Face) -> TextStyle {
        let (t, bold) = face_type(f);
        if bold {
            self.p.bold(t)
        } else {
            self.p.style(t)
        }
    }
}

impl Measure for PainterMeasure<'_, '_> {
    fn width(&mut self, text: &str, face: Face) -> f32 {
        let st = self.style(face);
        self.p.measure(text, &st)
    }

    fn line_height(&mut self, face: Face) -> f32 {
        self.p.line(face_type(face).0)
    }
}

impl SurfaceBox {
    fn help(&mut self, p: &mut Painter<'_>, g: &Geom, h: &HelpState) {
        let roles = p.roles();
        let crumb = h.cat.get(h.page).map(|c| {
            if h.loading {
                format!("{} · loading the other pages…", c.title)
            } else {
                c.title.clone()
            }
        });
        frame(
            p,
            g,
            "Help",
            crumb.as_deref(),
            "Type to search \u{b7} \u{2191}\u{2193} select \u{b7} Enter open \u{b7} Tab page \u{b7} Alt+\u{2190}/\u{2192} back, forward \u{b7} Esc close",
        );
        field(p, g, &h.input, "Search the help\u{2026}");
        self.help_list(p, g, h);
        // The page.
        let vp = geom::page_view(g.body, p.px(1.0));
        let pid = p.id("page");
        p.area(pid, g.body, Hit::Surface(SurfaceHit::Page));
        if let Some(c) = h.cat.get(h.page) {
            p.name(pid, &c.title);
        }
        let gutter = p.sp(space::LG);
        let width = (vp.w - gutter).max(1.0);
        let key = (
            std::sync::Arc::as_ptr(&h.blocks) as usize,
            width.to_bits(),
            p.px(1.0).to_bits(),
        );
        if self.laid.as_ref().is_none_or(|(k, _)| *k != key) {
            let laid = markdown::layout(&h.blocks, width, &mut PainterMeasure { p: &mut *p });
            self.laid = Some((key, laid));
        }
        let Some((_, laid)) = self.laid.as_ref() else {
            return;
        };
        let needle = h.query().trim().to_lowercase();
        let scroll = h.scroll;
        let mut link_ys: Vec<Option<(f32, markdown::Target)>> = vec![None; laid.links.len()];
        let mut match_ys = Vec::new();
        for (li, line) in laid.lines.iter().enumerate() {
            let y = vp.y + line.y - scroll;
            for r in &line.runs {
                if let Some(k) = r.link
                    && let Some(slot) = link_ys.get_mut(k)
                    && slot.is_none()
                {
                    *slot = laid.links.get(k).map(|l| (line.y, l.target.clone()));
                }
            }
            let matched = !needle.is_empty() && line.plain.to_lowercase().contains(&needle);
            if matched {
                match_ys.push(line.y);
            }
            // A line half out of the viewport is not drawn (and not clickable).
            if y < vp.y || y + line.h > vp.y + vp.h {
                continue;
            }
            let row = Rect::new(vp.x, y, width, line.h);
            match line.backing {
                Backing::Code => p.fill(row, roles.raised),
                Backing::Quote => p.fill(
                    Rect::new(vp.x, y, p.px(size::ACCENT_BAR), line.h),
                    roles.accent,
                ),
                Backing::None => {}
            }
            if matched {
                p.fill(row, alpha(roles.warn.fill, opacity::TINT));
            }
            if line.rule {
                p.hline(vp.x, y + line.h / 2.0, width, roles.border);
            }
            for (ri, r) in line.runs.iter().enumerate() {
                self.run(p, h, (li, ri), r, vp.x, y, line.h);
            }
        }
        let content = laid.height + p.sp(space::LG);
        let track = Rect::new(vp.x, vp.y, vp.w, vp.h);
        p.scrollbar(track, content, scroll, true);
        h.metrics.set(Measured {
            page: h.page,
            content_h: content,
            viewport_h: vp.h,
            links: link_ys.into_iter().flatten().collect(),
            match_ys,
        });
    }

    fn help_list(&self, p: &mut Painter<'_>, g: &Geom, h: &HelpState) {
        let roles = p.roles();
        let row_h = p.px(geom::LIST_ROW_H);
        let (body, label) = (p.style(Type::Body), p.style(Type::Label));
        if h.list_len() == 0 {
            p.text(
                "No pages match",
                &body,
                g.list.x + p.sp(space::MD),
                g.list.y,
                row_h,
                roles.text_3,
            );
            return;
        }
        for (k, r) in geom::rows(g.list, row_h, h.top, h.list_len())
            .iter()
            .enumerate()
        {
            let i = h.top + k;
            let selected = i == h.sel;
            let id = p.id(&("row", i));
            p.list_row(
                Control::new(id, *r, Hit::Surface(SurfaceHit::Row(idx(i)))).selected(selected),
                *r,
                h.focus == help::Focus::List,
                false,
            );
            let pad = p.sp(space::MD);
            match &h.results {
                None => {
                    let Some(c) = h.cat.get(i) else { break };
                    p.name(id, &c.title);
                    let indent = f32::from(c.depth) * p.sp(space::LG);
                    let here = i == h.page;
                    let color = if selected || here {
                        roles.text
                    } else {
                        roles.text_2
                    };
                    if here {
                        let bar = Rect::new(
                            r.x,
                            r.y + p.sp(space::SM),
                            p.px(size::ACCENT_BAR),
                            r.h - 2.0 * p.sp(space::SM),
                        );
                        p.rounded(bar, roles.accent, radius::XS);
                    }
                    p.text_fit(
                        &c.title,
                        &body,
                        r.x + pad + indent,
                        r.y,
                        r.h,
                        (r.w - 2.0 * pad - indent).max(0.0),
                        color,
                    );
                }
                Some(res) => {
                    let Some(f) = res.get(i) else { break };
                    p.name(id, &f.title);
                    let color = if selected { roles.text } else { roles.text_2 };
                    let w = p.text_fit(
                        &f.title,
                        &body,
                        r.x + pad,
                        r.y,
                        r.h,
                        (r.w - 2.0 * pad).max(0.0),
                        color,
                    );
                    if let Some(e) = &f.excerpt {
                        let x = r.x + pad + w + p.sp(space::SM);
                        p.text_fit(
                            e,
                            &label,
                            x,
                            r.y,
                            r.h,
                            (r.x + r.w - pad - x).max(0.0),
                            roles.text_3,
                        );
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        p: &mut Painter<'_>,
        h: &HelpState,
        at: (usize, usize),
        r: &markdown::Run,
        x0: f32,
        y: f32,
        line_h: f32,
    ) {
        let roles = p.roles();
        let x = x0 + r.x;
        let (face, color) = match r.look {
            Look::Plain => (Face::Body, roles.text),
            Look::Strong => (Face::Bold, roles.text),
            Look::Emphasis | Look::Quote => (Face::Body, roles.text_2),
            Look::Code => (Face::Mono, roles.accent_text),
            Look::Link => (Face::Body, roles.accent_text),
            Look::Heading(l) => (Face::Heading(l), roles.text),
            Look::Block => (Face::Mono, roles.text),
            Look::TableHead => (Face::Bold, roles.text_2),
            Look::Marker => (Face::Body, roles.text_3),
        };
        let (t, bold) = face_type(face);
        let style = if bold { p.bold(t) } else { p.style(t) };
        if r.look == Look::Code {
            let pill = Rect::new(
                x - p.sp(space::XXS),
                y,
                r.w + 2.0 * p.sp(space::XXS),
                line_h,
            );
            p.rounded(pill, roles.raised, radius::XS);
        }
        if let Some(k) = r.link {
            let rect = Rect::new(x, y, r.w, line_h);
            let hit = Hit::Surface(SurfaceHit::Link(idx(k)));
            let id = p.id(&("link", at.0, at.1));
            let resp = p.interactive(id, rect, hit, Sense::AREA);
            p.name(id, &r.text);
            let selected = h.link == Some(k);
            if selected || resp.hovered {
                p.rounded(rect, alpha(roles.accent, opacity::TINT), radius::XS);
            }
            if selected {
                p.outline(rect, roles.accent, radius::XS);
            }
            let w = p.text(&r.text, &style, x, y, line_h, color);
            let hair = p.hair();
            p.fill(
                Rect::new(x, y + line_h - p.sp(space::XXS) - hair, w, hair),
                color,
            );
            return;
        }
        p.text(&r.text, &style, x, y, line_h, color);
    }
}

// ---- settings -------------------------------------------------------------------------

fn settings_box(p: &mut Painter<'_>, g: &Geom, s: &SettingsState, v: &settings::Values) {
    let roles = p.roles();
    frame(
        p,
        g,
        "Settings",
        None,
        "Tab next page \u{b7} \u{2191}\u{2193} select \u{b7} \u{2190}\u{2192} change \u{b7} Enter keep \u{b7} Esc back",
    );
    let label = p.style(Type::Label);
    for (i, (t, r)) in Tab::ALL.iter().zip(&g.tabs).enumerate() {
        let id = p.id(&("tab", i));
        let resp = p.interactive(
            id,
            *r,
            Hit::Surface(SurfaceHit::Tab(idx(i))),
            Sense::CONTROL,
        );
        p.name(id, t.label());
        p.state_wash(&resp, radius::SM);
        let active = *t == s.tab;
        let color = if active {
            roles.text
        } else {
            p.content_color(&resp, roles.text_2)
        };
        p.text_center(t.label(), &label, r.x, r.w, r.y, r.h, color);
        if active {
            let bar = p.px(size::ACCENT_BAR);
            p.fill(Rect::new(r.x, r.y + r.h - bar, r.w, bar), roles.accent);
        }
        if resp.focused {
            p.focus_ring(*r, radius::SM);
        }
    }
    p.hline(g.body.x, g.body.y, g.body.w, roles.border);
    if s.tab == Tab::Theme {
        theme_tab(p, g, s);
    } else {
        value_rows(p, g, s, v);
    }
}

fn theme_tab(p: &mut Painter<'_>, g: &Geom, s: &SettingsState) {
    let roles = p.roles();
    let scale = p.px(1.0);
    let (list, preview) = geom::theme_areas(g.body, scale);
    let row_h = p.px(geom::THEME_ROW_H);
    let body = p.style(Type::Body);
    let bold = p.bold(Type::Body);
    let rows = geom::rows(list, row_h, s.theme_top, s.themes.len());
    for (k, r) in rows.iter().enumerate() {
        let i = s.theme_top + k;
        let Some(e) = s.themes.get(i) else { break };
        let selected = i == s.theme_sel;
        let id = p.id(&("theme", i));
        p.name(id, &e.name);
        p.list_row(
            Control::new(id, *r, Hit::Surface(SurfaceHit::Row(idx(i)))).selected(selected),
            *r,
            selected,
            false,
        );
        let pad = p.sp(space::MD);
        // Three squares: background, panel, accent.
        let side = p.px(size::ICON_BUTTON) / 2.0 + p.px(space::XS);
        let mut x = r.x + pad;
        let y = r.y + (r.h - side) / 2.0;
        for c in [e.swatch.bg, e.swatch.panel, e.swatch.accent] {
            p.rquad(
                Rect::new(x.round(), y.round(), side, side),
                c,
                roles.border,
                p.hair(),
                radius::XS,
            );
            x += side + p.sp(space::XXS);
        }
        x += p.sp(space::SM);
        let current = e.name == s.committed;
        let (style, color) = if current {
            (&bold, roles.text)
        } else {
            (&body, if selected { roles.text } else { roles.text_2 })
        };
        let max = (r.x + r.w - pad - x).max(0.0);
        // A theme from the builder says so at the right edge.
        let tag_style = p.style(Type::Caption);
        let tag_w = if e.custom {
            p.measure("custom", &tag_style)
        } else {
            0.0
        };
        let name_max = if e.custom {
            (max - tag_w - p.sp(space::SM)).max(0.0)
        } else {
            max
        };
        p.text_fit(&e.name, style, x, r.y, r.h, name_max, color);
        if e.custom {
            p.text_fit(
                "custom",
                &tag_style,
                r.x + r.w - pad - tag_w,
                r.y,
                r.h,
                tag_w,
                roles.text_3,
            );
        }
    }
    if let Some(e) = s.themes.get(s.theme_sel) {
        theme_preview(p, preview, e, e.name == s.committed);
    }
}

fn theme_preview(p: &mut Painter<'_>, area: Rect, e: &ThemeEntry, kept: bool) {
    let roles = p.roles();
    let hair = p.hair();
    let pad = p.sp(space::LG);
    let card = inset(area, 0.0, p.sp(space::SM), 0.0, p.sp(space::SM));
    p.rquad(card, e.swatch.bg, roles.border, hair, radius::LG);
    let (title, label) = (p.bold(Type::Title), p.style(Type::Label));
    let x = card.x + pad;
    let w = (card.w - 2.0 * pad).max(0.0);
    let mut y = card.y + pad;
    p.text_fit(&e.name, &title, x, y, p.line(Type::Title), w, e.swatch.text);
    y += p.line(Type::Title) + p.sp(space::XS);
    let note = if kept {
        "In use. Esc or Enter keeps it."
    } else {
        "Previewing: Enter keeps it, Esc puts the old one back."
    };
    p.text_fit(
        note,
        &label,
        x,
        y,
        p.line(Type::Label),
        w,
        alpha(e.swatch.text, opacity::SOFT),
    );
    y += p.line(Type::Label) + p.sp(space::XS);
    let make = if e.custom {
        "Your theme. Edit it in the theme builder (Ctrl+Alt+Shift+T)."
    } else {
        "Make your own in the theme builder (Ctrl+Alt+Shift+T)."
    };
    p.text_fit(
        make,
        &label,
        x,
        y,
        p.line(Type::Label),
        w,
        alpha(e.swatch.text, opacity::SOFT),
    );
    y += p.line(Type::Label) + p.sp(space::LG);
    // A miniature of the window: a panel with an accent bar and three text lines.
    let mock = Rect::new(
        x,
        y,
        w,
        (p.line(Type::Body) * 2.0 + p.sp(space::XXL) * 2.0)
            .min((card.y + card.h - y - pad).max(0.0)),
    );
    if mock.h > 0.0 {
        p.rquad(mock, e.swatch.panel, roles.border, hair, radius::MD);
        p.rounded(
            Rect::new(mock.x, mock.y, p.px(size::ACCENT_BAR), mock.h),
            e.swatch.accent,
            radius::XS,
        );
        let inner = inset(
            mock,
            p.sp(space::LG),
            p.sp(space::MD),
            p.sp(space::LG),
            p.sp(space::MD),
        );
        let bar_h = p.px(size::DOT);
        for (n, frac) in [(0.0, 1.0), (1.0, 0.5), (2.0, 0.5)] {
            let by = inner.y + n * (bar_h + p.sp(space::SM));
            if by + bar_h <= inner.y + inner.h {
                let c = if n == 0.0 {
                    e.swatch.text
                } else {
                    alpha(e.swatch.text, opacity::SOFT)
                };
                p.rounded(
                    Rect::new(inner.x, by, inner.w * frac, bar_h),
                    c,
                    radius::FULL,
                );
            }
        }
        y = mock.y + mock.h + p.sp(space::LG);
    }
    // The six hues the interface and the terminal draw with.
    let names = ["red", "amber", "green", "teal", "blue", "magenta"];
    let cols = names.len() / 2;
    let col_w = w / cols as f32;
    let d = p.px(size::DOT);
    for (n, (name, c)) in names.iter().zip(e.swatch.hues).enumerate() {
        let (cx, cy) = (
            x + (n % cols) as f32 * col_w,
            y + (n / cols) as f32 * p.line(Type::Label) * 2.0,
        );
        if cy + p.line(Type::Label) > card.y + card.h - pad {
            break;
        }
        p.dot(cx + d / 2.0, cy + p.line(Type::Label) / 2.0, d, c);
        p.text_fit(
            name,
            &label,
            cx + d + p.sp(space::SM),
            cy,
            p.line(Type::Label),
            (col_w - d - p.sp(space::MD)).max(0.0),
            alpha(e.swatch.text, opacity::SOFT),
        );
    }
}

fn value_rows(p: &mut Painter<'_>, g: &Geom, s: &SettingsState, v: &settings::Values) {
    let roles = p.roles();
    let rows = settings::rows(s.tab, v);
    let row_h = p.px(geom::SETTING_ROW_H);
    let (body, label) = (p.style(Type::Body), p.style(Type::Label));
    for (i, (row, r)) in rows
        .iter()
        .zip(geom::rows(g.body, row_h, 0, rows.len()))
        .enumerate()
    {
        let selected = i == s.row;
        let id = p.id(&("setting", i));
        p.name(id, row.label);
        p.list_row(
            Control::new(id, r, Hit::Surface(SurfaceHit::Row(idx(i)))).selected(selected),
            r,
            true,
            false,
        );
        let pad = p.sp(space::MD);
        let control_w = p.px(size::TOGGLE_W) * 2.0 + p.px(size::CONTROL_H) * 2.0;
        let text_w = (r.w - 2.0 * pad - control_w - p.sp(space::LG)).max(0.0);
        let mut y = r.y + p.sp(space::SM);
        p.text_fit(
            row.label,
            &body,
            r.x + pad,
            y,
            p.line(Type::Body),
            text_w,
            roles.text,
        );
        y += p.line(Type::Body);
        let mut lines = p.wrap(row.help, &label, text_w, 2);
        if row.caution.is_some() {
            lines.truncate(1);
        }
        for l in &lines {
            p.text_fit(
                l,
                &label,
                r.x + pad,
                y,
                p.line(Type::Label),
                text_w,
                roles.text_3,
            );
            y += p.line(Type::Label);
        }
        if let Some(c) = row.caution {
            p.text_fit(
                c,
                &label,
                r.x + pad,
                y,
                p.line(Type::Label),
                text_w,
                roles.warn.fg,
            );
        }
        // The control, right-aligned and vertically centred.
        let ch = p.px(size::CONTROL_H);
        let cy = r.y + (r.h - ch) / 2.0;
        let right = r.x + r.w - pad;
        match &row.control {
            SettingControl::Toggle(on) => {
                let t = Rect::new(right - p.px(size::TOGGLE_W), cy, p.px(size::TOGGLE_W), ch);
                let cid = p.id(&("control", i));
                p.name(cid, row.label);
                p.toggle(
                    Control::new(cid, t, Hit::Surface(SurfaceHit::Control(idx(i)))),
                    *on,
                );
            }
            SettingControl::Choice {
                value,
                can_dec,
                can_inc,
            } => {
                let btn = p.px(size::CONTROL_H);
                let up = Rect::new(right - btn, cy, btn, ch);
                let down = Rect::new(right - control_w, cy, btn, ch);
                let mid = Rect::new(down.x + btn, cy, up.x - down.x - btn, ch);
                let (did, uid, vid) = (p.id(&("down", i)), p.id(&("up", i)), p.id(&("value", i)));
                p.name(did, &format!("Decrease {}", row.label));
                p.name(uid, &format!("Increase {}", row.label));
                p.name(vid, &format!("{}: {value}", row.label));
                p.button(
                    Control::new(did, down, Hit::Surface(SurfaceHit::StepDown(idx(i))))
                        .enabled(*can_dec),
                    "\u{2212}",
                    ButtonKind::Outline,
                );
                p.button(
                    Control::new(uid, up, Hit::Surface(SurfaceHit::StepUp(idx(i))))
                        .enabled(*can_inc),
                    "+",
                    ButtonKind::Outline,
                );
                p.area(vid, mid, Hit::Surface(SurfaceHit::Control(idx(i))));
                p.text_center(value, &body, mid.x, mid.w, mid.y, mid.h, roles.text);
            }
        }
    }
}

// ---- the key-binding viewer ---------------------------------------------------------------

fn keymap_box(p: &mut Painter<'_>, g: &Geom, s: &KeymapState) {
    let roles = p.roles();
    let conflicts = s.conflict_rows();
    let crumb = format!(
        "{} bindings \u{b7} {} \u{b7} leader {}",
        s.rows.len(),
        if conflicts == 0 {
            "no conflicts".to_string()
        } else {
            format!("{conflicts} conflicts")
        },
        s.leader
    );
    frame(
        p,
        g,
        "Key bindings",
        Some(&crumb),
        "Read-only: set bindings in gui.toml [keybinds]; editing waits for the daemon's bindings.* capability \u{b7} Esc close",
    );
    field(p, g, &s.input, "Filter by action, key or context\u{2026}");
    let scale = p.px(1.0);
    let (head, rows_area, detail) = geom::keymap_areas(g.body, scale);
    let (over, body, mono, label) = (
        p.style(Type::Overline),
        p.style(Type::Body),
        p.style(Type::MonoLabel),
        p.style(Type::Label),
    );
    let pad = p.sp(space::MD);
    let mid = head.x + head.w / 2.0;
    p.text("ACTION", &over, head.x + pad, head.y, head.h, roles.text_3);
    p.text("KEYS", &over, mid, head.y, head.h, roles.text_3);
    p.text_right(
        "CONTEXT",
        &over,
        head.x + head.w - pad,
        head.y,
        head.h,
        roles.text_3,
    );
    p.hline(head.x, head.y + head.h, head.w, roles.border);
    if s.shown.is_empty() {
        p.text(
            "No bindings match",
            &body,
            rows_area.x + pad,
            rows_area.y,
            p.px(geom::LIST_ROW_H),
            roles.text_3,
        );
        return;
    }
    for (k, r) in geom::rows(rows_area, p.px(geom::LIST_ROW_H), s.top, s.shown.len())
        .iter()
        .enumerate()
    {
        let i = s.top + k;
        let Some(row) = s.row(i) else { break };
        let selected = i == s.sel;
        let id = p.id(&("key", i));
        p.name(id, &format!("{}, {}", row.action, row.keys));
        p.list_row(
            Control::new(id, *r, Hit::Surface(SurfaceHit::Row(idx(i)))).selected(selected),
            *r,
            true,
            false,
        );
        let mut x = r.x + pad;
        if row.conflict.is_some() {
            x += p.text("!", &p.bold(Type::Body), x, r.y, r.h, roles.error.fg) + p.sp(space::XS);
        }
        let ctx_w = p.measure(row.context, &label);
        let color = if selected { roles.text } else { roles.text_2 };
        p.text_fit(
            &row.action,
            &body,
            x,
            r.y,
            r.h,
            (mid - x - pad).max(0.0),
            color,
        );
        let keys_color = if row.user {
            roles.accent_text
        } else {
            roles.text_2
        };
        p.text_fit(
            &row.keys,
            &mono,
            mid,
            r.y,
            r.h,
            (r.x + r.w - pad - ctx_w - p.sp(space::LG) - mid).max(0.0),
            keys_color,
        );
        p.text_right(row.context, &label, r.x + r.w - pad, r.y, r.h, roles.text_3);
    }
    // The selected binding's story, over the footer.
    if let Some(row) = s.row(s.sel) {
        let band = detail;
        p.hline(band.x, band.y, band.w, roles.border);
        let id = row.id.as_deref().map_or("not bindable".to_string(), |i| {
            format!(
                "{i}{}",
                if row.tui {
                    " (the TUI's id too)"
                } else {
                    " (GUI only)"
                }
            )
        });
        let (text, color) = match &row.conflict {
            Some(c) => (c.clone(), roles.warn.fg),
            None => (
                format!(
                    "{}: {id}{}",
                    row.action,
                    if row.yields {
                        " \u{b7} a program keeps a starred chord while a pane is typing"
                    } else {
                        ""
                    }
                ),
                roles.text_2,
            ),
        };
        p.text_fit(
            &text,
            &label,
            band.x + p.sp(space::LG),
            band.y,
            band.h,
            (band.w - 2.0 * p.sp(space::LG)).max(0.0),
            color,
        );
    }
}

// ---- launch picker -------------------------------------------------------------------------------

fn launch_box(
    p: &mut Painter<'_>,
    g: &Geom,
    state: &crate::surfaces::launch::LaunchState,
    available: bool,
    stale: bool,
) {
    let roles = p.roles();
    let worktree = state.worktree.as_deref().unwrap_or("no worktree selected");
    frame(
        p,
        g,
        "Launch menu",
        Some(worktree.rsplit('/').next().unwrap_or(worktree)),
        "Type to filter · ←/→ kind · Enter launch · Esc close",
    );
    field(p, g, &state.filter, "Filter presets, agents, tools, shell…");
    let chip_h = p.px(crate::ui::tokens::size::CONTROL_H);
    let gap = p.sp(space::XS);
    let kinds = crate::surfaces::launch::KindFilter::ALL;
    let count = kinds.len() as f32;
    let chip_w = (g.body.w - gap * (count - 1.0)) / count;
    for (index, kind) in kinds.iter().enumerate() {
        let r = Rect::new(
            g.body.x + index as f32 * (chip_w + gap),
            g.body.y,
            chip_w,
            chip_h,
        );
        let id = p.id(&("launch-kind", index));
        p.name(
            id,
            &format!(
                "{} filter{}",
                kind.label(),
                if state.kind == *kind {
                    ", selected"
                } else {
                    ""
                }
            ),
        );
        p.button(
            Control::new(id, r, Hit::Surface(SurfaceHit::Action(10 + index as u8)))
                .selected(state.kind == *kind),
            kind.label(),
            ButtonKind::Outline,
        );
    }
    let error_y = g.body.y + chip_h + gap;
    let list_y = if state.error.is_some() {
        error_y + p.px(crate::surfaces::geom::PICKER_ERROR_H)
    } else {
        error_y
    };
    if !available {
        p.empty_state(
            Rect::new(
                g.body.x,
                list_y,
                g.body.w,
                (g.body.y + g.body.h - list_y).max(0.0),
            ),
            "Launch unavailable",
            &["not available on this daemon"],
            roles.text_2,
        );
        return;
    }
    if let Some(error) = &state.error {
        p.text_fit(
            error,
            &p.style(Type::Label),
            g.body.x,
            error_y,
            p.px(crate::surfaces::geom::PICKER_ERROR_H),
            g.body.w,
            roles.warn.fg,
        );
    }
    let rows_area = Rect::new(
        g.body.x,
        list_y,
        g.body.w,
        (g.body.y + g.body.h - list_y).max(0.0),
    );
    let entries = state.filtered();
    if entries.is_empty() {
        p.empty_state(
            rows_area,
            if state.loading {
                "Loading launch catalog…"
            } else {
                "No matching entries"
            },
            &["Try another filter or kind."],
            roles.text_2,
        );
        return;
    }
    let title = p.style(Type::Body);
    let caption = p.style(Type::Label);
    for (k, r) in geom::rows(
        rows_area,
        p.px(geom::TWO_LINE_ROW_H),
        state.top,
        entries.len(),
    )
    .iter()
    .enumerate()
    {
        let i = state.top + k;
        let Some(entry) = entries.get(i).copied() else {
            continue;
        };
        let enabled = entry.launchable && !state.launching && !stale && state.worktree.is_some();
        let reason = if !entry.launchable {
            format!(" · disabled: {}", entry.description)
        } else {
            String::new()
        };
        let name = format!(
            "{} · {} · {}{}",
            entry.label, entry.kind, entry.description, reason
        );
        let id = p.id(&("launch-entry", i));
        p.name(id, &name);
        p.list_row(
            Control::new(
                id,
                *r,
                Hit::Surface(SurfaceHit::Row(u16::try_from(i).unwrap_or(u16::MAX))),
            )
            .selected(i == state.selected)
            .enabled(enabled),
            *r,
            true,
            false,
        );
        let pad = p.sp(space::MD);
        p.text_fit(
            &entry.label,
            &title,
            r.x + pad,
            r.y,
            r.h / 2.0,
            (r.w - pad * 2.0).max(0.0),
            if entry.launchable {
                roles.text
            } else {
                roles.text_3
            },
        );
        let description = if entry.launchable {
            entry.description.clone()
        } else {
            format!("{} · disabled by daemon", entry.description)
        };
        p.text_fit(
            &description,
            &caption,
            r.x + pad,
            r.y + r.h / 2.0,
            r.h / 2.0,
            (r.w - pad * 2.0).max(0.0),
            roles.text_3,
        );
    }
}

// ---- the inbox -----------------------------------------------------------------------------------

fn level_tone(p: &Painter<'_>, l: Level) -> Tone {
    let r = p.roles();
    match l {
        Level::Info => r.info,
        Level::Success => r.success,
        Level::Warn => r.warn,
        Level::Error => r.error,
    }
}

fn inbox_box(p: &mut Painter<'_>, g: &Geom, s: &InboxState, a: &App) {
    let roles = p.roles();
    let list = &a.surfaces.inbox;
    let unread = list.unread();
    let unavailable = a.notification_reason();
    frame(
        p,
        g,
        "Notifications",
        Some(&if unavailable.is_some() {
            "read unavailable".to_string()
        } else if unread == 0 {
            "all read".to_string()
        } else {
            format!("{unread} unread")
        }),
        if unavailable
            .as_deref()
            .is_some_and(|reason| reason.contains("pairing"))
        {
            "Re-pair with --allow-topic notifications"
        } else if unavailable
            .as_deref()
            .is_some_and(|reason| reason.contains("stale"))
        {
            "Wait for a live notification update"
        } else if unavailable.is_some() {
            "Notifications are not available on this daemon"
        } else {
            "Enter open / mark read · Del remove local · m mark all read · c clear local · Esc close"
        },
    );
    for (i, (r, text)) in g.actions.iter().zip(["Mark all read", "Clear"]).enumerate() {
        let id = p.id(&("action", i));
        let has_local_unread = list
            .newest_first()
            .any(|entry| entry.remote.is_none() && !entry.read);
        let has_local_items = list.newest_first().any(|entry| entry.remote.is_none());
        p.button(
            Control::new(
                id,
                *r,
                Hit::Surface(SurfaceHit::Action(u8::try_from(i).unwrap_or(0))),
            )
            .enabled(if i == 0 {
                !list.is_empty() && (unavailable.is_none() || has_local_unread) && !list.busy()
            } else {
                has_local_items
            }),
            if i == 0 && list.busy() {
                "Marking…"
            } else {
                text
            },
            ButtonKind::Outline,
        );
    }
    if list.is_empty() {
        if unavailable.is_some() {
            p.empty_state(
                g.body,
                "Notifications unavailable",
                &["The daemon has not made this topic available."],
                roles.text_2,
            );
        } else {
            p.empty_state(
                g.body,
                "No notifications",
                &["Messages from the app and the daemon collect here."],
                roles.text_2,
            );
        }
        return;
    }
    let (body, label) = (p.style(Type::Body), p.style(Type::Label));
    let row_h = p.px(geom::INBOX_ROW_H);
    for (k, r) in geom::rows(g.body, row_h, s.top, list.len())
        .iter()
        .enumerate()
    {
        let i = s.top + k;
        let Some(e) = list.get(i) else { break };
        let selected = i == s.sel;
        let id = p.id(&("note", i));
        p.name(
            id,
            &format!("{}{}", if e.read { "" } else { "Unread: " }, e.text),
        );
        p.list_row(
            Control::new(id, *r, Hit::Surface(SurfaceHit::Row(idx(i)))).selected(selected),
            *r,
            e.remote.is_none() || unavailable.is_none(),
            false,
        );
        let tone = level_tone(p, e.level);
        let pad = p.sp(space::MD);
        let d = p.px(size::DOT);
        let (dx, dy) = (
            r.x + pad + d / 2.0,
            r.y + p.sp(space::MD) + p.line(Type::Body) / 2.0,
        );
        if e.read {
            p.ring(dx, dy, d, tone.fill);
        } else {
            p.dot(dx, dy, d, tone.fill);
        }
        let x = r.x + pad + d + p.sp(space::SM);
        let age = inbox::age(s.now, e.at);
        let meta = if e.count > 1 {
            format!("\u{d7}{} \u{b7} {age}", e.count)
        } else {
            age
        };
        let mw = p.text_right(
            &meta,
            &label,
            r.x + r.w - pad,
            r.y + p.sp(space::SM),
            p.line(Type::Body),
            roles.text_3,
        );
        let w = (r.x + r.w - pad - mw - p.sp(space::MD) - x).max(0.0);
        let color = if e.read { roles.text_2 } else { roles.text };
        let lines = p.wrap(&e.text, &body, w, 2);
        let mut y = r.y + p.sp(space::SM);
        for l in &lines {
            p.text_fit(l, &body, x, y, p.line(Type::Body), w, color);
            y += p.line(Type::Body);
        }
    }
}
