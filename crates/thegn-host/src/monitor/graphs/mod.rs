//! F5b painters live here while F5a owns `monitor/kit/mod.rs`; F6b may re-home them under `kit/`.
#![allow(dead_code)] // F6b is the first caller of the monitor graph kit.

use crate::chrome;
use crate::seg::{self, Line, Tok};
use std::cell::RefCell;
use termwiz::cell::{Cell, Intensity, Underline};
use termwiz::color::ColorAttribute;
use thegn_core::termcaps::ColorDepth;
use thegn_core::theme::{Band, Palette, RampId, SeriesRole, band_of};
use thegn_core::viz_raster::{CellBuf, RCell, RasterTable};

mod graph;
mod heatmap;
mod minicore;
mod mirrored;
mod scatter;
mod spark;
mod stacked;

thread_local! {
    static GRAPH_OUT: RefCell<GraphOut> = RefCell::new(GraphOut::default());
    static PALETTE: RefCell<(u64, Option<Palette>)> = const { RefCell::new((u64::MAX, None)) };
    /// The history graph's resolved colours, keyed by palette generation, ramp
    /// and colour depth. Resolving a ramp builds contrast-blended colour
    /// strings, which dominated the steady-state allocation cost of a repaint.
    static HISTORY_RESOLVED: RefCell<Option<(u64, RampId, ColorDepth, Resolved)>> =
        const { RefCell::new(None) };
}

/// Use one cloned palette per thread and palette generation for graph paints.
/// Callers must not invoke `with_palette` recursively from `f`.
pub(crate) fn with_palette<R>(f: impl FnOnce(&Palette) -> R) -> R {
    let generation = chrome::palette_generation();
    PALETTE.with(|cached| {
        let mut cached = cached.borrow_mut();
        if cached.0 != generation {
            cached.1 = Some(chrome::palette_snapshot());
            cached.0 = generation;
            #[cfg(test)]
            PALETTE_RESOLUTIONS.with(|count| count.set(count.get() + 1));
        }
        f(cached.1.as_ref().expect("palette cache populated"))
    })
}

pub(crate) use heatmap::paint_heatmap;
#[allow(unused_imports)] // F6b is the first caller (see the module-level dead_code allow).
pub(crate) use minicore::paint_minicore;

#[cfg(test)]
mod depth_matrix_tests;
#[cfg(test)]
mod minicore_tests;
#[cfg(test)]
mod tests;

/// How raster levels map to the monitor palette.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Paint {
    Ramp { id: RampId, warn: f32, crit: f32 },
    Flat(SeriesRole),
    Bands(&'static [SeriesRole]),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Style {
    fg: ColorAttribute,
    bg: Option<ColorAttribute>,
    bold: bool,
}

/// Pre-resolved colors for a single paint operation.
struct Resolved {
    levels: [Style; 8],
    has_level: [bool; 8],
    dim: Style,
}

impl Resolved {
    fn new(palette: &Palette, paint: Paint, depth: ColorDepth) -> Self {
        #[cfg(test)]
        RESOLUTIONS.with(|count| count.set(count.get() + 1));

        let dim = Style {
            fg: if depth == ColorDepth::None {
                ColorAttribute::Default
            } else {
                chrome::theme_color(&palette.dim)
            },
            bg: None,
            bold: false,
        };
        let (levels, has_level) = match paint {
            Paint::Ramp { id, warn, crit } => {
                let ramp = palette.ramp(id);
                (
                    std::array::from_fn(|level| {
                        let threshold = band_of(level as f32 / 7.0, warn, crit);
                        let fg = match depth {
                            ColorDepth::None => ColorAttribute::Default,
                            ColorDepth::Ansi16 => chrome::theme_color(palette.band(id, threshold)),
                            ColorDepth::Truecolor | ColorDepth::Ansi256 => {
                                chrome::theme_color(&ramp[level])
                            }
                        };
                        Style {
                            fg,
                            bg: None,
                            bold: depth == ColorDepth::None && threshold == Band::Crit,
                        }
                    }),
                    [true; 8],
                )
            }
            Paint::Flat(role) => {
                let fg = if depth == ColorDepth::None {
                    ColorAttribute::Default
                } else {
                    chrome::theme_color(palette.series(role))
                };
                (
                    [Style {
                        fg,
                        bg: None,
                        bold: false,
                    }; 8],
                    [true; 8],
                )
            }
            Paint::Bands(roles) => (
                std::array::from_fn(|level| {
                    let fg = match roles.get(level) {
                        Some(role) if depth != ColorDepth::None => {
                            chrome::theme_color(palette.series(*role))
                        }
                        Some(_) => ColorAttribute::Default,
                        None => dim.fg,
                    };
                    Style {
                        fg,
                        bg: None,
                        bold: false,
                    }
                }),
                std::array::from_fn(|level| level < roles.len()),
            ),
        };
        Self {
            levels,
            has_level,
            dim,
        }
    }

