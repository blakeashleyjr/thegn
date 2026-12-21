use super::grid::{CellGrid, CellStyle, GridView};
use crate::{
    compositor::Rect,
    seg::{StyleTok, Tok},
};
use thegn_core::numfmt::{NumFmt, Reading, Unit};
use unicode_width::UnicodeWidthChar;

pub fn draw(
    grid: &mut CellGrid,
    rect: Rect,
    label: &str,
    reading: Reading,
    unit: Unit,
    fmt: NumFmt,
    state: thegn_core::theme::StateRole,
) {
    let mut v = GridView::new(grid, rect);
    if v.rect().rows == 0 {
        return;
    }
    let mut text = String::with_capacity(label.len() + unit.default_width() + 1);
    text.push_str(label);
    text.push(' ');
    let label_width: usize = text
        .chars()
        .map(|ch| UnicodeWidthChar::width(ch).unwrap_or(0))
        .sum();
    let width = v.rect().cols.saturating_sub(label_width);
    super::edge_fmt(fmt).reading_into(&mut text, reading, unit, width);
    v.put_str(
        0,
        0,
        &text,
        CellStyle {
            fg: StyleTok::from_tok(Tok::State(state)).unwrap_or(StyleTok::INHERIT),
            bg: StyleTok::INHERIT,
            ..CellStyle::default()
        },
    );
}
