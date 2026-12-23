//! Calendar display values are separate from provider values: filtering,
//! recurrence, URLs and semantic round-trip must keep their original text.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Each field has an independent scalar/cell limit. Input scanning also stops
/// after 4096 scalars, so a huge control/combining prefix cannot monopolize draw.
#[derive(Debug, Clone, Copy)]
pub enum Field {
    Title,
    Calendar,
    Location,
    Organizer,
    Category,
    Url,
    ExtensionLabel,
    ClockLabel,
    Reminder,
}

impl Field {
    pub const fn budget(self) -> (usize, usize) {
        match self {
            Self::Title | Self::Location | Self::Organizer => (256, 256),
            Self::Calendar | Self::Category | Self::ExtensionLabel | Self::ClockLabel => (64, 64),
            Self::Url => (256, 256),
            Self::Reminder => (512, 512),
        }
    }
}

/// Bidi overrides/isolation and invisible separators must not disguise field
/// boundaries. ZWJ/ZWNJ and variation selectors remain available for legitimate
/// script shaping/emoji. C0/C1 controls and all whitespace become separators.
fn separator(c: char) -> bool {
    c.is_control()
        || c.is_whitespace()
        || matches!(c,
        '\u{00ad}' | '\u{061c}' | '\u{180e}' | '\u{200b}' | '\u{200e}' | '\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayText(String);

impl DisplayText {
    pub fn new(raw: &str, field: Field) -> Self {
        let (scalar_limit, cell_limit) = field.budget();
        let mut candidate = String::new();
        let mut scalars = 0;
        let mut space = false;
        for c in raw.chars().take(4096) {
            if separator(c) {
                space = !candidate.is_empty();
                continue;
            }
            // A leading combining character must not attach to an adjacent
            // field's last terminal cell. Keep marks after our own base text.
            if candidate.is_empty() && UnicodeWidthChar::width(c).unwrap_or(0) == 0 {
                continue;
            }
            let padding = usize::from(space);
            if scalars + padding + 1 > scalar_limit {
                break;
            }
            if space {
                candidate.push(' ');
            }
            candidate.push(c);
            scalars += padding + 1;
            space = false;
        }
        // Measure the completed scalar-bounded candidate first. Appending a
        // variation selector can change the width of the preceding character,
        // so truncating at the first over-budget prefix can discard a sequence
        // that fits as a whole. The common fitting path takes one linear scan.
        if UnicodeWidthStr::width(candidate.as_str()) <= cell_limit {
            return Self(candidate);
        }

        // Only over-budget candidates need a prefix search. Keep the longest
        // scalar prefix that fits, measuring whole strings so completed
        // Unicode sequences use the same width model as the host.
        let mut last_fitting_end = 0;
        for (end, _) in candidate.char_indices().skip(1) {
            if UnicodeWidthStr::width(&candidate[..end]) <= cell_limit {
                last_fitting_end = end;
            }
        }
        candidate.truncate(last_fitting_end);
        // The cut can land right after a separator's space; a field never
        // ends in one (and keeping it would make the policy non-idempotent).
        while candidate.ends_with(' ') {
            candidate.pop();
        }
        Self(candidate)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn into_string(self) -> String {
        self.0
    }
    /// The same unicode-width model used by the host's cell measurements.
    pub fn cells(&self) -> usize {
        UnicodeWidthStr::width(self.0.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_and_invisible_boundaries_become_single_spaces() {
        let raw = "\r\n  alpha\t\x1b\x07\u{85}beta\u{202e}gamma\u{2066}delta\u{200b} \n";
        assert_eq!(
            DisplayText::new(raw, Field::Title).as_str(),
            "alpha beta gamma delta"
        );
        assert_eq!(raw.as_bytes()[0], b'\r'); // semantic input remains untouched
    }

    #[test]
    fn common_emoji_shaping_wide_text_and_combining_marks_survive() {
        let raw = "👩‍💻 ❤️ 中文 cafe\u{301} فارسی\u{200c}زبان";
        let text = DisplayText::new(raw, Field::Title);
        assert_eq!(text.as_str(), raw);
        assert_eq!(text.cells(), UnicodeWidthStr::width(raw));
        assert_eq!(
            DisplayText::new("\u{301}\u{200d}safe", Field::Title).as_str(),
            "safe"
        );
    }

    #[test]
    fn completed_variation_selector_sequence_is_measured_before_truncation() {
        let raw = format!("{}a❤\u{fe0f}⌚\u{fe0e}", "界".repeat(126));
        let text = DisplayText::new(&raw, Field::Title);
        assert_eq!(text.as_str(), raw);
        assert_eq!(text.cells(), 256);
    }

    #[test]
    fn every_field_has_independent_scalar_cell_and_input_limits() {
        for field in [
            Field::Title,
            Field::Calendar,
            Field::Location,
            Field::Organizer,
            Field::Category,
            Field::Url,
            Field::ExtensionLabel,
            Field::ClockLabel,
            Field::Reminder,
        ] {
            for raw in [
                "界".repeat(10000),
                "a\u{301}".repeat(10000),
                "\n".repeat(10000),
                "x".repeat(10000),
            ] {
                let text = DisplayText::new(&raw, field);
                let (scalars, cells) = field.budget();
                assert!(text.as_str().chars().count() <= scalars);
                assert!(text.cells() <= cells);
                assert!(!text.as_str().chars().any(char::is_control));
                assert_eq!(text.as_str(), text.as_str().trim());
            }
        }
        assert!(
            DisplayText::new(&format!("{}hidden", "\n".repeat(4096)), Field::Title)
                .as_str()
                .is_empty()
        );
    }

    #[test]
    fn cell_budget_uses_the_same_string_width_as_cells() {
        // `❤` is one cell alone but `❤` + VS16 renders two; summing per-char
        // widths let this title measure 341 cells against a 256-cell budget.
        for field in [Field::Title, Field::Calendar, Field::Reminder] {
            let raw = "❤\u{fe0f}界".repeat(400);
            let text = DisplayText::new(&raw, field);
            assert!(
                text.cells() <= field.budget().1,
                "{field:?}: {}",
                text.cells()
            );
            assert!(!text.as_str().is_empty());
        }
    }

    #[test]
    fn cell_truncation_never_leaves_a_trailing_space() {
        // 128 wide words: 255 scalars (128 wide characters plus 127 spaces)
        // but 383 cells, so the cell cut applies, and the longest fitting
        // prefix ("界 " x 85, 255 cells) ends on the separator space.
        let raw = "界 ".repeat(300);
        let text = DisplayText::new(&raw, Field::Title);
        assert_eq!(text.as_str(), "界 ".repeat(85).trim_end());
        assert_eq!(text.cells(), 254);
        assert_eq!(DisplayText::new(text.as_str(), Field::Title), text);
    }

    #[test]
    fn policy_is_idempotent() {
        let raw = "\n a\r\nb\t界\u{202e} 👩‍💻  ".repeat(400);
        let first = DisplayText::new(&raw, Field::Title);
        assert_eq!(DisplayText::new(first.as_str(), Field::Title), first);
    }
}
