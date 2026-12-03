//! Shared sanitizers for untrusted text that reaches terminal-facing surfaces.

use std::borrow::Cow;

/// Replace terminal controls and remove bidi/invisible formatting controls.
///
/// Line breaks become visible replacement characters so one hostile value
/// cannot create additional rows. Joiners, variation selectors, combining
/// marks, RTL letters, and ordinary text remain unchanged.
pub fn display_text(text: &str) -> Cow<'_, str> {
    sanitize(text, false)
}

/// Keep log line formatting while making control sequences inert and removing
/// bidi/invisible formatting controls.
pub fn log_text(text: &str) -> Cow<'_, str> {
    sanitize(text, true)
}

fn sanitize(text: &str, preserve_log_formatting: bool) -> Cow<'_, str> {
    fn replacement(ch: char, preserve_log_formatting: bool, is_crlf: bool) -> Option<char> {
        let code = ch as u32;
        if ch.is_control()
            && !(preserve_log_formatting && matches!(ch, '\n' | '\t'))
            && !(preserve_log_formatting && is_crlf)
            || matches!(code, 0x2028 | 0x2029)
        {
            Some('\u{FFFD}')
        } else {
            None
        }
    }

    fn is_removed(ch: char) -> bool {
        matches!(
            ch as u32,
            0x061c
                | 0x200e
                | 0x200f
                | 0x202a..=0x202e
                | 0x2066..=0x2069
                | 0x200b
                | 0x2060..=0x2064
                | 0xfeff
        )
    }

    let needs_change = |byte_index: usize, ch: char| {
        let is_crlf = ch == '\r' && text[byte_index + ch.len_utf8()..].starts_with('\n');
        replacement(ch, preserve_log_formatting, is_crlf).is_some() || is_removed(ch)
    };
    let Some((first_index, first_char)) = text
        .char_indices()
        .find(|(index, ch)| needs_change(*index, *ch))
    else {
        return Cow::Borrowed(text);
    };

    let mut clean = String::with_capacity(text.len());
    clean.push_str(&text[..first_index]);
    let first_is_crlf = first_char == '\r' && text[first_index + 1..].starts_with('\n');
    if let Some(replacement) = replacement(first_char, preserve_log_formatting, first_is_crlf) {
        clean.push(replacement);
    } else if !is_removed(first_char) {
        clean.push(first_char);
    }
    for (relative_index, ch) in text[first_index + first_char.len_utf8()..].char_indices() {
        let byte_index = first_index + first_char.len_utf8() + relative_index;
        let is_crlf = ch == '\r' && text[byte_index + ch.len_utf8()..].starts_with('\n');
        if let Some(replacement) = replacement(ch, preserve_log_formatting, is_crlf) {
            clean.push(replacement);
        } else if !is_removed(ch) {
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
        assert_eq!(clean, "a\u{FFFD}\u{FFFD}[31mb");
        assert_eq!(thegn_core_width(&clean), 8);
    }

    #[test]
    fn log_text_preserves_line_formatting_and_neutralizes_bidi() {
        assert_eq!(log_text("one\r\ntwo\t\u{202e}"), "one\r\ntwo\t");
        assert_eq!(log_text("x\u{1b}[2J"), "x\u{FFFD}[2J");
    }

    fn thegn_core_width(text: &str) -> usize {
        crate::ui_text::text_cells(text)
    }
}
