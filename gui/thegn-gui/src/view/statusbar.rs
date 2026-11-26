//! The status bar: focused-pane facts and notices; frame telemetry only in
//! the debug HUD.
//!
//! The telemetry line holds numbers that change every frame, so it is built
//! into a reused buffer and drawn glyph by glyph from the per-character
//! cache: a changed digit shapes nothing and allocates no string. It is off
//! unless asked for: `THEGN_GUI_STATS`, `#stats` on the web, or the palette's
//! "Toggle performance readout" (it is not product chrome, but it is one
//! action away).

use std::fmt::Write as _;

use thegn_gfx::{ListId, Rect};

use super::{StatusFacts, human_bytes, ids, ix_hash};
use crate::hit::Hit;
use crate::surfaces::SurfaceHit;
use crate::surfaces::widgets::{self, Chip, Kind, Tone as ChipTone};
use crate::ui::hash::InputHasher;
use crate::ui::painter::Painter;
use crate::ui::tokens::{Tone, Type, size, space, z};
use crate::ui::widgets::Control;
use crate::ui::zone::{BuildCx, Placement, Zone};

/// The status bar zone.
pub struct StatusBar {
    hud: bool,
    buf: String,
}

impl Default for StatusBar {
    fn default() -> Self {
        Self::new(false)
    }
}

impl StatusBar {
    /// A status bar with the telemetry HUD on or off.
    pub fn new(hud: bool) -> Self {
        Self {
            hud,
            buf: String::new(),
        }
    }

    fn hash_facts(h: &mut InputHasher, f: &StatusFacts) {
        h.put(&f.cpu_p50_ms.to_bits())
            .put(&f.cpu_p99_ms.to_bits())
            .put(&f.cpu_samples)
            .put(&f.last_draws)
            .put(&f.last_bytes);
        h.put(&f.presented)
            .put(&f.skipped)
            .put(&f.refresh_hz.to_bits())
            .put(&f.cold_frames)
            .put(&f.cold_max_ms.to_bits());
        h.put(&f.backend).put(&f.present).put(&f.latency);
    }

    fn format_stats(&mut self, f: &StatusFacts) {
        self.buf.clear();
        // Writing to a String cannot fail.
        let cost = crate::surfaces::monitor::frame_cost(f.cpu_p50_ms, f.cpu_p99_ms, f.cpu_samples);
        let _ = write!(
            self.buf,
            "p50 {} · p99 {} warm ({} frames)",
            crate::surfaces::monitor::cost_text(cost.map(|c| c.0)),
            crate::surfaces::monitor::cost_text(cost.map(|c| c.1)),
            f.cpu_samples
        );
        if f.cold_frames > 0 {
            let _ = write!(
                self.buf,
                " · {} cold ≤{:.0}ms",
                f.cold_frames, f.cold_max_ms
            );
        }
        let _ = write!(
            self.buf,
            " · last {} draws {} · {} presented · {} skipped · {:.0} Hz · {} {} · {}",
            f.last_draws,
            human_bytes(f.last_bytes),
            f.presented,
            f.skipped,
            f.refresh_hz,
            f.backend,
            f.present,
            f.latency
        );
    }
}

impl Zone for StatusBar {
    fn list(&self) -> ListId {
        ids::STATUS
    }

