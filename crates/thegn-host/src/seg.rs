//! The seg/line-spec layer: chrome rows as colored segment lists, rendered
//! into a `Surface` rect with left/right alignment, truncation, and padding —
//! the Rust translation of the design mockup's `S()/fit()/{l,r}` model.
//!
//! A [`Line`] fits to exactly `w` cells: the right side wins space, the left
//! truncates with a ghost `…`, and padding (plus any seg without an explicit
//! bg) is painted in the line's pad background — so a tinted row colors its
//! whole width with one call.
//!
//! Segment fitting uses `Seg::width`'s display-cell count, and partial segments
//! are clipped on grapheme boundaries by `take_cols`. `seg()` sanitizes
//! terminal controls before either calculation. Padding uses saturating
//! subtraction as a safeguard if a width difference still occurs. The viz
//! primitives (blocks, braille, box drawing) are width-1.
#![allow(dead_code)] // the full mockup style vocabulary (italic/strike/Rgb/underline) — kept whole even where chrome hasn't adopted a token yet

use finl_unicode::grapheme_clusters::Graphemes;
use termwiz::cell::{Cell, CellAttributes, Intensity, Underline};
use termwiz::color::{ColorAttribute, SrgbaTuple};
use termwiz::surface::{Change, Position, Surface};
use unicode_width::UnicodeWidthStr;

use crate::chrome::{self, S};
use crate::compositor::Rect;
use thegn_core::termcaps::ColorDepth;
use thegn_core::theme::{self, OwnerRole, Palette, RampId, SeriesRole, StateRole, StyleToken};

/// Whether the outer terminal renders curly underlines; when false, [`Under::Curly`]
/// degrades to a single underline at draw time so the surface never holds an
/// attribute the wire can't express. Installed at startup by the renderer.
static UNDERCURL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_undercurl_supported(on: bool) {
    UNDERCURL.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn undercurl_supported() -> bool {
    UNDERCURL.load(std::sync::atomic::Ordering::Relaxed)
}

/// A resolvable color token. Resolution reads the live palette once per line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Tok {
    /// A palette slot (the chrome vocabulary).
    Slot(S),
    /// One of the eight semantic hues.
    Hue(theme::Hue),
    /// Heat-ramp level 0..=4.
    Heat(u8),
    /// The accent selection-row tint (mockup x-sel).
    SelAccent,
    /// A hue-tinted selection row at `percent` alpha (mockup x-selm/x-selr).
    Sel(theme::Hue, u8),
    /// An explicit color — escape hatch for precomputed blends.
    Rgb(u8, u8, u8),
    /// An already-resolved termwiz color (bridges legacy color-returning code).
    Attr(ColorAttribute),
    Ramp(RampId, u8),
    Series(SeriesRole),
    State(StateRole),
    Owner(OwnerRole),
}

impl Tok {
    /// Resolve palette-backed tokens to portable sRGB bytes.
    ///
    /// Semantic palette colors stay in sRGB at every depth. Ramp tokens use
    /// the palette's depth policy, including the three ANSI16 bands. The
    /// terminal adapter below converts the result to a termwiz color; wire
    /// quantization remains in `wire`.
    pub fn resolve_rgb(&self, p: &Palette, depth: ColorDepth) -> Option<(u8, u8, u8)> {
        let shared = match *self {
            Tok::Attr(_) => return None,
            Tok::Rgb(r, g, b) => return Some((r, g, b)),
            Tok::Slot(slot) => StyleToken::Slot(slot),
            Tok::Hue(hue) => StyleToken::Hue(hue),
            Tok::Heat(level) => StyleToken::Heat(level),
            Tok::SelAccent => StyleToken::SelAccent,
            Tok::Sel(hue, percent) => StyleToken::Sel(hue, percent),
            Tok::Ramp(id, level) => StyleToken::Ramp(id, level),
            Tok::Series(role) => StyleToken::Series(role),
            Tok::State(role) => StyleToken::State(role),
            Tok::Owner(role) => StyleToken::Owner(role),
        };
        p.resolve_style(shared, depth)
    }

    /// Resolve against a borrowed palette (callers hold the lock once).
    pub fn resolve(&self, p: &Palette) -> ColorAttribute {
        match self {
            Tok::Attr(c) => *c,
            token => {
                let depth = if matches!(token, Tok::Ramp(..)) {
                    crate::caps::color_depth()
                } else {
                    ColorDepth::Truecolor
                };
                token
                    .resolve_rgb(p, depth)
                    .map(|(r, g, b)| rgb_color(r, g, b))
                    .unwrap_or(ColorAttribute::Default)
            }
        }
    }
}

fn rgb_color(r: u8, g: u8, b: u8) -> ColorAttribute {
    ColorAttribute::TrueColorWithDefaultFallback(SrgbaTuple(
        r as f32 / 255.0,
        g as f32 / 255.0,
        b as f32 / 255.0,
        1.0,
    ))
}

/// Compact token for grid cells. `INHERIT` means the emitter's panel background.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StyleTok(u16);

impl StyleTok {
    pub const INHERIT: Self = Self(u16::MAX);
    pub const fn from_raw(raw: u16) -> Self {
        Self(raw)
    }
    pub const fn raw(self) -> u16 {
        self.0
    }

    pub fn from_tok(tok: Tok) -> Option<Self> {
        let pair = match tok {
            Tok::Slot(s) => (1, crate::chrome::S::ALL.iter().position(|v| *v == s)?),
            Tok::Hue(h) => (2, theme::Hue::ALL.iter().position(|v| *v == h)?),
            Tok::Heat(v) => (3, usize::from(v.min(4))),
            Tok::SelAccent => (4, 0),
            Tok::Ramp(id, v) => (
                5,
                RampId::ALL.iter().position(|x| *x == id)? * 8 + usize::from(v.min(7)),
            ),
            Tok::Series(v) => (6, SeriesRole::ALL.iter().position(|x| *x == v)?),
            Tok::State(v) => (7, StateRole::ALL.iter().position(|x| *x == v)?),
            Tok::Owner(v) => (8, OwnerRole::ALL.iter().position(|x| *x == v)?),
            Tok::Sel(..) | Tok::Rgb(..) | Tok::Attr(..) => return None,
        };
        Some(Self(((pair.0 as u16) << 8) | pair.1 as u16))
    }

    pub fn tok(self) -> Option<Tok> {
        if self == Self::INHERIT {
            return None;
        }
        let tag = self.0 >> 8;
        let p = usize::from(self.0 & 0xff);
        Some(match tag {
            1 => Tok::Slot(*crate::chrome::S::ALL.get(p)?),
            2 => Tok::Hue(*theme::Hue::ALL.get(p)?),
            3 if p <= 4 => Tok::Heat(p as u8),
            4 if p == 0 => Tok::SelAccent,
            5 => Tok::Ramp(*RampId::ALL.get(p / 8)?, (p % 8) as u8),
            6 => Tok::Series(*SeriesRole::ALL.get(p)?),
            7 => Tok::State(*StateRole::ALL.get(p)?),
            8 => Tok::Owner(*OwnerRole::ALL.get(p)?),
            _ => return None,
        })
    }
}

