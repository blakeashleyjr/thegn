//! Shared sanitizers for untrusted text that reaches terminal-facing surfaces.

use std::borrow::Cow;

/// Replace terminal controls and neutralize bidi/invisible formatting controls.
///
/// Line breaks become visible replacement characters so one hostile value
/// cannot create additional rows. Joiners, variation selectors, combining
/// marks, RTL letters, and ordinary text remain unchanged.
pub fn display_text(text: &str) -> Cow<'_, str> {
    sanitize(text)
}

/// Keep log line formatting while making control sequences inert and removing
/// bidi/invisible formatting controls.
pub fn log_text(text: &str) -> Cow<'_, str> {
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        // Line/paragraph separators are in `is_format`'s range, so they must be
        // replaced before the removal below or they silently join two lines.
        if matches!(ch as u32, 0x2028 | 0x2029) {
            changed = true;
            out.push('\u{FFFD}');
            continue;
        }
        if is_format(ch) {
            changed = true;
            continue;
        }
        let crlf = ch == '\r' && chars.peek().is_some_and(|next| *next == '\n');
        if ch.is_control() && !matches!(ch, '\n' | '\t') && !crlf {
            changed = true;
            match ch {
                '\u{1b}' => out.push_str("^["),
                '\u{7f}' => out.push_str("^?"),
                _ => push_unicode_escape(&mut out, ch),
            }
        } else {
            out.push(ch);
        }
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

/// Whether a scalar can alter the apparent order or shape of terminal text.
pub fn is_format(ch: char) -> bool {
    matches!(ch as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 |
        0x08E2 | 0x180E | 0x200B | 0x200E..=0x200F | 0x2028..=0x202E | 0x2060..=0x2064 |
        0x2066..=0x206F | 0xFEFF | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD |
        0x13430..=0x1343F | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A | 0xE0001 |
        0xE0020..=0xE007F)
}

/// Whether terminal-facing output must replace or escape this scalar.
pub fn is_terminal_sensitive(ch: char) -> bool {
    ch.is_control() || is_format(ch)
}

fn push_unicode_escape(output: &mut String, ch: char) {
    output.push_str(&format!("\\u{{{:x}}}", ch as u32));
}

fn sanitize(text: &str) -> Cow<'_, str> {
    fn replacement(ch: char) -> Option<char> {
        let code = ch as u32;
        if ch.is_control() || is_format(ch) || matches!(code, 0x2028 | 0x2029) {
            Some('\u{FFFD}')
        } else {
            None
        }
    }

    let needs_change = |ch: char| replacement(ch).is_some();
    let Some((first_index, first_char)) = text.char_indices().find(|(_, ch)| needs_change(*ch))
    else {
        return Cow::Borrowed(text);
    };

    let mut clean = String::with_capacity(text.len());
    clean.push_str(&text[..first_index]);
    if let Some(replacement) = replacement(first_char) {
        clean.push(replacement);
    }
    for ch in text[first_index + first_char.len_utf8()..].chars() {
        if let Some(replacement) = replacement(ch) {
            clean.push(replacement);
        } else {
            clean.push(ch);
        }
    }
    Cow::Owned(clean)
}

#[cfg(test)]
mod tests {
    use super::{display_text, log_text};

    #[test]
    fn display_text_neutralizes_controls_and_bidi_without_changing_width() {
        let clean = display_text("a\u{202e}\n\u{1b}[31mb");
        assert_eq!(clean, "a\u{FFFD}\u{FFFD}\u{FFFD}[31mb");
        // Every replacement is one narrow cell, so the char count is the width
        // (`thegn-core`'s `ui_text::text_cells` is not reachable from this crate).
        assert_eq!(clean.chars().count(), 9);
    }

    #[test]
    fn log_text_preserves_line_formatting_and_neutralizes_bidi() {
        assert_eq!(log_text("one\r\ntwo\t\u{202e}"), "one\r\ntwo\t");
        assert_eq!(log_text("x\u{1b}[2J"), "x^[[2J");
        assert_eq!(log_text("x\u{9b}z"), "x\\u{9b}z");
        assert_eq!(display_text("a\u{00ad}\u{fff9}b"), "a\u{FFFD}\u{FFFD}b");
    }

    #[test]
    fn log_text_replaces_line_separators_instead_of_joining_words() {
        assert_eq!(log_text("a\u{2028}b\u{2029}c"), "a\u{FFFD}b\u{FFFD}c");
    }

}
