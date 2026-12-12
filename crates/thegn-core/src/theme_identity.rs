//! Stable identity rules shared by theme storage, catalogs, and resolution.

use unicode_normalization::UnicodeNormalization;

/// Return the storage and lookup identity for a theme name.
///
/// Canonical Unicode composition is applied before the shared ASCII slug
/// rules, so equivalent spellings and separator or case variants resolve to
/// the same identity.
pub fn identity(name: &str) -> String {
    let normalized = name.nfc().collect::<String>();
    crate::util::slugify(&normalized)
}

/// Whether two names refer to the same theme identity.
pub fn matches(left: &str, right: &str) -> bool {
    identity(left) == identity(right)
}

/// Whether a name claims the identity of a built-in preset.
pub fn is_builtin(name: &str) -> bool {
    crate::theme::PRESETS
        .iter()
        .any(|preset| matches(name, preset))
}

#[cfg(test)]
mod tests {
    use super::{identity, is_builtin, matches};

    #[test]
    fn identity_normalizes_case_separators_and_unicode() {
        assert_eq!(identity("Night/Sky"), "night-sky");
        assert!(matches("Night/Sky", "night_sky"));
        assert!(matches("Café", "Cafe\u{301}"));
    }

    #[test]
    fn builtin_identity_uses_the_same_normalization() {
        assert!(is_builtin("STORM"));
    }
}
