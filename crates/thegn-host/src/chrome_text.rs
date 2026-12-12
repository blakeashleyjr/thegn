//! Text sanitization for terminal chrome render boundaries.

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
