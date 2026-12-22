//! Widgets: the small set every zone is composed from.
//!
//! Each one is a method on [`Painter`], takes a [`Control`] (identity, rect,
//! what a click means, how it senses) and draws every state from tokens:
//! rest, hover, pressed, focused, selected and disabled. Nothing here owns
//! state — a widget is a function of its inputs and the frame's
//! [`Interaction`](super::painter::Interaction), which is what lets a zone be
//! memoised on a hash of its inputs.

use thegn_gfx::{Rect, Rgba};

use super::id::ElementId;
use super::painter::{Painter, Response, Sense};
use super::tokens::{Tone, Type, border, icon, opacity, radius, size, space};
use crate::hit::Hit;
use crate::layout::{inset, intersect};
use crate::theme::alpha;

/// An interactive widget's identity and geometry.
#[derive(Clone, Copy, Debug)]
pub struct Control {
    /// Who.
    pub id: ElementId,
    /// Where it is painted.
    pub rect: Rect,
    /// What a click on it means to the app.
    pub hit: Hit,
    /// How it responds to input.
    pub sense: Sense,
    /// Selected / on / current.
    pub selected: bool,
}

impl Control {
    /// An enabled, focusable, unselected control.
    pub fn new(id: ElementId, rect: Rect, hit: Hit) -> Self {
        Self {
            id,
            rect,
            hit,
            sense: Sense::CONTROL,
            selected: false,
        }
    }

    /// The same, selected.
    pub fn selected(self, on: bool) -> Self {
        Self {
            selected: on,
            ..self
        }
    }

    /// The same, enabled or not.
    pub fn enabled(self, on: bool) -> Self {
        Self {
            sense: Sense {
                enabled: on,
                ..self.sense
            },
            ..self
        }
    }
}

/// The icons drawn from quads and glyphs (no icon font yet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    /// ×.
    Close,
    /// +.
    Plus,
    /// A frame split by a vertical line.
    SplitRight,
    /// A frame split by a horizontal line.
    SplitDown,
    /// A frame with an inner box (filled when `on`).
    Fit {
        /// Fitting.
        on: bool,
    },
    /// A window with its left column (filled when `on`).
    SidebarToggle {
        /// Shown.
        on: bool,
    },
    /// A window with its right column (filled when `on`).
    PanelToggle {
        /// Shown.
        on: bool,
    },
    /// Three dots: "more actions" (a collapsed toolbar).
    More,
    /// ▸.
    ChevronRight,
    /// ▾.
    ChevronDown,
}

/// A button's weight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonKind {
    /// Text on the surface; a wash on hover.
    Ghost,
    /// An outlined field.
    Outline,
    /// A solid accent fill.
    Filled,
}

/// The centre square of `r`, `side` on a side (capped to `r`).
pub fn centered_square(r: Rect, side: f32) -> Rect {
    let s = side.min(r.w).min(r.h).round();
    Rect::new(
        (r.x + (r.w - s) / 2.0).round(),
        (r.y + (r.h - s) / 2.0).round(),
        s,
        s,
    )
}

