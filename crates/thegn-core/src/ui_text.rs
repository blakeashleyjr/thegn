//! Renderer-independent text measurement shared by UI layout contracts.
//!
//! This module returns terminal display cells only. It does not shape glyphs,
//! resolve fonts, apply colors, or paint; each frontend remains responsible
//! for rendering text into those measured cells.

use unicode_width::UnicodeWidthStr;

/// Display width of plain text in terminal cells.
///
/// Wide CJK characters count as two cells and combining marks count as zero,
/// matching the cell grid used by the native terminal frontend.
pub fn text_cells(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

#[cfg(test)]
mod tests {
    use super::text_cells;

    #[test]
    fn measures_terminal_cells_not_utf8_characters() {
        assert_eq!(text_cells("hello"), 5);
        assert_eq!(text_cells("你好"), 4);
        assert_eq!(text_cells("e\u{301}"), 1);
    }
}
