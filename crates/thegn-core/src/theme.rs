//! The thegn design system, re-exported from `thegn-proto`, plus the
//! agent-glyph resolver that needs core's config enum.
//!
//! The palette, roles, presets and escape helpers live in `thegn_proto::theme`
//! so a client that cannot link core — a browser or a phone — renders with
//! the same tokens. What stays here depends on [`crate::config::AgentGlyphs`].

pub use thegn_proto::theme::*;

/// Resolve the render style from the `[theme] agent_glyphs` preference and the
/// terminal's detected glyph level. Pure (no I/O) so it is unit-testable and
/// callable from either core or the host render path.
///
/// - `Letter` → always letters (never risks a tofu box).
/// - `Symbol` → symbols, but degrade to letters when the terminal is ASCII-only.
/// - `Auto`   → symbols only on a confirmed-modern emulator (`Full` glyph
///   level); letters on the `Basic`/`Ascii` long tail. Note that even `Full`
///   cannot guarantee a given font carries `⊞`/`↟` — which is why the shipped
///   default is `Letter`, not `Auto`.
pub fn resolve_agent_glyph_style(
    pref: crate::config::AgentGlyphs,
    level: crate::termcaps::UnicodeLevel,
) -> AgentGlyphStyle {
    use crate::config::AgentGlyphs;
    use crate::termcaps::UnicodeLevel;
    match pref {
        AgentGlyphs::Letter => AgentGlyphStyle::Letter,
        AgentGlyphs::Symbol => match level {
            UnicodeLevel::Ascii => AgentGlyphStyle::Letter,
            _ => AgentGlyphStyle::Symbol,
        },
        AgentGlyphs::Auto => match level {
            UnicodeLevel::Full => AgentGlyphStyle::Symbol,
            _ => AgentGlyphStyle::Letter,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_glyph_unknown_name_never_emits_a_control_or_zero_width_lead() {
        use AgentGlyphStyle::{Letter, Symbol};
        for (name, letter, symbol) in [
            ("\u{1b}[31mevil", "?", "•"),
            ("\u{7f}agent", "?", "•"),
            ("\u{600}agent", "?", "•"),
            ("\u{200b}agent", "?", "•"),
            ("\u{301}agent", "?", "•"),
            ("\u{4e00}agent", "?", "•"),
            ("goose", "G", "G"),
            ("\u{e9}clair", "\u{e9}", "\u{e9}"),
        ] {
            assert_eq!(agent_glyph(name, Letter), letter, "{name:?}");
            assert_eq!(agent_glyph(name, Symbol), symbol, "{name:?}");
        }
    }

    #[test]
    fn resolve_agent_glyph_style_matrix() {
        use crate::config::AgentGlyphs;
        use crate::termcaps::UnicodeLevel::{Ascii, Basic, Full};
        let r = resolve_agent_glyph_style;
        // Letter: always letters, whatever the terminal.
        for lvl in [Full, Basic, Ascii] {
            assert_eq!(r(AgentGlyphs::Letter, lvl), AgentGlyphStyle::Letter);
        }
        // Symbol: symbols except when the terminal is ASCII-only.
        assert_eq!(r(AgentGlyphs::Symbol, Full), AgentGlyphStyle::Symbol);
        assert_eq!(r(AgentGlyphs::Symbol, Basic), AgentGlyphStyle::Symbol);
        assert_eq!(r(AgentGlyphs::Symbol, Ascii), AgentGlyphStyle::Letter);
        // Auto: symbols only on a confirmed-modern (Full) emulator.
        assert_eq!(r(AgentGlyphs::Auto, Full), AgentGlyphStyle::Symbol);
        assert_eq!(r(AgentGlyphs::Auto, Basic), AgentGlyphStyle::Letter);
        assert_eq!(r(AgentGlyphs::Auto, Ascii), AgentGlyphStyle::Letter);
    }
}
