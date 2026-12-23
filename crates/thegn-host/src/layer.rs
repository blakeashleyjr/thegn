//! Summoned-layer compositing: dim the backdrop, cast a shadow, paint a
//! boxed panel — the mockup's recipe ("1 dim backdrop · 2 paint panel ·
//! 3 cast shadow") for modals and the palette (the confirm dialog and the
//! command palette).
//!
//! Dimming and shadows work by cell replacement: read the composed cells back
//! from the scratch surface and re-emit them remapped, exactly how a real TUI
//! repaints. The remap is deterministic, so after the frame a layer opens,
//! damage tracking only re-emits cells whose backdrop actually changed.

use std::borrow::Cow;

use termwiz::cell::CellAttributes;
use termwiz::color::{ColorAttribute, SrgbaTuple};
use termwiz::surface::{Change, Position, Surface};

use crate::chrome::{self, S};
use crate::compositor::Rect;
use crate::seg::{self, Seg, Tok};

/// How much of a foreground color survives dimming.
const DIM_FG_KEEP: f32 = 0.35;
/// How much of an explicit background color survives dimming.
const DIM_BG_KEEP: f32 = 0.45;

fn parse_rgb(frag: &str) -> SrgbaTuple {
    let mut it = frag.split(';').filter_map(|s| s.trim().parse::<u8>().ok());
    match (it.next(), it.next(), it.next()) {
        (Some(r), Some(g), Some(b)) => {
            SrgbaTuple(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0)
        }
        _ => SrgbaTuple(0.0, 0.0, 0.0, 1.0),
    }
}

fn lerp(a: SrgbaTuple, b: SrgbaTuple, keep: f32) -> SrgbaTuple {
    // keep = how much of `a` survives over base `b`.
    SrgbaTuple(
        b.0 + (a.0 - b.0) * keep,
        b.1 + (a.1 - b.1) * keep,
        b.2 + (a.2 - b.2) * keep,
        1.0,
    )
}

fn truecolor(t: SrgbaTuple) -> ColorAttribute {
    ColorAttribute::TrueColorWithDefaultFallback(t)
}

/// Remap a foreground toward bg0. Non-truecolor cells (terminal default /
/// palette-indexed pane content) can't be lerped, so they collapse to the
/// ghost2 step of the ramp — total, deterministic.
fn dim_fg(c: ColorAttribute, bg0: SrgbaTuple, ghost2: SrgbaTuple) -> ColorAttribute {
    match c {
        ColorAttribute::TrueColorWithDefaultFallback(t)
        | ColorAttribute::TrueColorWithPaletteFallback(t, _) => {
            truecolor(lerp(t, bg0, DIM_FG_KEEP))
        }
        ColorAttribute::PaletteIndex(_) | ColorAttribute::Default => truecolor(ghost2),
    }
}

/// Remap a background toward bg0. Default/indexed backgrounds become bg0.
fn dim_bg(c: ColorAttribute, bg0: SrgbaTuple) -> ColorAttribute {
    match c {
        ColorAttribute::TrueColorWithDefaultFallback(t)
        | ColorAttribute::TrueColorWithPaletteFallback(t, _) => {
            truecolor(lerp(t, bg0, DIM_BG_KEEP))
        }
        ColorAttribute::PaletteIndex(_) | ColorAttribute::Default => truecolor(bg0),
    }
}

/// Whether `glyph` is a color-font emoji (the astral pictographic planes:
/// 💻 🌐 🚀 📁 📂 …). Terminals render these from a color emoji font that
/// ignores the SGR foreground, so the dim/shadow remap — which only recolors —
/// can't darken them; the icon shines at full brightness through the backdrop.
/// `repaint_rect` blanks these instead. Covers `U+1F000..=U+1FAFF`, any glyph
/// carrying the emoji presentation selector (VS16, `U+FE0F`), and the BMP
/// symbol blocks' emoji-presentation characters (✋ ✅ ⚡ ➕ ⭐ …), which
/// terminals draw two cells wide from the color font. The BMP symbols the
/// chrome draws as *monochrome* text (box-drawing, arrows, bullets/dots,
/// ✓ ✗ ⚠ ✉ …) are one cell wide, so they — and astral CJK ideographs — keep
/// dimming by color.
fn is_color_emoji(glyph: &str, width: usize) -> bool {
    let Some(first) = glyph.chars().next().map(|c| c as u32) else {
        return false;
    };
    matches!(first, 0x1F000..=0x1FAFF)
        || glyph.contains('\u{FE0F}')
        // U+2329/U+232A are wide CJK angle brackets, not emoji.
        || (width >= 2 && matches!(first, 0x2190..=0x2BFF) && !matches!(first, 0x2329 | 0x232A))
}