const _: [(); 2] = [(); std::mem::size_of::<StyleTok>()];

/// Underline styling for a seg.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Under {
    #[default]
    None,
    Single,
    /// Curly underline in the seg's own fg color.
    Curly,
    /// Curly underline in a hue (the mockup's red/blue squiggles under
    /// normal-colored text).
    CurlyHue(theme::Hue),
}

/// One run of styled text within a line.
#[derive(Debug, Clone, PartialEq)]
pub struct Seg {
    pub text: String,
    pub fg: Tok,
    /// `None` inherits the line's pad background (the mockup's bgify
    /// semantics) — explicit bgs (chips, selection tints) opt out.
    pub bg: Option<Tok>,
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub under: Under,
    /// This seg is a text field's caret: painting it also tells
    /// `crate::caret` to park the real hardware cursor on the cell it lands
    /// on. Set by [`caret()`] or [`Seg::into_caret`]; see [`caret()`] for why.
    pub caret: bool,
}

/// The standard constructor: `seg(Tok::Slot(S::Dim), "text")`.
pub fn seg(fg: Tok, text: impl Into<String>) -> Seg {
    let text = text.into();
    let text = match crate::chrome_text::chrome_safe_text(&text) {
        std::borrow::Cow::Owned(clean) => clean,
        std::borrow::Cow::Borrowed(_) => text,
    };
    Seg {
        text,
        fg,
        bg: None,
        bold: false,
        italic: false,
        strike: false,
        under: Under::None,
        caret: false,
    }
}

/// Width termwiz assigns to a sanitized fill character when it paints it as a
/// grapheme cell.
pub(crate) fn fill_char_width(ch: char) -> usize {
    let sanitized = seg(Tok::Slot(S::Text), ch.to_string());
    Cell::new_grapheme(&sanitized.text, CellAttributes::default(), None).width()
}

/// The caret for a focused text field — the `▏` bar, plus a claim on the real
/// terminal cursor.
///
/// Use this instead of drawing the glyph by hand. Because the claim is recorded
/// by [`draw_line`] as it lays the line out, the cursor lands wherever the bar
/// actually ended up: no second copy of the field's geometry to keep in sync,
/// and a caret clipped off the right edge simply records nothing (the cursor
/// hides, which is the safe direction). Fields that draw their own glyph get a
/// bar with no cursor behind it, so `crate::caret_ratchet_tests` fails the build
/// on new ones.
pub fn caret() -> Seg {
    seg(Tok::Slot(S::Accent), "\u{258f}").into_caret()
}

/// `n` spaces with inherited background.
pub fn sp(n: usize) -> Seg {
    seg(Tok::Slot(S::Text), " ".repeat(n))
}

impl Seg {
    pub fn bold(mut self) -> Seg {
        self.bold = true;
        self
    }
    pub fn italic(mut self) -> Seg {
        self.italic = true;
        self
    }
    pub fn strike(mut self) -> Seg {
        self.strike = true;
        self
    }
    pub fn under(mut self, u: Under) -> Seg {
        self.under = u;
        self
    }
    pub fn bg(mut self, bg: Tok) -> Seg {
        self.bg = Some(bg);
        self
    }

    /// Mark this seg as a text field's caret — the builder form of [`caret()`],
    /// for the fields that draw a different glyph (the search prompt's block).
    /// Claims the real hardware cursor on whatever cell the seg lands on.
    pub fn into_caret(mut self) -> Seg {
        self.caret = true;
        self
    }

    /// An inverse chip: bold chip-fg text on a filled token background —
    /// `Seg::chip(Tok::Slot(S::Accent), " N ")` (mockup x-inv*).
    ///
    /// Note: `chip_fg` is near-`bg0`, so this only reads on a *bright* token
    /// (accent or a semantic hue). For a chip on a dark surface (a keycap, a
    /// badge) use [`Seg::key`] — `chip` there is dark-on-dark and unreadable.
    pub fn chip(bg: Tok, text: impl Into<String>) -> Seg {
        seg(Tok::Slot(S::ChipFg), text).bg(bg).bold()
    }

    /// A neutral "keycap" chip for dark surfaces: legible bright text on the
    /// raised surface. The counterpart to [`Seg::chip`] for key hints and
    /// badges, where the inverse chip's near-black `chip_fg` would vanish into
    /// the dark `raise` fill.
    pub fn key(text: impl Into<String>) -> Seg {
        seg(Tok::Slot(S::Text), text).bg(Tok::Slot(S::Raise)).bold()
    }

    pub(crate) fn width(&self) -> usize {
        thegn_core::ui_text::text_cells(&self.text)
    }
}

/// Return the longest prefix of `s` whose display width is `<= max`, never
/// splitting a wide glyph across the boundary. The returned width is therefore
/// `<= max` and may be one cell short when a 2-wide glyph straddles the edge
/// (the caller pads the gap). Ambiguous-width glyphs count as 1, matching most
/// terminals.
pub(crate) fn take_cols(s: &str, max: usize) -> &str {
    let mut used = 0usize;
    let mut start = 0;
    for grapheme in Graphemes::new(s) {
        let w = UnicodeWidthStr::width(grapheme);
        if used + w > max {
            return &s[..start];
        }
        used += w;
        start += grapheme.len();
    }
    s
}

/// A row spec, fitted to exactly `w` cells by [`draw_line`].
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Line {
    /// An empty row (pure pad background).
    #[default]
    Blank,
    /// Left-aligned segments.
    Segs(Vec<Seg>),
    /// Left and right clusters; right wins space, left truncates.
    Split { l: Vec<Seg>, r: Vec<Seg> },
    /// [`Line::Split`], but the left cluster is guaranteed `min_l` columns
    /// (up to its natural width) before the right cluster takes the rest.
    /// For rows whose left side is their identity (a sidebar worktree's
    /// name): plain `Split`'s right-wins rule lets a badge-heavy right
    /// cluster erase the name entirely.
    SplitMinLeft {
        l: Vec<Seg>,
        r: Vec<Seg>,
        min_l: usize,
    },
    /// A horizontal rule: `ch` repeated to fill the width in display cells.
    Fill { ch: char, fg: Tok },
}

impl Line {
    pub fn segs(segs: impl Into<Vec<Seg>>) -> Line {
        Line::Segs(segs.into())
    }
    pub fn split(l: impl Into<Vec<Seg>>, r: impl Into<Vec<Seg>>) -> Line {
        Line::Split {
            l: l.into(),
            r: r.into(),
        }
    }
}

/// Total cell width of a seg run.
pub fn seg_width(segs: &[Seg]) -> usize {
    segs.iter().map(Seg::width).sum()
}

/// Display width of a plain string in terminal cells (`unicode-width`) — the
/// width-correct replacement for `chars().count()` at layout sites that pad or
/// align columns. A CJK glyph counts 2, a combining mark 0.
pub(crate) fn cells(s: &str) -> usize {
    thegn_core::ui_text::text_cells(s)
}