    fn cell(&self, cell: RCell) -> Style {
        let mut style = self
            .levels
            .get(usize::from(cell.fg))
            .copied()
            .unwrap_or(self.dim);
        style.bg = cell.bg.and_then(|index| {
            let index = usize::from(index);
            self.has_level
                .get(index)
                .copied()
                .filter(|exists| *exists)
                .and_then(|_| self.levels.get(index).map(|style| style.fg))
        });
        style
    }

    fn emit_surface(
        &self,
        cells: &CellBuf,
        rect: crate::compositor::Rect,
        surface: &mut termwiz::surface::Surface,
        pad_bg: ColorAttribute,
    ) {
        let (surface_cols, surface_rows) = surface.dimensions();
        let cols = rect
            .cols
            .min(cells.width())
            .min(surface_cols.saturating_sub(rect.x));
        let rows = rect
            .rows
            .min(cells.height())
            .min(surface_rows.saturating_sub(rect.y));
        // Attribute sets are built once per distinct style and reused across
        // every cell and row: termwiz boxes colour state, so rebuilding or
        // mutating one per style change allocated on every row and broke the
        // steady-state allocation budget.
        const KNOWN: usize = 12;
        let build = |style: Style| {
            let mut attrs = termwiz::cell::CellAttributes::default();
            attrs
                .set_foreground(style.fg)
                .set_background(style.bg.unwrap_or(pad_bg))
                .set_intensity(if style.bold {
                    Intensity::Bold
                } else {
                    Intensity::Normal
                })
                .set_italic(false)
                .set_underline(Underline::None);
            attrs
        };
        let mut known: [Option<(Style, termwiz::cell::CellAttributes)>; KNOWN] = Default::default();
        let mut lines = surface.screen_cells();
        for row in 0..rows {
            let Some(dest_row) = lines.get_mut(rect.y + row) else {
                break;
            };
            for col in 0..cols {
                let Some(cell) = cells.get(col, row) else {
                    break;
                };
                let style = self.cell(*cell);
                let index = known
                    .iter()
                    .position(|entry| entry.as_ref().is_none_or(|(known, _)| *known == style))
                    .unwrap_or(KNOWN - 1);
                if known[index]
                    .as_ref()
                    .is_none_or(|(known, _)| *known != style)
                {
                    known[index] = Some((style, build(style)));
                }
                let Some((_, attrs)) = &known[index] else {
                    continue;
                };
                let ch = if cell.ch == '\0' { ' ' } else { cell.ch };
                let mut encoded = [0; 4];
                let text = ch.encode_utf8(&mut encoded);
                let dest = &mut dest_row[rect.x + col];
                if dest.attrs() != attrs || dest.str() != text {
                    *dest = Cell::new(ch, attrs.clone());
                }
            }
        }
    }
}

/// Reusable raster and emitted rows.
#[derive(Default)]
pub(crate) struct GraphOut {
    pub(crate) cells: CellBuf,
    pub(crate) lines: Vec<Line>,
    spare_strings: Vec<String>,
}

impl GraphOut {
    fn take_string(&mut self, capacity: usize) -> String {
        let reusable = self
            .spare_strings
            .iter()
            .position(|text| text.capacity() >= capacity)
            .map(|index| self.spare_strings.swap_remove(index));
        reusable.unwrap_or_default()
    }
}

pub(crate) fn paint_sparkline(
    values: &[f32],
    width: usize,
    ramp: RampId,
    rect: crate::compositor::Rect,
    surface: &mut termwiz::surface::Surface,
) {
    if values.is_empty() || rect.rows == 0 || rect.cols == 0 {
        return;
    }
    GRAPH_OUT.with(|scratch| {
        let mut out = scratch.borrow_mut();
        with_palette(|palette| {
            spark::paint_spark(&mut out, values, width, ramp, palette);
        });
        if let Some(line) = out.lines.first() {
            crate::seg::draw_line(
                surface,
                rect.x,
                rect.y,
                rect.cols,
                line,
                crate::seg::Tok::Slot(crate::chrome::S::Panel),
            );
        }
    });
}

/// Paint `label sparkline pct` into one row of `rect`, degrading to fit.
pub(crate) fn paint_minicore_row(
    label: &str,
    values: &[f32],
    pct: f64,
    ramp: RampId,
    rect: crate::compositor::Rect,
    surface: &mut termwiz::surface::Surface,
) {
    if rect.rows == 0 || rect.cols == 0 {
        return;
    }
    GRAPH_OUT.with(|scratch| {
        let mut out = scratch.borrow_mut();
        with_palette(|palette| {
            paint_minicore(&mut out, label, values, pct, rect.cols, ramp, palette);
        });
        if let Some(line) = out.lines.first() {
            crate::seg::draw_line(
                surface,
                rect.x,
                rect.y,
                rect.cols,
                line,
                crate::seg::Tok::Slot(crate::chrome::S::Panel),
            );
        }
    });
}