impl Painter<'_> {
    /// An icon centred in `r`, in `color`.
    pub fn icon(&mut self, ic: Icon, r: Rect, color: Rgba) {
        let b = centered_square(r, self.px(icon::MD));
        let hair = self.hair();
        let accent = self.roles().accent;
        match ic {
            Icon::Close => {
                let ty = self.style(Type::Title);
                self.text_center("×", &ty, b.x, b.w, b.y, b.h, color);
            }
            Icon::Plus => {
                // Vector quads sized from the icon box, never a font glyph.
                let arm = (b.w * icon::PLUS_FRAC)
                    .round()
                    .max(self.px(space::XS) * 2.0);
                let t = hair.max(self.px(border::STRONG).round());
                let c = Rect::new(b.x + (b.w - arm) / 2.0, b.y + (b.h - t) / 2.0, arm, t);
                self.fill(Rect::new(c.x.round(), c.y.round(), c.w, c.h), color);
                self.fill(
                    Rect::new(
                        (b.x + (b.w - t) / 2.0).round(),
                        (b.y + (b.h - arm) / 2.0).round(),
                        t,
                        arm,
                    ),
                    color,
                );
            }
            Icon::SplitRight | Icon::SplitDown => {
                let f = inset(
                    b,
                    self.px(space::XXS),
                    self.px(space::XXS),
                    self.px(space::XXS),
                    self.px(space::XXS),
                );
                self.rquad(f, Rgba::TRANSPARENT, color, hair, radius::XS);
                if ic == Icon::SplitRight {
                    self.fill(Rect::new((f.x + f.w / 2.0).round(), f.y, hair, f.h), color);
                } else {
                    self.fill(Rect::new(f.x, (f.y + f.h / 2.0).round(), f.w, hair), color);
                }
            }
            Icon::More => {
                let d = (b.w * icon::MORE_DOT_FRAC).round().max(hair * 2.0);
                let gap = (b.w * icon::MORE_GAP_FRAC).round().max(hair);
                let n = icon::MORE_DOTS;
                let total = n as f32 * d + (n - 1) as f32 * gap;
                let x0 = b.x + ((b.w - total) / 2.0).round();
                let y0 = b.y + ((b.h - d) / 2.0).round();
                for i in 0..n {
                    self.rounded(
                        Rect::new(x0 + i as f32 * (d + gap), y0, d, d),
                        color,
                        radius::XS,
                    );
                }
            }
            Icon::Fit { on } => {
                let f = inset(
                    b,
                    self.px(space::XXS),
                    self.px(space::XXS),
                    self.px(space::XXS),
                    self.px(space::XXS),
                );
                let c = if on { accent } else { color };
                self.rquad(f, Rgba::TRANSPARENT, c, hair, radius::XS);
                let inner = inset(
                    f,
                    self.px(space::XS),
                    self.px(space::XS),
                    self.px(space::XS),
                    self.px(space::XS),
                );
                if on {
                    self.rquad(
                        inner,
                        alpha(c, opacity::SOFT),
                        Rgba::TRANSPARENT,
                        0.0,
                        radius::XS,
                    );
                } else {
                    self.rquad(inner, Rgba::TRANSPARENT, c, hair, radius::XS);
                }
            }
            Icon::SidebarToggle { on } | Icon::PanelToggle { on } => {
                let left = matches!(ic, Icon::SidebarToggle { .. });
                let g = inset(
                    b,
                    self.px(space::XXS),
                    self.px(space::XS),
                    self.px(space::XXS),
                    self.px(space::XS),
                );
                self.rquad(g, Rgba::TRANSPARENT, color, hair, radius::XS);
                let cw = (g.w * icon::COLUMN_FRAC).round();
                let col = if left {
                    Rect::new(g.x, g.y, cw, g.h)
                } else {
                    Rect::new(g.x + g.w - cw, g.y, cw, g.h)
                };
                let fill = if on {
                    alpha(accent, opacity::SOFT)
                } else {
                    Rgba::TRANSPARENT
                };
                self.rquad(col, fill, color, hair, radius::XS);
            }
            Icon::ChevronRight | Icon::ChevronDown => {
                let ty = self.style(Type::Caption);
                let g = if ic == Icon::ChevronRight {
                    "▸"
                } else {
                    "▾"
                };
                self.text_center(g, &ty, b.x, b.w, b.y, b.h, color);
            }
        }
    }

    /// A square icon button: wash on hover/press, the icon in `base` (brighter
    /// on hover), a focus ring when focused.
    pub fn icon_button(&mut self, c: Control, ic: Icon, base: Rgba) -> Response {
        let r = self.interactive(c.id, c.rect, c.hit, c.sense);
        self.state_wash(&r, radius::SM);
        let color = self.content_color(&r, base);
        self.icon(ic, c.rect, color);
        if r.focused {
            self.focus_ring(c.rect, radius::SM);
        }
        r
    }

    /// A labelled button.
    pub fn button(&mut self, c: Control, label: &str, kind: ButtonKind) -> Response {
        let r = self.interactive(c.id, c.rect, c.hit, c.sense);
        self.name(c.id, label);
        let roles = self.roles();
        let (fill, line, text) = match kind {
            ButtonKind::Ghost => (Rgba::TRANSPARENT, Rgba::TRANSPARENT, roles.text_2),
            ButtonKind::Outline => (roles.panel, roles.border, roles.text_2),
            ButtonKind::Filled => (roles.accent, Rgba::TRANSPARENT, roles.on_accent),
        };
        let bw = self.hair();
        let line = if r.enabled {
            line
        } else {
            alpha(line, opacity::DISABLED)
        };
        self.rquad(c.rect, fill, line, bw, radius::MD);
        if kind != ButtonKind::Filled {
            self.state_wash(&r, radius::MD);
        } else if r.hovered || r.pressed {
            let wash = if r.pressed {
                self.roles().pressed
            } else {
                self.roles().hover
            };
            self.rounded(c.rect, wash, radius::MD);
        }
        let color = if r.enabled {
            if kind == ButtonKind::Filled {
                text
            } else {
                self.content_color(&r, text)
            }
        } else {
            self.roles().text_off
        };
        let ty = self.style(Type::Label);
        let pad = self.sp(space::SM);
        self.text_center(
            label,
            &ty,
            c.rect.x + pad,
            c.rect.w - 2.0 * pad,
            c.rect.y,
            c.rect.h,
            color,
        );
        if r.focused {
            self.focus_ring(c.rect, radius::MD);
        }
        r
    }

    /// A tinted chip: a pill in a state tone with a label, and optionally a
    /// status dot before it. Interactive (hover, press, focus) via `c`.
    pub fn chip(&mut self, c: Control, label: &str, tone: Tone, dot: bool) -> Response {
        let r = self.interactive(c.id, c.rect, c.hit, c.sense);
        self.name(c.id, label);
        self.chip_box(c.rect, label, tone, dot, r.hovered || r.pressed);
        if r.focused {
            self.focus_ring(c.rect, radius::FULL);
        }
        r
    }

    /// The same chip, passive (no hit region).
    pub fn chip_box(&mut self, rect: Rect, label: &str, tone: Tone, dot: bool, hot: bool) {
        let bw = self.hair();
        let (fill, line) = if hot {
            (
                alpha(tone.fill, opacity::TINT + opacity::HOVER),
                alpha(tone.fill, opacity::SOFT),
            )
        } else {
            (tone.bg, if dot { tone.line } else { Rgba::TRANSPARENT })
        };
        self.rquad(rect, fill, line, bw, radius::FULL);
        let ty = if dot {
            self.style(Type::Label)
        } else {
            self.style(Type::Overline)
        };
        let mut x = rect.x + self.sp(space::SM);
        if dot {
            let d = self.px(size::DOT);
            self.dot(x + d / 2.0, rect.y + rect.h / 2.0, d, tone.fill);
            x += d + self.sp(space::XS);
        }
        let w = rect.x + rect.w - self.sp(space::SM) - x;
        self.text_fit(label, &ty, x, rect.y, rect.h, w, tone.fg);
    }

    /// The width a [`Self::chip_box`] needs for `label`.
    pub fn chip_width(&mut self, label: &str, dot: bool) -> f32 {
        let ty = if dot {
            self.style(Type::Label)
        } else {
            self.style(Type::Overline)
        };
        let mut w = self.measure(label, &ty) + 2.0 * self.sp(space::SM);
        if dot {
            w += self.px(size::DOT) + self.sp(space::XS);
        }
        w.ceil()
    }

    /// The width [`Self::badge`] needs for `label`.
    pub fn badge_width(&mut self, label: &str, ty: &thegn_gfx::TextStyle) -> f32 {
        (self.measure(label, ty) + 2.0 * self.sp(space::SM)).ceil()
    }

    /// A passive count/status pill starting at `x`, vertically centred in
    /// `[y, y + h)`; returns its rectangle.
    pub fn badge(
        &mut self,
        label: &str,
        ty: &thegn_gfx::TextStyle,
        x: f32,
        y: f32,
        h: f32,
        tone: Tone,
    ) -> Rect {
        let bh = self.px(size::CHIP_H).min(h);
        let w = self.badge_width(label, ty);
        let r = Rect::new(x.round(), (y + (h - bh) / 2.0).round(), w, bh);
        self.rounded(r, tone.bg, radius::FULL);
        self.text(label, ty, r.x + self.sp(space::SM), r.y, r.h, tone.fg);
        r
    }

    /// A switch: a track with a knob, accent when on.
    pub fn toggle(&mut self, c: Control, on: bool) -> Response {
        let r = self.interactive(c.id, c.rect, c.hit, c.sense);
        self.checked(c.id, on);
        let track = Rect::new(
            c.rect.x,
            (c.rect.y + (c.rect.h - self.px(size::TOGGLE_H)) / 2.0).round(),
            self.px(size::TOGGLE_W).min(c.rect.w),
            self.px(size::TOGGLE_H),
        );
        let roles = self.roles();
        let fill = match (on, r.enabled) {
            (true, true) => roles.accent,
            (true, false) => alpha(roles.accent, opacity::DISABLED),
            (false, _) => roles.raised,
        };
        let bw = self.hair();
        self.rquad(
            track,
            fill,
            if on { Rgba::TRANSPARENT } else { roles.border },
            bw,
            radius::FULL,
        );
        let inset_px = self.px(space::XXS);
        let knob_d = track.h - 2.0 * inset_px;
        let kx = if on {
            track.x + track.w - inset_px - knob_d
        } else {
            track.x + inset_px
        };
        let knob = if on { roles.on_accent } else { roles.text_2 };
        self.dot(
            kx + knob_d / 2.0,
            track.y + track.h / 2.0,
            knob_d,
            if r.enabled { knob } else { roles.text_off },
        );
        if r.hovered || r.pressed {
            self.rounded(
                track,
                if r.pressed {
                    roles.pressed
                } else {
                    roles.hover
                },
                radius::FULL,
            );
        }
        if r.focused {
            self.focus_ring(track, radius::FULL);
        }
        r
    }

    /// A tab's body: the active tab merges into the surface below it with an
    /// accent bar, an inactive one washes on hover. Separator on the right.
    pub fn tab_shell(&mut self, c: Control, active: bool) -> Response {
        let r = self.interactive(c.id, c.rect, c.hit, c.sense);
        let roles = self.roles();
        let hair = self.hair();
        if active {
            self.fill(c.rect, roles.base);
            let bar = self.px(size::ACCENT_BAR);
            self.fill(Rect::new(c.rect.x, c.rect.y, c.rect.w, bar), roles.accent);
        } else if r.hovered || r.pressed {
            self.fill(
                Rect::new(c.rect.x, c.rect.y, c.rect.w, c.rect.h - hair),
                if r.pressed {
                    roles.pressed
                } else {
                    roles.hover
                },
            );
        }
        let pad = self.sp(space::SM);
        self.vline(
            c.rect.x + c.rect.w - hair,
            c.rect.y + pad,
            c.rect.h - 2.0 * pad,
            roles.border,
        );
        if r.focused {
            self.focus_ring(inset(c.rect, hair, hair, hair, hair), radius::NONE);
        }
        r
    }

    /// A list or tree row's band: the selected tint (with an accent outline
    /// when its list owns focus), else the hover wash. `band` is the painted
    /// rectangle; the hit region is `c.rect` (usually the full row). `hot`
    /// marks the row hovered when the pointer is over one of its own parts
    /// (a trailing button), not only the row itself.
    pub fn list_row(&mut self, c: Control, band: Rect, list_focused: bool, hot: bool) -> Response {
        let mut r = self.interactive(c.id, c.rect, c.hit, c.sense);
        r.hovered |= hot && r.enabled;
        let roles = self.roles();
        let bw = self.hair();
        if c.selected {
            let line = if list_focused {
                alpha(roles.accent, opacity::SOFT)
            } else {
                Rgba::TRANSPARENT
            };
            self.rquad(band, roles.selected, line, bw, radius::MD);
            if r.pressed {
                self.rounded(band, roles.pressed, radius::MD);
            } else if r.hovered {
                self.rounded(band, roles.hover, radius::MD);
            }
        } else if r.pressed {
            self.rounded(band, roles.pressed, radius::MD);
        } else if r.hovered {
            self.rounded(band, roles.hover, radius::MD);
        }
        if r.focused && !c.selected {
            self.focus_ring(band, radius::MD);
        }
        r
    }

    /// A section header: an overline title at `x`, an optional count at the
    /// right edge, in the band `[y, y + h)` across `[x, x + w)`.
    #[allow(clippy::too_many_arguments)]
    pub fn section_header(
        &mut self,
        title: &str,
        count: Option<&str>,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        title_color: Rgba,
    ) {
        let ty = self.style(Type::Overline);
        let muted = self.roles().text_3;
        let cw = count.map_or(0.0, |c| self.text_right(c, &ty, x + w, y, h, muted));
        let gap = if count.is_some() {
            self.sp(space::SM)
        } else {
            0.0
        };
        self.text_fit(title, &ty, x, y, h, w - cw - gap, title_color);
    }

    /// A split handle: nothing at rest, an accent line while hovered or dragged.
    pub fn split_handle(
        &mut self,
        c: Control,
        line: Rect,
        dragging: bool,
        within: Rect,
    ) -> Response {
        // Exact rectangle: a handle is thin on purpose and must not grow over
        // the controls beside it.
        let r = self.area(c.id, c.rect, c.hit);
        if r.hovered || dragging {
            let grow = self.hair();
            let l = Rect::new(
                line.x - grow,
                line.y - grow,
                line.w + 2.0 * grow,
                line.h + 2.0 * grow,
            );
            let col = self.roles().accent;
            self.fill(intersect(l, within), col);
        }
        r
    }

    /// A vertical scrollbar thumb on the right of `track`: drawn only when the
    /// content overflows and `visible` (hovered or recently scrolled).
    pub fn scrollbar(&mut self, track: Rect, content_h: f32, offset: f32, visible: bool) {
        if !visible || content_h <= track.h || track.h <= 0.0 {
            return;
        }
        let min_thumb = self.px(size::MIN_HIT);
        let thumb_h = (track.h * track.h / content_h)
            .max(min_thumb)
            .min(track.h)
            .round();
        let max_off = content_h - track.h;
        let t = (offset / max_off).clamp(0.0, 1.0);
        let w = self.px(size::SCROLLBAR);
        let pad = self.px(space::XXS);
        let thumb = Rect::new(
            (track.x + track.w - w - pad).round(),
            (track.y + t * (track.h - thumb_h)).round(),
            w,
            thumb_h,
        );
        let c = alpha(self.roles().text_3, opacity::SOFT);
        self.rounded(thumb, c, radius::FULL);
    }

    /// A centred empty/loading/error state: an optional title, then hint
    /// lines, in `r`. Returns the y below it.
    pub fn empty_state(&mut self, r: Rect, title: &str, lines: &[&str], tone_color: Rgba) -> f32 {
        let title_ty = self.style(Type::Title);
        let body = self.style(Type::Label);
        let muted = self.roles().text_3;
        let mut y = r.y + self.sp(space::LG);
        self.text_center(
            title,
            &title_ty,
            r.x,
            r.w,
            y,
            self.line(Type::Title),
            tone_color,
        );
        y += self.line(Type::Title) + self.sp(space::XS);
        for l in lines {
            self.text_center(l, &body, r.x, r.w, y, self.line(Type::Label), muted);
            y += self.line(Type::Label);
        }
        y
    }
}

#[cfg(test)]
mod tests;
