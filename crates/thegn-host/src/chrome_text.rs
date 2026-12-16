//! Text sanitization for terminal chrome render boundaries.

use finl_unicode::grapheme_clusters::Graphemes;
use unicode_width::UnicodeWidthStr;

/// Sanitize hostile text at the TUI's final render boundary (THE-507).
///
/// C0/C1 controls, DEL, and line separators become one visible replacement
/// character. Bidi formatting controls and invisible spacing/format controls
/// become visible replacement characters. Joiners, variation selectors,
/// combining marks, RTL letters, and ordinary text remain unchanged. Tag
/// characters are replaced as invisible format controls.
pub(crate) fn chrome_safe_text(text: &str) -> std::borrow::Cow<'_, str> {
    thegn_core::terminal_text::display_text(text)
}

/// Count cells as the terminal surface paints them. The surface reserves one
/// cell for a standalone zero-width grapheme so it can preserve that text.
pub(crate) fn painted_cells(text: &str) -> usize {
    Graphemes::new(text)
        .map(|grapheme| UnicodeWidthStr::width(grapheme).max(1))
        .fold(0usize, usize::saturating_add)
}

/// Return the longest grapheme-safe prefix that fits the terminal surface's
/// painted-cell measure, including its one-cell reservation for zero-width
/// graphemes.
pub(crate) fn take_painted_cols(text: &str, max_cols: usize) -> &str {
    let mut used = 0usize;
    let mut end = 0usize;
    for grapheme in Graphemes::new(text) {
        let width = UnicodeWidthStr::width(grapheme).max(1);
        if used.saturating_add(width) > max_cols {
            break;
        }
        used += width;
        end += grapheme.len();
    }
    &text[..end]
}