/// One row-run of repainted cells with shared attributes.
struct Run {
    x: usize,
    y: usize,
    text: String,
    attrs: CellAttributes,
}

fn flush_runs(surface: &mut Surface, runs: Vec<Run>) {
    for run in runs {
        surface.add_change(Change::CursorPosition {
            x: Position::Absolute(run.x),
            y: Position::Absolute(run.y),
        });
        surface.add_change(Change::AllAttributes(run.attrs));
        surface.add_change(Change::Text(run.text));
    }
    surface.add_change(Change::AllAttributes(CellAttributes::default()));
}

/// Repaint every cell in `rect` through `remap(fg, bg) -> (fg', bg')`,
/// keeping glyphs. Attributes other than color are dropped — the backdrop
/// reads as flat, faint structure.
fn repaint_rect(
    surface: &mut Surface,
    rect: Rect,
    remap: impl Fn(ColorAttribute, ColorAttribute) -> (ColorAttribute, ColorAttribute),
) {
    let mut runs: Vec<Run> = Vec::new();
    {
        let cells = surface.screen_cells();
        for y in rect.y..rect.y + rect.rows {
            let Some(row) = cells.get(y) else { break };
            let mut current: Option<Run> = None;
            let end = rect.x + rect.cols;
            let mut x = rect.x;
            while x < end {
                let Some(cell) = row.get(x) else { break };
                let (fg, bg) = remap(cell.attrs().foreground(), cell.attrs().background());
                // Advance by the glyph's display width, not one column, so a wide
                // glyph's blank continuation cell isn't re-emitted as an extra
                // space — that would shove the rest of the row one column right.
                // Clamp to the rect edge in case the rect bisects a wide glyph.
                let w = cell.width().max(1).min(end - x);
                let raw = cell.str();
                let glyph: Cow<str> = if is_color_emoji(raw, cell.width()) || cell.width() > w {
                    // Color emoji ignore the remapped fg (they'd stay bright), and
                    // a wide glyph clipped by the rect edge can't render in the
                    // room left — blank either to its width so the backdrop dims.
                    Cow::Owned(" ".repeat(w))
                } else if raw.is_empty() {
                    Cow::Borrowed(" ")
                } else {
                    Cow::Borrowed(raw)
                };
                match &mut current {
                    // Run attributes are always default plus the two remapped
                    // colors below; compare those colors before allocating the
                    // truecolor spill box for a new CellAttributes value.
                    Some(run) if run.attrs.foreground() == fg && run.attrs.background() == bg => {
                        run.text.push_str(&glyph)
                    }
                    _ => {
                        if let Some(done) = current.take() {
                            runs.push(done);
                        }
                        let mut attrs = CellAttributes::default();
                        attrs.set_foreground(fg);
                        attrs.set_background(bg);
                        current = Some(Run {
                            x,
                            y,
                            text: glyph.into_owned(),
                            attrs,
                        });
                    }
                }
                x += w;
            }
            if let Some(done) = current.take() {
                runs.push(done);
            }
        }
    }
    flush_runs(surface, runs);
}

/// Dim-repaint `rect`: every cell re-emitted in the faint palette, glyphs
/// kept — content stays legible as structure (the mockup's dim backdrop).
pub fn dim_rect(surface: &mut Surface, rect: Rect) {
    let (bg0, ghost2) = chrome::with_palette(|p| (parse_rgb(&p.bg0), parse_rgb(&p.ghost2)));
    repaint_rect(surface, rect, |fg, bg| {
        (dim_fg(fg, bg0, ghost2), dim_bg(bg, bg0))
    });
}

/// Cast the 1-cell-offset shadow of box `r`: a 2-col strip to its right
/// (one row down) and the row below it (two cols in), repainted shadow-fg on
/// shadow-bg with glyphs kept. Clipped to `screen`.
pub fn shadow_of(surface: &mut Surface, r: Rect, screen: Rect) {
    let (sfg, sbg) = chrome::with_palette(|p| {
        (
            chrome::theme_color(&p.shadow_fg),
            chrome::theme_color(&p.shadow_bg),
        )
    });
    let remap = move |_fg: ColorAttribute, _bg: ColorAttribute| (sfg, sbg);
    let clip = |rect: Rect| -> Option<Rect> {
        let x1 = (rect.x + rect.cols).min(screen.x + screen.cols);
        let y1 = (rect.y + rect.rows).min(screen.y + screen.rows);
        if rect.x >= x1 || rect.y >= y1 {
            return None;
        }
        Some(Rect {
            x: rect.x,
            y: rect.y,
            cols: x1 - rect.x,
            rows: y1 - rect.y,
        })
    };
    // Right strip: rows r.y+1 ..= r.y+r.rows (the extra row is the corner
    // shared with the bottom strip).
    if let Some(right) = clip(Rect {
        x: r.x + r.cols,
        y: r.y + 1,
        cols: 2,
        rows: r.rows,
    }) {
        repaint_rect(surface, right, remap);
    }
    // Bottom strip: the row below the box, shifted two cols right.
    if let Some(bottom) = clip(Rect {
        x: r.x + 2,
        y: r.y + r.rows,
        cols: r.cols.saturating_sub(2),
        rows: 1,
    }) {
        repaint_rect(surface, bottom, remap);
    }
}