    fn name(&self) -> &'static str {
        "status bar"
    }

    fn placement(&mut self, cx: &BuildCx<'_>) -> Option<Placement> {
        Some(Placement {
            z: z::CHROME,
            clip: Some(cx.layout.status),
            translate: [0.0, 0.0],
        })
    }

    fn inputs(&mut self, cx: &BuildCx<'_>, h: &mut InputHasher) {
        let a = cx.app;
        // A notice is a toast now; the bar keeps only a pending key sequence's hint.
        h.rect(cx.layout.status)
            .put(&a.pending_keys().and(a.notice.as_ref()))
            .put(&a.sync_panes)
            .put(&a.input_mode());
        h.put(&a.widget_chips());
        ix_hash(h, cx, |x| x == Hit::Surface(SurfaceHit::InboxBadge));
        match a.focused() {
            Some(pn) => h
                .put(&1u8)
                .put(&pn.interactive)
                .put(&pn.session)
                .put(&pn.term.size()),
            None => h.put(&0u8),
        };
        let hud = self.hud || a.perf_hud;
        h.put(&hud);
        if hud {
            Self::hash_facts(h, cx.facts);
        }
    }

    fn build(&mut self, p: &mut Painter<'_>, cx: &BuildCx<'_>) {
        let (r, a) = (cx.layout.status, cx.app);
        let roles = p.roles();
        p.fill(r, roles.bar);
        p.hline(r.x, r.y, r.w, roles.border);
        let sid = p.id("status");
        p.area(sid, r, crate::hit::Hit::Status);
        let (label, over) = (p.style(Type::Label), p.style(Type::Overline));
        let mut x = r.x + p.sp(space::SM);
        let focused = a.focused();
        let (mode, tone) = match focused {
            Some(pn) if pn.interactive => ("INTERACTIVE", roles.teal),
            Some(_) => ("OBSERVER", roles.warn),
            None => (
                "NO PANE",
                crate::ui::tokens::Tone {
                    fg: roles.text_3,
                    fill: roles.text_off,
                    bg: roles.hover,
                    line: roles.border,
                },
            ),
        };
        let b = p.badge(mode, &over, x, r.y, r.h, tone);
        x = b.x + b.w + p.sp(space::SM);
        let mode_badge = match a.input_mode() {
            crate::actions::InputMode::Normal => Some(("NORMAL", roles.info)),
            crate::actions::InputMode::VimNormal => Some(("VIM NORMAL", roles.info)),
            crate::actions::InputMode::VimInsert => Some(("VIM INSERT", roles.teal)),
            crate::actions::InputMode::Emacs => Some(("EMACS", roles.info)),
        };
        if let Some((mode_label, mode_tone)) = mode_badge {
            let b = p.badge(mode_label, &over, x, r.y, r.h, mode_tone);
            x = b.x + b.w + p.sp(space::SM);
        }
        if let Some(pn) = focused {
            let (rows, cols) = pn.term.size();
            let sess = pn.session.as_deref().unwrap_or("opening…");
            x += p.text(
                &format!("{sess}  {cols}×{rows}"),
                &label,
                x,
                r.y,
                r.h,
                roles.text_2,
            );
            x += p.sp(space::LG);
        }
        if a.sync_panes {
            let b = p.badge("SYNC ON", &over, x, r.y, r.h, roles.warn);
            x = b.x + b.w + p.sp(space::SM);
        }
        let mut right = r.x + r.w - p.sp(space::MD);
        if self.hud || a.perf_hud {
            self.format_stats(cx.facts);
            let w = p.measure_glyphs(&self.buf, &label);
            let sx = (right - w).max(x);
            p.text_glyphs(&self.buf, &label, sx, r.y, r.h, roles.text_3);
            right = sx - p.sp(space::LG);
        }
        // The widgets (weather, metrics, usage, the inbox, the key lock), right-
        // aligned left of the readout, shed lowest priority first when the bar is narrow.
        let gap = p.sp(space::SM);
        let chips = widgets::shed(a.widget_chips(), (right - x).max(0.0), gap, &mut |c| {
            chip_width(p, c)
        });
        let total: f32 = chips.iter().map(|c| chip_width(p, c)).sum::<f32>()
            + gap * chips.len().saturating_sub(1) as f32;
        let mut cx_ = (right - total).max(x);
        for c in &chips {
            let w = chip_width(p, c);
            draw_chip(p, c, Rect::new(cx_.round(), r.y, w, r.h));
            cx_ += w + gap;
        }
        right = (right
            - total
            - if chips.is_empty() {
                0.0
            } else {
                p.sp(space::LG)
            })
        .max(x);
        if a.pending_keys().is_some()
            && let Some(n) = &a.notice
        {
            p.text_fit(n, &label, x, r.y, r.h, (right - x).max(0.0), roles.warn.fg);
        }
    }
}

/// A chip's tokens tone.
fn tone_of(p: &Painter<'_>, t: ChipTone) -> Tone {
    let r = p.roles();
    match t {
        ChipTone::Dim => Tone {
            fg: r.text_3,
            fill: r.text_off,
            bg: r.hover,
            line: r.border,
        },
        ChipTone::Ok => r.success,
        ChipTone::Warn => r.warn,
        ChipTone::Error => r.error,
        ChipTone::Info => r.info,
    }
}

/// Ambient chips are plain text; the rest are pills with a status dot (the key
/// lock, which says something is *on*, is an upper-case pill).
fn chip_width(p: &mut Painter<'_>, c: &Chip) -> f32 {
    if c.tone == ChipTone::Dim {
        let ty = p.style(Type::Label);
        p.measure(&c.text, &ty).ceil()
    } else {
        p.chip_width(&c.text, c.kind != Kind::Lock)
    }
}

fn draw_chip(p: &mut Painter<'_>, c: &Chip, band: Rect) {
    let roles = p.roles();
    let tone = tone_of(p, c.tone);
    if c.tone == ChipTone::Dim {
        let ty = p.style(Type::Label);
        p.text(&c.text, &ty, band.x, band.y, band.h, roles.text_3);
        return;
    }
    let h = p.px(size::CHIP_H).min(band.h);
    let rect = Rect::new(band.x, (band.y + (band.h - h) / 2.0).round(), band.w, h);
    if c.kind == Kind::Inbox {
        let id = p.id("inbox");
        p.chip(
            Control::new(id, rect, Hit::Surface(SurfaceHit::InboxBadge)),
            &c.text,
            tone,
            true,
        );
    } else {
        p.chip_box(rect, &c.text, tone, c.kind != Kind::Lock, false);
    }
}