/// Clip a plain string to at most `max` display cells, appending a trailing `…`
/// when it overflows. Cell math is display width (`unicode-width`): a wide glyph
/// that would straddle the boundary is dropped whole, never split, so the result
/// never exceeds `max` columns. Returns empty when `max` can't fit a char plus
/// the ellipsis. The shared, width-correct replacement for the char-count clips
/// that used to live in the panel/detail chrome.
pub(crate) fn clip_end(s: &str, max: usize) -> String {
    if cells(s) <= max {
        return s.to_string();
    }
    if max < 2 {
        return String::new();
    }
    // Reserve one cell for the ellipsis, then take whole grapheme clusters,
    // measured the way `cells` measures them, until the next would exceed the
    // budget. Per-`char` widths count a control character as 0 (so the result
    // could exceed `max`) and split a ZWJ emoji mid-cluster.
    let mut out = take_cols(s, max - 1).to_string();
    out.push('…');
    out
}

/// Truncate a seg run to at most `max` cells, ending with a ghost ellipsis
/// when anything was cut (the mockup's cutSegs). The ellipsis comes from the
/// capability glyph table (`…`, or `...` under ASCII caps), so a truncated
/// line degrades with the rest of the chrome; when the fallback is wider than
/// the available space, the run hard-clips instead.
pub(crate) fn cut(segs: &[Seg], max: usize) -> Vec<Seg> {
    if max == 0 {
        return Vec::new();
    }
    if seg_width(segs) <= max {
        return segs.to_vec();
    }
    let ell = crate::caps::active_glyphs().ellipsis;
    let ell_seg = seg(Tok::Slot(S::Ghost), ell);
    let ell_w = ell_seg.width();
    // No room for the marker itself (e.g. "..." into 2 cells): hard-clip.
    let keep = if ell_w >= max { max } else { max - ell_w };
    let mut out = Vec::new();
    let mut used = 0usize;
    for s in segs {
        let w = s.width();
        if used + w <= keep {
            out.push(s.clone());
            used += w;
            continue;
        }
        let room = keep - used;
        if room > 0 {
            let mut clipped = s.clone();
            clipped.text = take_cols(&s.text, room).to_string();
            out.push(clipped);
        }
        if ell_w < max {
            out.push(ell_seg);
        }
        return out;
    }
    out
}