/// Where a layer's box sits on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Anchor {
    /// Horizontally and vertically centered.
    #[default]
    Center,
    /// Centered, with the box's top at ~1/4 of the screen (palette position).
    TopThird,
    /// Horizontally centered, near the bottom (toast position, above the
    /// statusbar).
    Bottom,
    /// The box's top-left corner pinned at (x, y) in screen cells, clamped so
    /// the box stays fully on-screen. Used to drop a popup below a masthead
    /// item or float one above a statusbar item.
    At { x: usize, y: usize },
}

/// A summoned layer: boxed, filled, optionally dimming the backdrop and
/// casting a shadow.
#[derive(Debug, Clone)]
pub struct LayerSpec {
    pub title: String,
    /// A key chip embedded in the top border's right corner (e.g. " t ").
    pub badge: Option<String>,
    /// Content size in cells; the box adds a 1-cell border + 1-cell pad each
    /// side horizontally and a 1-cell border vertically. Clamped to screen.
    pub cols: usize,
    pub rows: usize,
    pub anchor: Anchor,
    pub dim: bool,
    pub shadow: bool,
    /// Interior fill (default the panel surface — mockup b2).
    pub bg: Tok,
    /// Border color (hot layers pass `Tok::Slot(S::Accent)`).
    pub border: Tok,
}

impl Default for LayerSpec {
    fn default() -> Self {
        LayerSpec {
            title: String::new(),
            badge: None,
            cols: 40,
            rows: 10,
            anchor: Anchor::Center,
            dim: true,
            shadow: true,
            bg: Tok::Slot(S::Panel),
            border: Tok::Slot(S::Faint),
        }
    }
}

/// The on-screen box dimensions (border + 1-cell pad each side horizontally,
/// 1-cell border top/bottom) a `spec` will occupy after clamping its content to
/// `screen`. Mirrors `open_layer`'s clamping so placement math can't drift from
/// what actually gets drawn.
pub fn box_dims(spec: &LayerSpec, screen: Rect) -> (usize, usize) {
    let cols = spec.cols.min(screen.cols.saturating_sub(6));
    let rows = spec.rows.min(screen.rows.saturating_sub(3));
    (cols + 4, rows + 2)
}

/// Clamp a desired box origin so a `bw×bh` box stays fully inside `screen`.
/// Saturating: a box larger than the screen pins to the top-left corner.
pub fn clamp_origin(x: usize, y: usize, bw: usize, bh: usize, screen: Rect) -> (usize, usize) {
    let max_x = (screen.x + screen.cols).saturating_sub(bw).max(screen.x);
    let max_y = (screen.y + screen.rows).saturating_sub(bh).max(screen.y);
    (x.clamp(screen.x, max_x), y.clamp(screen.y, max_y))
}

/// The on-screen OUTER box rect a `spec` occupies after clamping its content to
/// `screen`, or `None` when the screen is too small for any box. Single source
/// of truth for `open_layer`'s placement and for mouse hit-testing an open
/// overlay (only `spec.cols`/`rows`/`anchor` affect the rect).
pub fn box_rect(spec: &LayerSpec, screen: Rect) -> Option<Rect> {
    if screen.cols < 8 || screen.rows < 4 {
        return None;
    }
    let (bw, bh) = box_dims(spec, screen); // border + 1 pad each side / top+bottom
    let center_x = screen.x + (screen.cols - bw) / 2;
    let (bx, by) = match spec.anchor {
        Anchor::Center => (center_x, screen.y + (screen.rows - bh) / 2),
        Anchor::TopThird => (center_x, screen.y + (screen.rows / 4).min(screen.rows - bh)),
        // One row of breathing room above the bottom edge (the statusbar sits
        // outside `screen` for overlays, so this hugs the content's bottom).
        Anchor::Bottom => (center_x, screen.y + screen.rows.saturating_sub(bh + 1)),
        // Pin to an explicit origin (popup below/above a bar item), clamped so
        // the box never overflows the screen.
        Anchor::At { x, y } => clamp_origin(x, y, bw, bh, screen),
    };
    Some(Rect {
        x: bx,
        y: by,
        cols: bw,
        rows: bh,
    })
}

