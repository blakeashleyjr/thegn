//! Display-width helpers for the worker renderers (cell-accurate, so wide
//! glyphs never push a row past its width).

use unicode_width::UnicodeWidthChar;
use unicode_width::UnicodeWidthStr;

/// Display width of `text` in terminal cells.
pub(crate) fn width(text: &str) -> usize {
    UnicodeWidthStr::width(display_text(text).as_str())
}

/// Escape terminal controls before a provider value is measured or painted.
/// Visible escapes keep tabs and line breaks understandable without letting
/// untrusted text move the cursor or alter the pane layout.
pub(crate) fn display_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            out.push_str(&format!("\\u{{{:x}}}", ch as u32));
        } else {
            out.push(ch);
        }
    }
    out
}

/// Truncate `text` to at most `max` cells, ending in the active ellipsis when cut.
pub(crate) fn truncate(text: &str, max: usize) -> String {
    let text = display_text(text);
    if UnicodeWidthStr::width(text.as_str()) <= max {
        return text;
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let ellipsis = crate::caps::active_glyphs().ellipsis;
    let ellipsis_width = UnicodeWidthStr::width(ellipsis);
    if max < ellipsis_width {
        return ellipsis.chars().take(max).collect();
    }
    let mut used = 0;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > max.saturating_sub(ellipsis_width) {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push_str(ellipsis);
    out
}

/// Truncate then right-pad `text` to exactly `cols` cells.
pub(crate) fn fit(text: &str, cols: usize) -> String {
    let mut out = truncate(text, cols);
    let pad = cols.saturating_sub(width(&out));
    out.extend(std::iter::repeat_n(' ', pad));
    out
}

/// `left` and `right` on one row of exactly `cols` cells. The right part wins
/// when space is short; the left part is truncated first.
pub(crate) fn spread(left: &str, right: &str, cols: usize) -> String {
    let left = display_text(left);
    let right = display_text(right);
    let right_w = UnicodeWidthStr::width(right.as_str());
    if right_w + 1 > cols {
        return fit(&right, cols);
    }
    let left = truncate(&left, cols - right_w - 1);
    let gap = cols - width(&left) - right_w;
    let mut out = left;
    out.extend(std::iter::repeat_n(' ', gap));
    out.push_str(&right);
    out
}

/// Hard-wrap one logical line into rows of at most `cols` cells. Controls are
/// escaped so provider text cannot move the cursor.
pub(crate) fn wrap(text: &str, cols: usize) -> Vec<String> {
    let cols = cols.max(1);
    let mut rows = Vec::new();
    let mut cur = String::new();
    let mut used = 0;
    for ch in display_text(text).chars() {
        let w = ch.width().unwrap_or(0);
        let ch = if w > cols { '?' } else { ch };
        let w = ch.width().unwrap_or(0);
        if used + w > cols {
            rows.push(std::mem::take(&mut cur));
            used = 0;
        }
        cur.push(ch);
        used += w;
    }
    rows.push(cur);
    rows
}

/// Wrap a line while retaining only its newest `limit` visual rows.
pub(crate) fn wrap_tail(text: &str, cols: usize, limit: usize) -> Vec<String> {
    let cols = cols.max(1);
    let limit = limit.max(1);
    let mut rows = std::collections::VecDeque::with_capacity(limit.min(32));
    let mut cur = String::new();
    let mut used = 0;
    for ch in display_text(text).chars() {
        let width = ch.width().unwrap_or(0);
        let ch = if width > cols { '?' } else { ch };
        let width = ch.width().unwrap_or(0);
        if used + width > cols {
            if rows.len() == limit {
                drop(rows.pop_front());
            }
            rows.push_back(std::mem::take(&mut cur));
            used = 0;
        }
        cur.push(ch);
        used += width;
    }
    if rows.len() == limit {
        drop(rows.pop_front());
    }
    rows.push_back(cur);
    rows.into_iter().collect()
}

/// Format a dollar amount for a row.
pub(crate) fn usd(amount: f64) -> String {
    format!("${amount:.2}")
}

/// Well-known bearer-token prefixes. A provider transcript is prose, so a
/// token often appears as a bare word that the shared key/value redactor
/// cannot recognize by shape.
const TOKEN_PREFIXES: [&str; 12] = [
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "sk-ant-",
    "sk-proj-",
    "xoxb-",
    "xoxp-",
    "AKIA",
];

/// Redact provider text for display: the shared redactor
/// (`thegn_core::log_redact::redact_text`) first, then any whitespace-separated
/// word carrying a well-known token prefix.
pub(crate) fn redact(text: &str) -> String {
    let shared = thegn_core::log_redact::redact_text(text);
    let mut out = String::with_capacity(shared.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        if word_is_token(word) {
            out.push_str(thegn_core::log_redact::REDACTED);
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for ch in shared.chars() {
        if ch.is_whitespace() {
            flush(&mut word, &mut out);
            out.push(ch);
        } else {
            word.push(ch);
        }
    }
    flush(&mut word, &mut out);
    out
}

fn word_is_token(word: &str) -> bool {
    TOKEN_PREFIXES.iter().any(|prefix| {
        word.match_indices(prefix).any(|(at, _)| {
            let starts_word = word[..at]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            let rest = &word[at + prefix.len()..];
            starts_word && rest.chars().filter(|c| c.is_ascii_alphanumeric()).count() >= 12
        })
    })
}