/// Flow a seg run into physical lines no wider than `width` display cells,
/// wrapping (rather than truncating) long content. The first line starts at
/// column 0; every continuation line is prefixed with `sp(cont_indent)` spaces
/// (a hanging indent) so wrapped text aligns under the item's primary text
/// rather than the leading gutter. Breaks on ASCII spaces where a word fits; a
/// single token wider than the line body is hard-split on a display-width
/// boundary (never mid-wide-glyph) via [`take_cols`]. Each seg's fg/bg/style is
/// preserved across splits. A grapheme wider than the entire line body is
/// skipped so wrapping can continue without exceeding the requested width.
/// Always returns at least one line.
pub(crate) fn wrap(segs: &[Seg], width: usize, cont_indent: usize) -> Vec<Vec<Seg>> {
    if width == 0 {
        return vec![Vec::new()];
    }
    let indent = cont_indent.min(width - 1);
    let mut lines: Vec<Vec<Seg>> = Vec::new();
    let mut cur: Vec<Seg> = Vec::new();
    let mut cur_w = 0usize; // display width of `cur`, including any indent
    let mut line_indent = 0usize; // the current line's hanging indent (0 on line 0)

    // Close the current line and seed a fresh continuation line.
    macro_rules! break_line {
        () => {{
            lines.push(std::mem::take(&mut cur));
            line_indent = indent;
            cur_w = indent;
            if indent > 0 {
                cur.push(sp(indent));
            }
        }};
    }

    for s in segs {
        if s.text.is_empty() {
            continue;
        }
        // Walk atoms: alternating runs of spaces and non-spaces, preserving the
        // item's own leading gutter (spaces are dropped only when they would
        // lead a wrapped continuation line).
        for (is_space, atom) in atoms(&s.text) {
            if is_space {
                // Drop spaces that would lead a continuation line (the hanging
                // indent stands in for them); keep the gutter on line 0.
                if !lines.is_empty() && cur_w == line_indent {
                    continue;
                }
                let room = width.saturating_sub(cur_w);
                let take = atom.len().min(room); // spaces are 1 byte / 1 cell
                if take > 0 {
                    cur.push(seg_like(s, &atom[..take]));
                    cur_w += take;
                }
                continue;
            }
            // A word (non-space run).
            let ww = atom.width();
            if ww <= width.saturating_sub(cur_w) {
                cur.push(seg_like(s, atom));
                cur_w += ww;
                continue;
            }
            // Doesn't fit here. If the whole word fits on a fresh continuation
            // line, move it down intact (word wrap).
            if ww <= width.saturating_sub(indent) && cur_w > line_indent {
                break_line!();
                cur.push(seg_like(s, atom));
                cur_w += ww;
                continue;
            }
            // A token wider than the line body: hard-split, filling the current
            // line's remaining room first, then across continuation lines.
            let mut rest = atom;
            loop {
                let room = width.saturating_sub(cur_w);
                let chunk = take_cols(rest, room);
                if chunk.is_empty() {
                    if cur_w <= line_indent {
                        // Even a fresh line's body cannot seat this grapheme
                        // (a 2-wide glyph into a 1-cell body). Skip it and
                        // continue with the next grapheme; breaking again would
                        // loop forever, growing `lines` without bound.
                        let skip = Graphemes::new(rest).next().map_or(rest.len(), str::len);
                        rest = &rest[skip..];
                        if rest.is_empty() {
                            break;
                        }
                        continue;
                    }
                    // No room for even one cell (a 2-wide glyph with 1 left);
                    // break to a fresh line and retry.
                    break_line!();
                    continue;
                }
                cur.push(seg_like(s, chunk));
                cur_w += chunk.width();
                rest = &rest[chunk.len()..];
                if rest.is_empty() {
                    break;
                }
                break_line!();
            }
        }
    }
    // Flush the final line. Suppress a trailing pure-indent line, but always
    // return at least one line.
    if cur_w > line_indent || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Clone `s` with replacement text, preserving all styling.
fn seg_like(s: &Seg, text: &str) -> Seg {
    let mut c = s.clone();
    c.text = text.to_string();
    c
}

/// Split `s` into maximal alternating runs of spaces / non-spaces, yielding
/// `(is_space, run)`. ASCII space is the only separator.
fn atoms(s: &str) -> Vec<(bool, &str)> {
    let mut out: Vec<(bool, &str)> = Vec::new();
    let mut start = 0usize;
    let mut prev: Option<bool> = None;
    for (i, ch) in s.char_indices() {
        let is_space = ch == ' ';
        if let Some(p) = prev
            && p != is_space
        {
            out.push((p, &s[start..i]));
            start = i;
        }
        prev = Some(is_space);
    }
    if let Some(p) = prev {
        out.push((p, &s[start..]));
    }
    out
}

fn attrs_for(s: &Seg, p: &Palette, pad_bg: Tok) -> CellAttributes {
    let mut a = CellAttributes::default();
    a.set_foreground(s.fg.resolve(p));
    a.set_background(s.bg.unwrap_or(pad_bg).resolve(p));
    if s.bold {
        a.set_intensity(Intensity::Bold);
    }
    if s.italic {
        a.set_italic(true);
    }
    if s.strike {
        a.set_strikethrough(true);
    }
    match s.under {
        Under::None => {}
        Under::Single => {
            a.set_underline(Underline::Single);
        }
        Under::Curly => {
            a.set_underline(if undercurl_supported() {
                Underline::Curly
            } else {
                Underline::Single
            });
        }
        Under::CurlyHue(h) => {
            a.set_underline(if undercurl_supported() {
                Underline::Curly
            } else {
                Underline::Single
            });
            a.set_underline_color(chrome::theme_color(p.hue(h)));
        }
    }
    a
}

fn emit(surface: &mut Surface, x: usize, y: usize, segs: &[Seg], p: &Palette, pad_bg: Tok) {
    surface.add_change(Change::CursorPosition {
        x: Position::Absolute(x),
        y: Position::Absolute(y),
    });
    // Column the next seg starts at, so a caret seg can claim the exact cell it
    // is painted on after truncation and padding have had their say.
    let mut used = 0usize;
    for s in segs {
        if s.text.is_empty() {
            continue;
        }
        if s.caret {
            crate::caret::claim(x + used, y);
        }
        used += s.width();
        surface.add_change(Change::AllAttributes(attrs_for(s, p, pad_bg)));
        surface.add_change(Change::Text(s.text.clone()));
    }
    surface.add_change(Change::AllAttributes(CellAttributes::default()));
}

/// Render one line spec into exactly `w` cells at `(x, y)`. Padding and
/// bg-less segs are painted in `pad_bg`.
///
/// **The pad computations saturate.** `cut` measures segments through
/// `Seg::width` and clips a partial segment with `take_cols`, which counts
/// grapheme clusters using `UnicodeWidthStr`. `seg()` sanitizes terminal
/// controls before layout. Saturating padding remains a safeguard against any
/// difference between the layout and rendering width models.
pub fn draw_line(surface: &mut Surface, x: usize, y: usize, w: usize, line: &Line, pad_bg: Tok) {
    if w == 0 {
        return;
    }
    chrome::with_palette(|p| {
        let pad = |n: usize| sp(n);
        let fitted: Vec<Seg> = match line {
            Line::Blank => vec![pad(w)],
            Line::Fill { ch, fg } => {
                let ch_width = fill_char_width(*ch);
                match w.checked_div(ch_width) {
                    None => vec![pad(w)],
                    Some(count) => {
                        let mut text = ch.to_string().repeat(count);
                        text.push_str(&" ".repeat(w % ch_width));
                        vec![seg(*fg, text)]
                    }
                }
            }
            Line::Segs(l) => {
                let l = cut(l, w);
                let used = seg_width(&l);
                let mut v = l;
                v.push(pad(w.saturating_sub(used)));
                v
            }
            Line::Split { l, r } => {
                let r = cut(r, w);
                let rl = seg_width(&r);
                let avail = w.saturating_sub(rl + if rl > 0 { 1 } else { 0 });
                let l = cut(l, avail);
                let ll = seg_width(&l);
                let mut v = l;
                v.push(pad(w.saturating_sub(ll + rl)));
                v.extend(r);
                v
            }
            Line::SplitMinLeft { l, r, min_l } => {
                // Reserve the left cluster's share FIRST (its natural width,
                // capped at `min_l`), then let the right cluster truncate
                // into whatever remains — the inverse of `Split`'s rule.
                let reserve = seg_width(l).min(*min_l).min(w);
                let r = cut(
                    r,
                    w.saturating_sub(reserve + if reserve > 0 { 1 } else { 0 }),
                );
                let rl = seg_width(&r);
                let avail = w.saturating_sub(rl + if rl > 0 { 1 } else { 0 });
                let l = cut(l, avail);
                let ll = seg_width(&l);
                let mut v = l;
                v.push(pad(w.saturating_sub(ll + rl)));
                v.extend(r);
                v
            }
        };
        emit(surface, x, y, &fitted, p, pad_bg);
    });
}

/// Render a stack of lines into `rect`, one per row; missing rows are blank.
/// Lines beyond the rect's height are dropped.
pub fn draw_lines(surface: &mut Surface, rect: Rect, lines: &[Line], pad_bg: Tok) {
    for row in 0..rect.rows {
        let line = lines.get(row).unwrap_or(&Line::Blank);
        draw_line(surface, rect.x, rect.y + row, rect.cols, line, pad_bg);
    }
}

/// Test-only legibility scanner: walk a rendered surface and return every
/// *text* cell whose foreground/background contrast (WCAG, via
/// [`thegn_core::theme::contrast_ratio`]) falls below `min`, as
/// `(x, y, glyph, ratio)`.
///
/// Decorative glyphs — spaces, box-drawing, block/shade elements, braille
/// (spinners), arrows, and a few geometric markers — are exempt: the contract
/// is "readable text is readable", not "every separator meets body-text
/// contrast". Cells whose colors don't resolve to truecolor (terminal
/// defaults) are skipped; all chrome tokens resolve to truecolor.
#[cfg(test)]
pub(crate) fn text_contrast_violations(
    surface: &mut Surface,
    min: f32,
) -> Vec<(usize, usize, String, f32)> {
    fn rgb(c: ColorAttribute) -> Option<String> {
        match c {
            ColorAttribute::TrueColorWithDefaultFallback(t)
            | ColorAttribute::TrueColorWithPaletteFallback(t, _) => Some(format!(
                "{};{};{}",
                (t.0 * 255.0).round() as u8,
                (t.1 * 255.0).round() as u8,
                (t.2 * 255.0).round() as u8,
            )),
            _ => None,
        }
    }
    fn decorative(s: &str) -> bool {
        !s.is_empty()
            && s.chars().all(|c| {
                c.is_whitespace()
                    || ('\u{2190}'..='\u{21FF}').contains(&c) // arrows
                    || ('\u{2500}'..='\u{259F}').contains(&c) // box drawing + blocks/shades
                    || ('\u{25A0}'..='\u{25FF}').contains(&c) // geometric shapes (● ○ ◆ ◈)
                    || ('\u{2800}'..='\u{28FF}').contains(&c) // braille (spinners)
                    || matches!(c, '·' | '•' | '…' | '±' | '↵')
            })
    }
    let mut out = Vec::new();
    for (y, row) in surface.screen_cells().iter().enumerate() {
        for (x, cell) in row.iter().enumerate() {
            let glyph = cell.str();
            if decorative(glyph) {
                continue;
            }
            let (Some(fg), Some(bg)) = (
                rgb(cell.attrs().foreground()),
                rgb(cell.attrs().background()),
            ) else {
                continue;
            };
            let r = theme::contrast_ratio(&fg, &bg);
            if r < min {
                out.push((x, y, glyph.to_string(), r));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_text(s: &mut Surface, y: usize) -> String {
        s.screen_cells()[y].iter().map(|c| c.str()).collect()
    }

    fn cell_attrs(s: &mut Surface, x: usize, y: usize) -> CellAttributes {
        s.screen_cells()[y][x].attrs().clone()
    }

    const PAD: Tok = Tok::Slot(S::Bg1);

    #[test]
    fn seg_keeps_clean_input_string_allocation() {
        let text = String::from("ordinary segment text");
        let allocation = text.as_ptr();

        let segment = seg(Tok::Slot(S::Text), text);

        assert_eq!(segment.text.as_ptr(), allocation);
    }

    #[test]
    fn clip_end_ascii_matches_char_count() {
        // Fits ⇒ unchanged.
        assert_eq!(clip_end("hello", 5), "hello");
        assert_eq!(clip_end("hi", 10), "hi");
        // Overflow ⇒ (max-1) chars + ellipsis, exactly `max` cells.
        assert_eq!(clip_end("hello world", 8), "hello w…");
        assert_eq!(clip_end("hello world", 8).chars().count(), 8);
        // No room for a char + ellipsis.
        assert_eq!(clip_end("hello", 1), "");
        assert_eq!(clip_end("hello", 0), "");
    }

    #[test]
    fn clip_end_never_splits_a_wide_glyph() {
        // 你好世界 = 8 cells. Budget 5 ⇒ ellipsis reserves 1, budget 4: two wide
        // glyphs (4 cells) fit, the third would overflow ⇒ dropped whole.
        let s = "\u{4f60}\u{597d}\u{4e16}\u{754c}";
        let clipped = clip_end(s, 5);
        assert_eq!(clipped, "\u{4f60}\u{597d}…");
        // The result never exceeds the budget in display cells.
        assert!(UnicodeWidthStr::width(clipped.as_str()) <= 5);
        // An odd budget that can't seat the next wide glyph underfills by one
        // rather than splitting it.
        let clipped2 = clip_end(s, 4); // budget 3 → one wide glyph (2) + ellipsis
        assert_eq!(clipped2, "\u{4f60}…");
        assert!(UnicodeWidthStr::width(clipped2.as_str()) <= 4);
    }

    #[test]
    fn clip_end_wide_string_that_fits_is_unchanged() {
        let s = "\u{4f60}\u{597d}"; // 4 cells
        assert_eq!(clip_end(s, 4), s);
        assert_eq!(clip_end(s, 10), s);
    }

    /// A long run containing controls is sanitized and clips without aborting.
    #[test]
    fn a_sanitized_control_char_run_clips_without_panicking() {
        let mut s = Surface::new(20, 3);
        let text = format!("{}\u{1b}\u{7}\r\n{}", "x".repeat(40), "y".repeat(40));
        draw_line(
            &mut s,
            0,
            0,
            20,
            &Line::segs(vec![seg(Tok::Slot(S::Text), text.clone())]),
            Tok::Slot(S::Panel),
        );
        draw_line(
            &mut s,
            0,
            1,
            20,
            &Line::split(
                vec![seg(Tok::Slot(S::Text), text.clone())],
                vec![seg(Tok::Slot(S::Text), text.clone())],
            ),
            Tok::Slot(S::Panel),
        );
        draw_line(
            &mut s,
            0,
            2,
            20,
            &Line::SplitMinLeft {
                l: vec![seg(Tok::Slot(S::Text), text.clone())],
                r: vec![seg(Tok::Slot(S::Text), text)],
                min_l: 8,
            },
            Tok::Slot(S::Panel),
        );
    }

    #[test]
    fn take_cols_counts_display_width() {
        // ASCII: one column per char.
        assert_eq!(take_cols("hello", 3), "hel");
        // Wide glyphs (CJK) advance two columns each.
        assert_eq!(take_cols("\u{4f60}\u{597d}", 4), "\u{4f60}\u{597d}"); // 你好 = 4 cols
        assert_eq!(take_cols("\u{4f60}\u{597d}", 3), "\u{4f60}"); // only 你 fits in 3
        // A wide glyph straddling the boundary is dropped, not split.
        assert_eq!(take_cols("\u{4f60}\u{597d}", 2), "\u{4f60}");
        assert_eq!(take_cols("\u{4f60}\u{597d}", 1), ""); // 你 needs 2, won't split
        assert_eq!(take_cols("👩‍💻x", 2), "👩‍💻");
    }

    #[test]
    fn seg_width_is_display_width() {
        assert_eq!(seg(Tok::Slot(S::Text), "ab").width(), 2);
        assert_eq!(seg(Tok::Slot(S::Text), "\u{4f60}\u{597d}").width(), 4);
    }

    fn line_text(l: &[Seg]) -> String {
        l.iter().map(|s| s.text.clone()).collect()
    }

    #[test]
    fn wrap_flows_ascii_on_word_boundaries() {
        let t = Tok::Slot(S::Text);
        let lines = wrap(&[seg(t, "aaaa bbbb cccc")], 9, 2);
        // Each physical line fits the width.
        for l in &lines {
            assert!(seg_width(l) <= 9, "{:?}", line_text(l));
        }
        // First line has no indent, breaks on the space; continuation carries 2.
        assert_eq!(line_text(&lines[0]), "aaaa bbbb");
        assert!(lines.len() >= 2);
        assert!(
            line_text(&lines[1]).starts_with("  "),
            "continuation indent: {:?}",
            line_text(&lines[1])
        );
    }

    #[test]
    fn wrap_hard_splits_long_unbroken_token() {
        let t = Tok::Slot(S::Text);
        let path = "src/averylongpath/no/spaces/here.rs";
        let lines = wrap(&[seg(t, path)], 10, 4);
        assert!(lines.len() >= 2);
        for l in &lines {
            assert!(seg_width(l) <= 10, "{:?}", line_text(l));
        }
        // First line no indent; continuations start with 4 spaces.
        assert!(!line_text(&lines[0]).starts_with(' '));
        for l in &lines[1..] {
            assert!(line_text(l).starts_with("    "), "{:?}", line_text(l));
        }
        // Reassembling (stripping the hanging indent) recovers the path.
        let joined: String = lines
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let s = line_text(l);
                if i == 0 { s } else { s[4..].to_string() }
            })
            .collect();
        assert_eq!(joined, path);
    }

    #[test]
    fn wrap_never_splits_a_wide_glyph() {
        let t = Tok::Slot(S::Text);
        // 你好世界 — each glyph is 2 cols; wrap at an odd width to force a straddle.
        let lines = wrap(&[seg(t, "\u{4f60}\u{597d}\u{4e16}\u{754c}")], 3, 0);
        for l in &lines {
            assert!(seg_width(l) <= 3, "{:?}", line_text(l));
            // No line ends mid-glyph: every glyph is whole (2 cols) so the text
            // reconstructs exactly.
        }
        let joined: String = lines.iter().map(|l| line_text(l)).collect();
        assert_eq!(joined, "\u{4f60}\u{597d}\u{4e16}\u{754c}");
    }

    #[test]
    fn wrap_handles_empty_and_degenerate_inputs() {
        let t = Tok::Slot(S::Text);
        assert_eq!(wrap(&[], 10, 4), vec![Vec::<Seg>::new()]);
        assert_eq!(wrap(&[seg(t, "x")], 0, 0), vec![Vec::<Seg>::new()]);
        // cont_indent >= width is clamped, no panic, body stays >= 1 cell.
        let lines = wrap(&[seg(t, "abcdef")], 3, 9);
        for l in &lines {
            assert!(seg_width(l) <= 3);
        }
    }

    /// A body narrower than one wide glyph used to break lines forever
    /// (`take_cols` returned empty on every fresh line), hanging the render
    /// thread and growing memory without bound. The subprocess bounds that
    /// failure mode and is killed and reaped if wrapping stops making progress.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test-only: waits on a short-lived test child, never on the event loop"
    )]
    fn wrap_terminates_when_a_wide_glyph_cannot_fit_the_body() {
        const CHILD: &str = "THEGN_WRAP_TERMINATION_CHILD";
        let t = Tok::Slot(S::Text);
        if std::env::var_os(CHILD).is_some() {
            let narrow = wrap(&[seg(t, "a\u{4f60}b")], 1, 0);
            let indented = wrap(&[seg(t, "abc \u{4f60}x")], 3, 2);
            for line in &narrow {
                assert!(seg_width(line) <= 1, "{:?}", line_text(line));
            }
            for line in &indented {
                assert!(seg_width(line) <= 3, "{:?}", line_text(line));
            }
            let joined: String = narrow.iter().map(|line| line_text(line)).collect();
            assert_eq!(joined, "ab");
            let resumed: String = indented.iter().map(|line| line_text(line)).collect();
            assert_eq!(resumed, "abc  x");
            return;
        }

        let exe = std::env::current_exe().expect("test executable path");
        let mut child = std::process::Command::new(exe)
            .arg("--exact")
            .arg("seg::tests::wrap_terminates_when_a_wide_glyph_cannot_fit_the_body")
            .arg("--nocapture")
            .env(CHILD, "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn bounded wrap regression subprocess");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().expect("poll wrap subprocess") {
                assert!(status.success(), "wrap regression subprocess failed");
                break;
            }
            if std::time::Instant::now() >= deadline {
                if let Err(error) = child.kill() {
                    assert_eq!(
                        error.kind(),
                        std::io::ErrorKind::InvalidInput,
                        "kill stuck wrap subprocess: {error}"
                    );
                }
                child.wait().expect("reap stuck wrap subprocess");
                panic!("wrap must terminate within five seconds");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// `clip_end` measures what it keeps the same way it measured the
    /// input: control characters count, and a ZWJ cluster stays whole.
    #[test]
    fn clip_end_counts_controls_and_keeps_clusters_whole() {
        let controls = clip_end("\u{1}\u{1}\u{1}abcdef", 4);
        assert!(
            cells(&controls) <= 4,
            "{controls:?} is {} cells",
            cells(&controls)
        );
        let emoji = "\u{1F469}\u{200D}\u{1F4BB}\u{1F469}\u{200D}\u{1F4BB}abc";
        assert_eq!(clip_end(emoji, 4), "\u{1F469}\u{200D}\u{1F4BB}…");
    }

    #[test]
    fn wrap_preserves_style_across_splits() {
        let lines = wrap(&[seg(Tok::Slot(S::Accent), "alpha bravo").bold()], 6, 0);
        assert!(lines.len() >= 2);
        for l in &lines {
            for s in l {
                if !s.text.trim().is_empty() {
                    assert_eq!(s.fg, Tok::Slot(S::Accent));
                    assert!(s.bold);
                }
            }
        }
    }

    #[test]
    fn wide_glyph_line_paints_exact_width() {
        // A 6-cell line holding "你好" (each glyph is 2 cols) + pad must place the
        // two wide glyphs at cols 0 and 2 (col 1/3 are continuation cells) and
        // pad cols 4–5 — i.e. exactly 6 cells, no overflow.
        let mut s = Surface::new(6, 1);
        let row = vec![seg(Tok::Slot(S::Text), "\u{4f60}\u{597d}")];
        assert_eq!(
            seg_width(&row),
            thegn_core::ui_text::text_cells("\u{4f60}\u{597d}")
        );
        let line = Line::Segs(row);
        draw_line(&mut s, 0, 0, 6, &line, PAD);
        let cells = s.screen_cells();
        assert_eq!(cells[0][0].str(), "\u{4f60}", "first wide glyph at col 0");
        assert_eq!(cells[0][2].str(), "\u{597d}", "second wide glyph at col 2");
        assert_eq!(cells[0][4].str(), " ", "pad after glyphs");
        assert_eq!(cells[0][5].str(), " ", "pad fills to width");
    }

    #[test]
    fn blank_line_fills_width() {
        let mut s = Surface::new(8, 1);
        draw_line(&mut s, 0, 0, 8, &Line::Blank, PAD);
        assert_eq!(row_text(&mut s, 0), "        ");
    }

    #[test]
    fn fill_line_repeats_rule_char() {
        let mut s = Surface::new(6, 1);
        let line = Line::Fill {
            ch: '─',
            fg: Tok::Slot(S::Ghost3),
        };
        draw_line(&mut s, 0, 0, 6, &line, PAD);
        assert_eq!(row_text(&mut s, 0), "──────");
    }

    #[test]
    fn fill_line_wide_char_stays_within_width_and_pads_remainder() {
        let mut s = Surface::new(7, 1);
        let line = Line::Fill {
            ch: '\u{754c}',
            fg: Tok::Slot(S::Ghost3),
        };

        draw_line(&mut s, 0, 0, 5, &line, PAD);

        let cells = s.screen_cells();
        assert_eq!(cells[0][0].str(), "界");
        assert_eq!(cells[0][2].str(), "界");
        assert_eq!(cells[0][4].str(), " ", "odd remainder is padded");
        assert_eq!(cells[0][5].str(), " ", "fill does not overrun its width");
        assert_eq!(cells[0][6].str(), " ", "the following column is untouched");
    }

    #[test]
    fn fill_line_emoji_presentation_does_not_overwrite_adjacent_cell() {
        let mut s = Surface::new(4, 1);
        draw_line(
            &mut s,
            1,
            0,
            1,
            &Line::segs(vec![seg(Tok::Slot(S::Text), "x")]),
            PAD,
        );
        let line = Line::Fill {
            ch: '\u{1F1E6}',
            fg: Tok::Slot(S::Ghost3),
        };

        draw_line(&mut s, 0, 0, 1, &line, PAD);

        let cells = s.screen_cells();
        assert_eq!(cells[0][0].str(), " ", "the two-cell fill cannot fit");
        assert_eq!(cells[0][1].str(), "x", "the adjacent column survives");
    }

    #[test]
    fn contrast_scanner_flags_dark_on_dark_text_only() {
        // Readable text on a surface: clean.
        let mut ok = Surface::new(6, 1);
        draw_line(
            &mut ok,
            0,
            0,
            6,
            &Line::segs(vec![seg(Tok::Slot(S::Text), "hi")]),
            Tok::Slot(S::Panel),
        );
        assert!(text_contrast_violations(&mut ok, 3.0).is_empty());

        // Near-black chip text on the dark `raise` surface — the modal bug.
        let mut bad = Surface::new(6, 1);
        draw_line(
            &mut bad,
            0,
            0,
            6,
            &Line::segs(vec![Seg::chip(Tok::Slot(S::Raise), "no")]),
            Tok::Slot(S::Panel),
        );
        let v = text_contrast_violations(&mut bad, 3.0);
        assert_eq!(v.len(), 2, "both glyph cells should be flagged: {v:?}");

        // A box-drawing rule at the same low contrast is decorative — exempt.
        let mut rule = Surface::new(6, 1);
        draw_line(
            &mut rule,
            0,
            0,
            6,
            &Line::Fill {
                ch: '─',
                fg: Tok::Slot(S::Raise),
            },
            Tok::Slot(S::Panel),
        );
        assert!(text_contrast_violations(&mut rule, 3.0).is_empty());
    }

    #[test]
    fn segs_left_aligned_and_padded() {
        let mut s = Surface::new(10, 1);
        let line = Line::segs(vec![
            seg(Tok::Slot(S::Text), "ab"),
            seg(Tok::Slot(S::Dim), "cd"),
        ]);
        draw_line(&mut s, 0, 0, 10, &line, PAD);
        assert_eq!(row_text(&mut s, 0), "abcd      ");
    }

    #[test]
    fn split_right_aligns_and_left_truncates_with_ellipsis() {
        let mut s = Surface::new(12, 1);
        let line = Line::split(
            vec![seg(Tok::Slot(S::Text), "left-side-too-long")],
            vec![seg(Tok::Slot(S::Dim), "RR")],
        );
        draw_line(&mut s, 0, 0, 12, &line, PAD);
        // 12 cells: right "RR" + 1-space gap → 9 for left → 8 chars + "…".
        assert_eq!(row_text(&mut s, 0), "left-sid… RR");
    }

    #[test]
    fn split_right_wins_space() {
        let mut s = Surface::new(6, 1);
        let line = Line::split(
            vec![seg(Tok::Slot(S::Text), "abcdef")],
            vec![seg(Tok::Slot(S::Dim), "wide-right")],
        );
        draw_line(&mut s, 0, 0, 6, &line, PAD);
        // Right truncates to 6 ("wide-…"), left gets nothing.
        assert_eq!(row_text(&mut s, 0), "wide-…");
    }

    #[test]
    fn exact_fit_keeps_all_text() {
        let mut s = Surface::new(7, 1);
        let line = Line::split(
            vec![seg(Tok::Slot(S::Text), "ab")],
            vec![seg(Tok::Slot(S::Dim), "cdef")],
        );
        draw_line(&mut s, 0, 0, 7, &line, PAD);
        assert_eq!(row_text(&mut s, 0), "ab cdef");
    }

    #[test]
    fn pad_bg_paints_padding_and_bgless_segs() {
        let mut s = Surface::new(6, 1);
        let line = Line::segs(vec![
            seg(Tok::Slot(S::Text), "a"),
            Seg::chip(Tok::Slot(S::Accent), "C"),
        ]);
        draw_line(&mut s, 0, 0, 6, &line, Tok::Rgb(1, 2, 3));
        let pad_attr = cell_attrs(&mut s, 5, 0);
        let a_attr = cell_attrs(&mut s, 0, 0);
        let chip_attr = cell_attrs(&mut s, 1, 0);
        // The bg-less seg and the padding share the pad bg.
        assert_eq!(a_attr.background(), pad_attr.background());
        // The chip carries its own bg.
        assert_ne!(chip_attr.background(), pad_attr.background());
        assert_eq!(chip_attr.intensity(), Intensity::Bold);
    }

    #[test]
    fn attribute_plumb_bold_italic_strike_under() {
        let mut s = Surface::new(8, 1);
        let line = Line::segs(vec![
            seg(Tok::Slot(S::Text), "b").bold(),
            seg(Tok::Slot(S::Text), "i").italic(),
            seg(Tok::Slot(S::Text), "s").strike(),
            seg(Tok::Slot(S::Text), "u").under(Under::Single),
            seg(Tok::Slot(S::Text), "c").under(Under::Curly),
            seg(Tok::Slot(S::Text), "h").under(Under::CurlyHue(theme::Hue::Red)),
        ]);
        draw_line(&mut s, 0, 0, 8, &line, PAD);
        assert_eq!(cell_attrs(&mut s, 0, 0).intensity(), Intensity::Bold);
        assert!(cell_attrs(&mut s, 1, 0).italic());
        assert!(cell_attrs(&mut s, 2, 0).strikethrough());
        assert_eq!(cell_attrs(&mut s, 3, 0).underline(), Underline::Single);
        assert_eq!(cell_attrs(&mut s, 4, 0).underline(), Underline::Curly);
        let h = cell_attrs(&mut s, 5, 0);
        assert_eq!(h.underline(), Underline::Curly);
        assert_ne!(h.underline_color(), ColorAttribute::Default);
        // Past the styled run, padding is back to plain.
        assert_eq!(cell_attrs(&mut s, 7, 0).intensity(), Intensity::Normal);
    }

    #[test]
    fn undercurl_degrades_when_unsupported() {
        set_undercurl_supported(false);
        let mut s = Surface::new(4, 1);
        let line = Line::segs(vec![
            seg(Tok::Slot(S::Text), "c").under(Under::Curly),
            seg(Tok::Slot(S::Text), "h").under(Under::CurlyHue(theme::Hue::Blue)),
        ]);
        draw_line(&mut s, 0, 0, 4, &line, PAD);
        assert_eq!(cell_attrs(&mut s, 0, 0).underline(), Underline::Single);
        assert_eq!(cell_attrs(&mut s, 1, 0).underline(), Underline::Single);
        set_undercurl_supported(true);
    }

    #[test]
    fn token_resolution_covers_every_variant() {
        chrome::with_palette(|p| {
            for tok in [
                Tok::Slot(S::Accent),
                Tok::Hue(theme::Hue::Magenta),
                Tok::Heat(3),
                Tok::SelAccent,
                Tok::Sel(theme::Hue::Red, 14),
                Tok::Rgb(9, 8, 7),
                Tok::Ramp(RampId::Util, 7),
                Tok::Series(SeriesRole::CpuUser),
                Tok::State(StateRole::Warn),
                Tok::Owner(OwnerRole::Pane),
            ] {
                assert_ne!(tok.resolve(p), ColorAttribute::Default, "{tok:?}");
            }
        });
    }

    #[test]
    fn token_rgb_resolution_uses_palette_and_ansi16_ramp_bands() {
        let palette = Palette {
            accent: "12;34;56".into(),
            ..Palette::default()
        };
        assert_eq!(
            Tok::Slot(S::Accent).resolve_rgb(&palette, ColorDepth::Truecolor),
            Some((12, 34, 56))
        );

        // Level 3 sits in the Normal band, whose ANSI16 color differs from the
        // ramp step (the top step and the Crit band share a color).
        let truecolor = Tok::Ramp(RampId::Util, 3).resolve_rgb(&palette, ColorDepth::Truecolor);
        let ansi16 = Tok::Ramp(RampId::Util, 3).resolve_rgb(&palette, ColorDepth::Ansi16);
        assert_eq!(
            ansi16,
            palette.resolve_ramp_level(RampId::Util, 3, ColorDepth::Ansi16)
        );
        assert_ne!(truecolor, ansi16);
    }

    #[test]
    fn draw_lines_fills_rect_and_drops_overflow() {
        let mut s = Surface::new(5, 3);
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 5,
            rows: 2,
        };
        let lines = vec![
            Line::segs(vec![seg(Tok::Slot(S::Text), "one")]),
            Line::segs(vec![seg(Tok::Slot(S::Text), "two")]),
            Line::segs(vec![seg(Tok::Slot(S::Text), "DROPPED")]),
        ];
        draw_lines(&mut s, rect, &lines, PAD);
        assert_eq!(row_text(&mut s, 0), "one  ");
        assert_eq!(row_text(&mut s, 1), "two  ");
        assert_eq!(row_text(&mut s, 2), "     "); // untouched row
    }

    #[test]
    fn zero_width_and_empty_inputs_never_panic() {
        let mut s = Surface::new(4, 1);
        draw_line(&mut s, 0, 0, 0, &Line::Blank, PAD);
        draw_line(&mut s, 0, 0, 4, &Line::segs(Vec::<Seg>::new()), PAD);
        draw_line(
            &mut s,
            0,
            0,
            1,
            &Line::split(
                vec![seg(Tok::Slot(S::Text), "abc")],
                vec![seg(Tok::Slot(S::Text), "def")],
            ),
            PAD,
        );
        assert_eq!(seg_width(&[]), 0);
        assert_eq!(cut(&[seg(Tok::Slot(S::Text), "abc")], 0), Vec::<Seg>::new());
    }

    #[test]
    fn chrome_safe_text_replaces_c0_c1_del_and_line_separators() {
        for code in (0x0000..=0x001f)
            .chain(std::iter::once(0x007f))
            .chain(0x0080..=0x009f)
            .chain([0x2028, 0x2029])
        {
            let ch = char::from_u32(code).expect("listed code point is valid");
            assert_eq!(
                crate::chrome_text::chrome_safe_text(&format!("a{ch}b")),
                "a\u{FFFD}b",
                "unexpected sanitization for U+{code:04X}"
            );
        }
    }

    #[test]
    fn seg_text_carries_no_control_characters() {
        let segment = seg(
            Tok::Slot(S::Text),
            "x\u{1b}]52;c;cGF5bG9hZA==\u{7}y\r\nz\u{9b}",
        );
        assert!(!segment.text.chars().any(char::is_control));
    }

    #[test]
    fn hostile_forge_title_is_sanitized_before_segment_width_is_measured() {
        let segment = seg(Tok::Slot(S::Text), "title\nforged\u{202e}");
        assert_eq!(segment.text, "title\u{FFFD}forged\u{FFFD}");
        assert_eq!(
            segment.width(),
            thegn_core::ui_text::text_cells(&segment.text)
        );
        assert_eq!(segment.width(), 13);
    }

    #[test]
    fn a_carriage_return_in_a_seg_cannot_repaint_the_line_start() {
        let mut surface = Surface::new(8, 1);
        let line = Line::segs(vec![
            seg(Tok::Slot(S::Text), "AB"),
            seg(Tok::Slot(S::Text), "\rZZ"),
        ]);

        draw_line(&mut surface, 0, 0, 8, &line, PAD);

        let rendered = row_text(&mut surface, 0);
        assert!(rendered.starts_with("AB"), "{rendered:?}");
        assert!(rendered.contains('\u{FFFD}'), "{rendered:?}");
    }

    #[test]
    fn chrome_safe_text_replaces_invisible_format_controls() {
        let segment = seg(Tok::Slot(S::Text), "a\u{200B}b\u{2060}c\u{FEFF}d\u{202E}e");
        assert_eq!(segment.text, "a\u{FFFD}b\u{FFFD}c\u{FFFD}d\u{FFFD}e");
    }

    #[test]
    fn chrome_safe_text_replaces_every_core_bidi_control() {
        for ch in [
            '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
            '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ] {
            let text = format!("a{ch}b");
            assert_eq!(
                crate::chrome_text::chrome_safe_text(&text),
                text.replace(ch, "\u{FFFD}"),
                "chrome policy diverged for U+{:04X}",
                ch as u32
            );
        }
    }

    #[test]
    fn chrome_safe_text_keeps_joiners_and_selectors_but_replaces_tags() {
        for text in [
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
            "\u{2764}\u{FE0F}",
            "می\u{200C}روم",
            "\u{05E9}\u{05DC}\u{05D5}\u{05DD}",
            "\u{4f60}\u{597d}",
        ] {
            assert_eq!(crate::chrome_text::chrome_safe_text(text), text);
        }
        assert_eq!(
            crate::chrome_text::chrome_safe_text(
                "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F}"
            ),
            "\u{1F3F4}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}"
        );
    }

    #[test]
    fn chrome_safe_text_borrows_clean_input() {
        assert!(matches!(
            crate::chrome_text::chrome_safe_text("plain ascii"),
            std::borrow::Cow::Borrowed(_)
        ));
    }
}

#[cfg(test)]
mod style_tok_tests {
    use super::*;

    #[test]
    fn every_packable_token_round_trips_and_unrepresentable_tokens_are_rejected() {
        let mut tokens = Vec::new();
        tokens.extend(crate::chrome::S::ALL.into_iter().map(Tok::Slot));
        tokens.extend(theme::Hue::ALL.into_iter().map(Tok::Hue));
        tokens.extend((0..=4).map(Tok::Heat));
        tokens.push(Tok::SelAccent);
        for ramp in RampId::ALL {
            tokens.extend((0..=7).map(|level| Tok::Ramp(ramp, level)));
        }
        tokens.extend(SeriesRole::ALL.into_iter().map(Tok::Series));
        tokens.extend(StateRole::ALL.into_iter().map(Tok::State));
        tokens.extend(OwnerRole::ALL.into_iter().map(Tok::Owner));
        for tok in tokens {
            assert_eq!(StyleTok::from_tok(tok).and_then(StyleTok::tok), Some(tok));
        }
        for tok in [
            Tok::Sel(theme::Hue::Red, 20),
            Tok::Rgb(1, 2, 3),
            Tok::Attr(ColorAttribute::Default),
        ] {
            assert!(StyleTok::from_tok(tok).is_none());
        }
        assert_eq!(std::mem::size_of::<StyleTok>(), 2);
    }
}