/// Compose a layer onto `surface`: dim → shadow → fill → rounded border +
/// title + badge. Returns the interior content rect for the caller's
/// `seg::draw_lines`. `None` when the screen is too small for any box.
pub fn open_layer(surface: &mut Surface, screen: Rect, spec: &LayerSpec) -> Option<Rect> {
    let boxr = box_rect(spec, screen)?;
    // Every boxed popup in the app comes through here, so this one call is what
    // keeps the hardware cursor from bleeding through *any* of them — including
    // ones added long after this was written. See `crate::caret`.
    crate::caret::cover(boxr);
    let (bx, by, bw) = (boxr.x, boxr.y, boxr.cols);
    let cols = boxr.cols - 4; // strip border + 1 pad each side
    let rows = boxr.rows - 2; // strip top/bottom border

    if spec.dim {
        dim_rect(surface, screen);
    }
    if spec.shadow {
        shadow_of(surface, boxr, screen);
    }

    let (border, bg, title_col) = chrome::with_palette(|p| {
        (
            spec.border.resolve(p),
            spec.bg.resolve(p),
            Tok::Slot(S::Text).resolve(p),
        )
    });
    chrome::fill(surface, boxr, bg);
    // Titles carry remote and child-controlled text (PR titles, diff and
    // detail headers). The card border writes them as raw surface text, which
    // the renderer emits verbatim, so terminal controls must not survive.
    let title = crate::chrome_text::chrome_safe_text(&spec.title);
    crate::borders::draw_card(
        surface,
        boxr,
        &title,
        &crate::borders::CardStyle {
            border,
            title: title_col,
            bg,
        },
    );
    // Key-chip badge in the top border, right-aligned.
    if let Some(badge) = &spec.badge {
        let chip = Seg::key(badge.clone());
        // Display cells, not chars: a wide glyph occupies two columns. Measure
        // the sanitized chip text that is actually painted.
        let bl = chip.width();
        if bw > bl + 4 {
            seg::draw_line(
                surface,
                bx + bw - bl - 3,
                by,
                bl,
                &crate::seg::Line::segs(vec![chip]),
                spec.bg,
            );
        }
    }
    Some(Rect {
        x: bx + 2,
        y: by + 1,
        cols,
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seg::{Line, seg};
    use termwiz::cell::Intensity;

    fn surface_with_text(cols: usize, rows: usize, text: &str) -> Surface {
        let mut s = Surface::new(cols, rows);
        for y in 0..rows {
            seg::draw_line(
                &mut s,
                0,
                y,
                cols,
                &Line::segs(vec![seg(Tok::Slot(S::Text), text)]),
                Tok::Slot(S::Bg0),
            );
        }
        s
    }

    fn row_text(s: &mut Surface, y: usize) -> String {
        s.screen_cells()[y].iter().map(|c| c.str()).collect()
    }

    fn fg_at(s: &mut Surface, x: usize, y: usize) -> ColorAttribute {
        s.screen_cells()[y][x].attrs().foreground()
    }

    fn bg_at(s: &mut Surface, x: usize, y: usize) -> ColorAttribute {
        s.screen_cells()[y][x].attrs().background()
    }

    fn seed_cell(surface: &mut Surface, x: usize, y: usize, text: &str, attrs: &CellAttributes) {
        surface.add_change(Change::CursorPosition {
            x: Position::Absolute(x),
            y: Position::Absolute(y),
        });
        surface.add_change(Change::AllAttributes(attrs.clone()));
        surface.add_change(Change::Text(text.to_owned()));
    }

    fn changes_since(surface: &Surface, seq: usize) -> Vec<Change> {
        match surface.get_changes(seq).1 {
            Cow::Borrowed(changes) => changes.to_vec(),
            Cow::Owned(_) => panic!("change stream unexpectedly synthesized a full repaint"),
        }
    }

    #[test]
    fn dim_keeps_glyphs_and_remaps_colors() {
        let mut s = surface_with_text(10, 2, "hello");
        let before_fg = fg_at(&mut s, 0, 0);
        dim_rect(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 10,
                rows: 2,
            },
        );
        assert_eq!(row_text(&mut s, 0), "hello     ");
        assert_ne!(fg_at(&mut s, 0, 0), before_fg, "fg must be remapped");
    }

    #[test]
    fn dim_blanks_color_emoji_and_keeps_alignment() {
        // A row like the sidebar's local-terminal entry: "💻 shell". The emoji
        // is a color-font glyph the fg remap can't dim, so it must be blanked —
        // and its blank continuation cell must NOT push "shell" a column right.
        let mut s = surface_with_text(12, 1, "\u{1f4bb} shell");
        // Sanity: composed as emoji + its blank continuation cell + space +
        // label (row_text renders the wide glyph's continuation as its own " ").
        assert_eq!(row_text(&mut s, 0), "\u{1f4bb}  shell    ");
        dim_rect(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 12,
                rows: 1,
            },
        );
        // Emoji gone (blanked to its 2-col width), label stays put — no shift.
        assert_eq!(row_text(&mut s, 0), "   shell    ");
    }

    #[test]
    fn dim_blanks_bmp_emoji_presentation_glyphs_and_keeps_text_symbols() {
        // ✋ and ⚡ are BMP code points with default emoji presentation: the
        // terminal draws them two cells wide from the color font, so the fg
        // remap can't darken them. ⚠ (text presentation, one cell) and ✓ are
        // monochrome chrome symbols and keep dimming by color.
        let mut s = surface_with_text(12, 1, "\u{270b}\u{26a1}\u{26a0}\u{2713}x");
        assert_eq!(
            row_text(&mut s, 0),
            "\u{270b} \u{26a1} \u{26a0}\u{2713}x     "
        );
        dim_rect(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 12,
                rows: 1,
            },
        );
        assert_eq!(row_text(&mut s, 0), "    \u{26a0}\u{2713}x     ");

        // VS16 forces emoji presentation onto a text-default symbol.
        let mut vs16 = surface_with_text(6, 1, "\u{26a0}\u{fe0f}x");
        dim_rect(
            &mut vs16,
            Rect {
                x: 0,
                y: 0,
                cols: 6,
                rows: 1,
            },
        );
        assert!(
            !row_text(&mut vs16, 0).contains('\u{26a0}'),
            "an emoji-presentation sequence is blanked"
        );
        assert!(row_text(&mut vs16, 0).contains('x'));
    }

    #[test]
    fn dim_keeps_wide_text_glyphs_and_alignment() {
        // A CJK (non-emoji) wide glyph dims by color like any text — kept, not
        // blanked — and the following label must stay column-aligned.
        let mut s = surface_with_text(10, 1, "\u{6f22} x");
        assert_eq!(row_text(&mut s, 0), "\u{6f22}  x      ");
        dim_rect(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 10,
                rows: 1,
            },
        );
        assert_eq!(row_text(&mut s, 0), "\u{6f22}  x      ");
    }

    #[test]
    fn dim_is_deterministic_on_same_content() {
        let mut a = surface_with_text(8, 1, "x");
        let mut b = surface_with_text(8, 1, "x");
        let r = Rect {
            x: 0,
            y: 0,
            cols: 8,
            rows: 1,
        };
        dim_rect(&mut a, r);
        dim_rect(&mut b, r);
        assert_eq!(fg_at(&mut a, 0, 0), fg_at(&mut b, 0, 0));
        assert_eq!(bg_at(&mut a, 0, 0), bg_at(&mut b, 0, 0));
    }

    #[test]
    fn dim_collapses_default_colors_to_ramp() {
        // Untouched surface cells carry Default fg/bg — the remap is total.
        let mut s = Surface::new(4, 1);
        dim_rect(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 4,
                rows: 1,
            },
        );
        assert_ne!(fg_at(&mut s, 0, 0), ColorAttribute::Default);
        assert_ne!(bg_at(&mut s, 0, 0), ColorAttribute::Default);
    }

    #[test]
    fn repaint_strips_source_styles_before_emitting_flat_colors() {
        let mut s = Surface::new(80, 8);
        let mut source = CellAttributes::default();
        source
            .set_foreground(ColorAttribute::PaletteIndex(4))
            .set_background(ColorAttribute::PaletteIndex(5))
            .set_intensity(Intensity::Bold)
            .set_italic(true);
        seed_cell(&mut s, 0, 0, "styled", &source);

        repaint_rect(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 6,
                rows: 1,
            },
            |_, _| {
                (
                    ColorAttribute::PaletteIndex(10),
                    ColorAttribute::PaletteIndex(11),
                )
            },
        );

        let cells = s.screen_cells();
        for cell in &cells[0][..6] {
            assert_eq!(cell.attrs().foreground(), ColorAttribute::PaletteIndex(10));
            assert_eq!(cell.attrs().background(), ColorAttribute::PaletteIndex(11));
            assert_eq!(cell.attrs().intensity(), Intensity::Normal);
            assert!(!cell.attrs().italic());
        }
    }

    #[test]
    fn repaint_groups_collapsed_sources_and_splits_foreground_and_background() {
        let mut s = Surface::new(80, 8);
        let source = [
            (
                ColorAttribute::PaletteIndex(1),
                ColorAttribute::PaletteIndex(4),
            ),
            (
                ColorAttribute::PaletteIndex(2),
                ColorAttribute::PaletteIndex(5),
            ),
            (
                ColorAttribute::PaletteIndex(3),
                ColorAttribute::PaletteIndex(5),
            ),
            (
                ColorAttribute::PaletteIndex(3),
                ColorAttribute::PaletteIndex(6),
            ),
        ];
        for (x, (fg, bg)) in source.into_iter().enumerate() {
            let mut attrs = CellAttributes::default();
            attrs.set_foreground(fg).set_background(bg);
            let text = ((b'a' + x as u8) as char).to_string();
            seed_cell(&mut s, x, 0, &text, &attrs);
        }
        let seq = s.current_seqno();
        let fg_a = ColorAttribute::PaletteIndex(10);
        let fg_b = ColorAttribute::PaletteIndex(11);
        let bg_a = ColorAttribute::PaletteIndex(12);
        let bg_b = ColorAttribute::PaletteIndex(13);
        repaint_rect(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 4,
                rows: 1,
            },
            move |fg, bg| {
                (
                    if fg == ColorAttribute::PaletteIndex(3) {
                        fg_b
                    } else {
                        fg_a
                    },
                    if bg == ColorAttribute::PaletteIndex(6) {
                        bg_b
                    } else {
                        bg_a
                    },
                )
            },
        );

        let changes = changes_since(&s, seq);
        let texts: Vec<&str> = changes
            .iter()
            .filter_map(|change| match change {
                Change::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["ab", "c", "d"]);
        let attrs: Vec<&CellAttributes> = changes
            .iter()
            .filter_map(|change| match change {
                Change::AllAttributes(attrs) => Some(attrs),
                _ => None,
            })
            .collect();
        assert_eq!(attrs.len(), 4, "three runs plus the final reset");
        assert_eq!((attrs[0].foreground(), attrs[0].background()), (fg_a, bg_a));
        assert_eq!((attrs[1].foreground(), attrs[1].background()), (fg_b, bg_a));
        assert_eq!((attrs[2].foreground(), attrs[2].background()), (fg_b, bg_b));
        assert_eq!(attrs[3], &CellAttributes::default());
    }

    #[test]
    fn repaint_resets_runs_per_row_and_preserves_clipped_unicode_on_repeat() {
        let mut s = Surface::new(80, 8);
        let source = CellAttributes::default();
        seed_cell(&mut s, 0, 0, "\u{1f4bb} \u{6f22} x", &source);
        seed_cell(&mut s, 0, 1, "\u{1f4bb} \u{6f22} x", &source);
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 12,
            rows: 2,
        };
        let remap = |_, _| {
            (
                ColorAttribute::TrueColorWithDefaultFallback(SrgbaTuple(0.2, 0.3, 0.4, 1.0)),
                ColorAttribute::TrueColorWithDefaultFallback(SrgbaTuple(0.1, 0.2, 0.3, 1.0)),
            )
        };
        repaint_rect(&mut s, rect, remap);
        let first = row_text(&mut s, 0);
        assert_eq!(first.chars().next(), Some(' '), "color emoji is blanked");
        assert!(first.contains('\u{6f22}'), "CJK glyph remains visible");
        let seq = s.current_seqno();
        repaint_rect(&mut s, rect, remap);
        assert_eq!(row_text(&mut s, 0), first);
        let changes = changes_since(&s, seq);
        assert_eq!(
            changes
                .iter()
                .filter(|change| matches!(change, Change::CursorPosition { .. }))
                .count(),
            2,
            "the same colors still start one run per row"
        );

        let mut clipped = Surface::new(80, 8);
        seed_cell(&mut clipped, 0, 0, "a\u{6f22}z", &source);
        repaint_rect(
            &mut clipped,
            Rect {
                x: 1,
                y: 0,
                cols: 1,
                rows: 1,
            },
            remap,
        );
        let cells = clipped.screen_cells();
        assert_eq!(
            cells[0][1].str(),
            " ",
            "a wide glyph clipped at the edge is blanked"
        );
        assert_eq!(
            cells[0][3].str(),
            "z",
            "the following glyph remains aligned"
        );
    }

    #[test]
    fn repaint_uniform_attribute_allocations_stay_below_per_cell_budget() {
        let cols = 240;
        let rows = 72;
        let mut s = Surface::new(cols, rows);
        let (_, counts) = crate::proc_workload_alloc::measure(|| {
            repaint_rect(
                &mut s,
                Rect {
                    x: 0,
                    y: 0,
                    cols,
                    rows,
                },
                |_, _| {
                    (
                        ColorAttribute::TrueColorWithDefaultFallback(SrgbaTuple(
                            0.2, 0.3, 0.4, 1.0,
                        )),
                        ColorAttribute::TrueColorWithDefaultFallback(SrgbaTuple(
                            0.1, 0.2, 0.3, 1.0,
                        )),
                    )
                },
            );
        });
        let cells = cols * rows;
        // Allow per-cell Surface storage plus bounded run/Change overhead;
        // an extra temporary attributes box per cell would exceed this budget.
        let budget = u64::try_from(cells + rows * 16 + 32).expect("bounded fixture budget");
        assert!(
            counts.allocation_calls < budget,
            "uniform repaint allocated {} times for {cells} cells; budget={budget}",
            counts.allocation_calls
        );
    }

    #[test]
    fn shadow_paints_right_strip_and_bottom_row() {
        let mut s = surface_with_text(20, 8, "....................");
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 20,
            rows: 8,
        };
        let boxr = Rect {
            x: 2,
            y: 1,
            cols: 10,
            rows: 4,
        };
        let shadow_bg = chrome::with_palette(|p| chrome::theme_color(&p.shadow_bg));
        shadow_of(&mut s, boxr, screen);
        // Right strip: x 12..14, rows 2..=5.
        assert_eq!(bg_at(&mut s, 12, 2), shadow_bg);
        assert_eq!(bg_at(&mut s, 13, 5), shadow_bg);
        // Bottom strip: row 5, x 4..12.
        assert_eq!(bg_at(&mut s, 4, 5), shadow_bg);
        assert_eq!(bg_at(&mut s, 11, 5), shadow_bg);
        // Outside the shadow: untouched.
        assert_ne!(bg_at(&mut s, 0, 0), shadow_bg);
        assert_ne!(bg_at(&mut s, 12, 1), shadow_bg, "strip starts a row down");
        // Glyphs survive inside the shadow.
        assert_eq!(row_text(&mut s, 5).chars().nth(4), Some('.'));
    }

    #[test]
    fn shadow_clips_at_screen_edges() {
        let mut s = surface_with_text(10, 4, "..........");
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 10,
            rows: 4,
        };
        // Box flush against the right/bottom — shadow would fall off-screen.
        let boxr = Rect {
            x: 2,
            y: 1,
            cols: 8,
            rows: 3,
        };
        shadow_of(&mut s, boxr, screen); // must not panic
    }

    #[test]
    fn open_layer_returns_interior_and_draws_box() {
        let mut s = surface_with_text(40, 12, "censored backdrop content here....");
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 12,
        };
        let spec = LayerSpec {
            title: "jump".into(),
            badge: Some(" ⌘K ".into()),
            cols: 20,
            rows: 4,
            ..LayerSpec::default()
        };
        let inner = open_layer(&mut s, screen, &spec).expect("layer fits");
        assert_eq!(inner.cols, 20);
        assert_eq!(inner.rows, 4);
        // Border row carries the title.
        let top = row_text(&mut s, inner.y - 1);
        assert!(top.contains("jump"), "{top:?}");
        assert!(top.contains("⌘K"), "{top:?}");
        assert!(top.contains('╭') && top.contains('╮'), "{top:?}");
        // Interior is blank (filled).
        let mid: String = row_text(&mut s, inner.y)
            .chars()
            .skip(inner.x)
            .take(inner.cols)
            .collect();
        assert_eq!(mid.trim(), "");
    }

    #[test]
    fn hostile_layer_title_and_badge_cannot_reach_the_terminal_as_controls() {
        // A GitHub PR title is remote input that `pr_view` passes straight to
        // `open_layer`; an OSC 52 clipboard write must not reach a cell.
        let mut s = surface_with_text(60, 12, &" ".repeat(60));
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 60,
            rows: 12,
        };
        let spec = LayerSpec {
            title: "pr\u{1b}]52;c;cGF5bG9hZA==\u{7}x\r\ny\u{9b}".into(),
            badge: Some(" \u{1b}[2J ".into()),
            cols: 40,
            rows: 4,
            ..LayerSpec::default()
        };
        let boxr = box_rect(&spec, screen).expect("box fits");
        open_layer(&mut s, screen, &spec).expect("layer fits");
        let cells = s.screen_cells();
        for row in cells.iter() {
            for cell in row.iter() {
                assert!(
                    !cell.str().chars().any(char::is_control),
                    "control character painted: {:?}",
                    cell.str()
                );
            }
        }
        let top: String = cells[boxr.y].iter().map(|cell| cell.str()).collect();
        assert!(top.contains("pr\u{FFFD}]52"), "{top:?}");
        assert!(top.contains("\u{FFFD}[2J"), "{top:?}");
        assert_eq!(top.chars().filter(|&ch| ch == '╮').count(), 1, "{top:?}");
    }

    #[test]
    fn wide_glyph_badge_is_measured_in_cells_not_chars() {
        let mut s = surface_with_text(40, 12, &" ".repeat(40));
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 12,
        };
        let spec = LayerSpec {
            title: "t".into(),
            badge: Some(" \u{6f22}\u{5b57} ".into()),
            cols: 20,
            rows: 4,
            ..LayerSpec::default()
        };
        let boxr = box_rect(&spec, screen).expect("box fits");
        open_layer(&mut s, screen, &spec).expect("layer fits");
        let cells = s.screen_cells();
        let top = &cells[boxr.y];
        let right = boxr.x + boxr.cols;
        // The 6-cell chip keeps the same right inset as an ASCII chip (its
        // last cell three columns left of the corner) and is not truncated.
        assert_eq!(top[right - 1].str(), "╮");
        assert_eq!(top[right - 9].str(), " ");
        assert_eq!(top[right - 8].str(), "\u{6f22}");
        assert_eq!(top[right - 6].str(), "\u{5b57}");
        assert_eq!(top[right - 4].str(), " ");
    }

    #[test]
    fn clamp_origin_keeps_box_on_screen() {
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 80,
            rows: 24,
        };
        // Origin past the right/bottom edge slides back so the box fits.
        let (x, y) = clamp_origin(78, 23, 20, 8, screen);
        assert!(x + 20 <= screen.cols, "x={x}");
        assert!(y + 8 <= screen.rows, "y={y}");
        assert_eq!((x, y), (60, 16));
        // A fitting origin is untouched.
        assert_eq!(clamp_origin(5, 3, 20, 8, screen), (5, 3));
    }

    #[test]
    fn clamp_origin_oversized_box_pins_top_left() {
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 10,
        };
        // A box bigger than the screen pins to the origin (top-left).
        assert_eq!(clamp_origin(20, 5, 100, 50, screen), (0, 0));
    }

    #[test]
    fn anchor_at_positions_box_origin() {
        let mut s = surface_with_text(60, 20, &" ".repeat(60));
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 60,
            rows: 20,
        };
        let spec = LayerSpec {
            cols: 10,
            rows: 3,
            anchor: Anchor::At { x: 7, y: 4 },
            ..LayerSpec::default()
        };
        let inner = open_layer(&mut s, screen, &spec).expect("fits");
        // Interior sits one row down + two cols in from the box origin.
        assert_eq!(inner.x, 7 + 2);
        assert_eq!(inner.y, 4 + 1);
    }

    #[test]
    fn box_dims_matches_open_layer_clamping() {
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 30,
            rows: 8,
        };
        let spec = LayerSpec {
            cols: 100,
            rows: 50,
            ..LayerSpec::default()
        };
        // Content clamps to screen-6 cols / screen-3 rows, plus border/pad.
        let (bw, bh) = box_dims(&spec, screen);
        assert_eq!(bw, (30 - 6) + 4);
        assert_eq!(bh, (8 - 3) + 2);
    }

    #[test]
    fn box_rect_matches_open_layer_interior() {
        let mut s = surface_with_text(40, 12, &" ".repeat(40));
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 12,
        };
        for anchor in [Anchor::Center, Anchor::At { x: 5, y: 3 }] {
            let spec = LayerSpec {
                cols: 20,
                rows: 4,
                anchor,
                ..LayerSpec::default()
            };
            let outer = box_rect(&spec, screen).expect("box fits");
            let inner = open_layer(&mut s, screen, &spec).expect("layer fits");
            // Interior is the outer box inset by the border + 1-col pad.
            assert_eq!(inner.x, outer.x + 2);
            assert_eq!(inner.y, outer.y + 1);
            assert_eq!(inner.cols, outer.cols - 4);
            assert_eq!(inner.rows, outer.rows - 2);
        }
    }

    #[test]
    fn box_rect_at_positions_origin_and_refuses_tiny() {
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 60,
            rows: 20,
        };
        let spec = LayerSpec {
            cols: 10,
            rows: 3,
            anchor: Anchor::At { x: 7, y: 4 },
            ..LayerSpec::default()
        };
        let outer = box_rect(&spec, screen).expect("fits");
        assert_eq!((outer.x, outer.y), (7, 4));
        // Tiny screens have no room for any box.
        let tiny = Rect {
            x: 0,
            y: 0,
            cols: 6,
            rows: 3,
        };
        assert!(box_rect(&spec, tiny).is_none());
    }

    #[test]
    fn open_layer_clamps_to_small_screens() {
        let mut s = Surface::new(30, 8);
        let screen = Rect {
            x: 0,
            y: 0,
            cols: 30,
            rows: 8,
        };
        let spec = LayerSpec {
            cols: 100,
            rows: 50,
            ..LayerSpec::default()
        };
        let inner = open_layer(&mut s, screen, &spec).expect("clamped layer fits");
        assert!(inner.cols <= 24);
        assert!(inner.rows <= 5);
        // Tiny screens refuse politely.
        let mut tiny = Surface::new(6, 3);
        assert!(
            open_layer(
                &mut tiny,
                Rect {
                    x: 0,
                    y: 0,
                    cols: 6,
                    rows: 3
                },
                &spec
            )
            .is_none()
        );
    }
}