/// Paint retained telemetry history into a multi-row graph area.
pub(crate) fn paint_history_graph(
    values: &[f32],
    ramp: RampId,
    rect: crate::compositor::Rect,
    surface: &mut termwiz::surface::Surface,
) {
    if values.is_empty() || rect.rows == 0 || rect.cols == 0 {
        return;
    }
    GRAPH_OUT.with(|scratch| {
        let mut out = scratch.borrow_mut();
        with_palette(|palette| {
            out.cells.reset(rect.cols, rect.rows);
            thegn_core::viz_raster::area(values, table(), &mut out.cells);
            let generation = chrome::palette_generation();
            let depth = crate::caps::color_depth();
            HISTORY_RESOLVED.with(|cached| {
                let mut cached = cached.borrow_mut();
                let fresh = cached
                    .as_ref()
                    .is_some_and(|(g, r, d, _)| *g == generation && *r == ramp && *d == depth);
                if !fresh {
                    *cached = Some((
                        generation,
                        ramp,
                        depth,
                        Resolved::new(
                            palette,
                            Paint::Ramp {
                                id: ramp,
                                warn: 0.7,
                                crit: 0.9,
                            },
                            depth,
                        ),
                    ));
                }
                if let Some((_, _, _, resolved)) = cached.as_ref() {
                    resolved.emit_surface(
                        &out.cells,
                        rect,
                        surface,
                        chrome::theme_color(chrome::slot_rgb(palette, crate::chrome::S::Panel)),
                    );
                }
            });
        });
    });
}

impl GraphOut {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn prepare(&mut self, w: usize, h: usize) {
        self.cells.reset(w, h);
        self.lines.resize_with(h, Line::default);
        for line in &mut self.lines {
            if !matches!(line, Line::Segs(_)) {
                *line = Line::Segs(Vec::new());
            }
        }
    }

    fn emit(&mut self, resolved: &Resolved) {
        self.lines.resize_with(self.cells.height(), Line::default);
        for row_index in 0..self.cells.height() {
            self.emit_row(row_index, resolved);
        }
    }

    fn emit_rows(&mut self, upper_h: usize, upper: &Resolved, lower: &Resolved) {
        self.lines.resize_with(self.cells.height(), Line::default);
        for row_index in 0..self.cells.height() {
            let resolved = if row_index < upper_h { upper } else { lower };
            self.emit_row(row_index, resolved);
        }
    }

    fn emit_row(&mut self, row_index: usize, resolved: &Resolved) {
        let line = &mut self.lines[row_index];
        if !matches!(line, Line::Segs(_)) {
            *line = Line::Segs(Vec::new());
        }
        let spare_strings = &mut self.spare_strings;
        if let Line::Segs(segs) = line {
            let row = self.cells.row(row_index);
            let mut start = 0;
            let mut seg_index = 0;
            while start < row.len() {
                let style = resolved.cell(row[start]);
                let mut end = start + 1;
                while end < row.len() && resolved.cell(row[end]) == style {
                    end += 1;
                }
                let required_capacity: usize =
                    row[start..end].iter().map(|cell| cell.ch.len_utf8()).sum();
                if seg_index == segs.len() {
                    let reusable = spare_strings
                        .iter()
                        .position(|text| text.capacity() >= required_capacity)
                        .map(|index| spare_strings.swap_remove(index));
                    segs.push(seg::seg(Tok::Attr(style.fg), reusable.unwrap_or_default()));
                }
                let run = &mut segs[seg_index];
                if run.text.capacity() < required_capacity {
                    let old_text = std::mem::take(&mut run.text);
                    spare_strings.push(old_text);
                    let reusable = spare_strings
                        .iter()
                        .position(|text| text.capacity() >= required_capacity)
                        .map(|index| spare_strings.swap_remove(index));
                    run.text = reusable.unwrap_or_default();
                }
                run.text.clear();
                run.text.extend(row[start..end].iter().map(|cell| cell.ch));
                run.fg = Tok::Attr(style.fg);
                run.bg = style.bg.map(Tok::Attr);
                run.bold = style.bold;
                run.italic = false;
                run.strike = false;
                run.under = seg::Under::None;
                run.caret = false;
                seg_index += 1;
                start = end;
            }
            for stale in segs.drain(seg_index..) {
                spare_strings.push(stale.text);
            }
        }
    }
}

pub(crate) fn table() -> &'static RasterTable {
    RasterTable::for_level(crate::caps::unicode_level())
}

#[cfg(test)]
pub(crate) fn default_palette() -> Palette {
    crate::chrome::palette_snapshot()
}

#[cfg(test)]
thread_local! {
    static RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn resolution_count() -> usize {
    RESOLUTIONS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn reset_resolution_count() {
    RESOLUTIONS.with(|count| count.set(0));
}

#[cfg(test)]
thread_local! {
    static PALETTE_RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn palette_resolution_count() -> usize {
    PALETTE_RESOLUTIONS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn reset_palette_cache() {
    PALETTE.with(|cached| *cached.borrow_mut() = (u64::MAX, None));
    HISTORY_RESOLVED.with(|cached| *cached.borrow_mut() = None);
    PALETTE_RESOLUTIONS.with(|count| count.set(0));
}

#[cfg(test)]
#[path = "reuse_tests.rs"]
mod reuse_tests;
