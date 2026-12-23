//! Stable identity rules shared by theme storage, catalogs, and resolution.

use unicode_normalization::UnicodeNormalization;

/// Opaque, versioned identity persisted with each user theme.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct ThemeId(String);

impl Default for ThemeId {
    /// A fresh independent identity, as [`ThemeId::new`].
    fn default() -> Self {
        Self::new()
    }
}

impl ThemeId {
    /// Derive the migration ID for a legacy theme from its exact NFC name.
    pub fn for_name(name: &str) -> Self {
        use sha2::{Digest, Sha256};

        let normalized = name.nfc().collect::<String>();
        let digest = Sha256::digest(normalized.as_bytes());
        let hex = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        Self(format!("theme-v1-{hex}"))
    }

    /// Create an independent identity for a newly-authored theme.
    pub fn new() -> Self {
        use sha2::{Digest, Sha256};
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let sequence = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let digest =
            Sha256::digest(format!("{}:{timestamp}:{sequence}", std::process::id()).as_bytes());
        let hex = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        Self(format!("theme-v1-{hex}"))
    }

    /// Parse and validate an externally supplied versioned ID.
    pub fn parse(value: &str) -> Option<Self> {
        let id = Self(value.to_owned());
        id.is_valid().then_some(id)
    }

    /// Whether the ID uses a supported versioned encoding.
    pub fn is_valid(&self) -> bool {
        self.0.strip_prefix("theme-v1-").is_some_and(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        })
    }

    /// Borrow the serialized ID string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ThemeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Result of resolving a selection against the user-theme side of a catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeSelectionError {
    Ambiguous,
}

/// Shared ID-backed view used by config resolution, CLI, and interactive UI.
pub struct ThemeCatalog<'a> {
    users: &'a [crate::theme_user::UserTheme],
}

impl<'a> ThemeCatalog<'a> {
    /// Build a lookup view over the currently loaded, validated user themes.
    pub fn new(users: &'a [crate::theme_user::UserTheme]) -> Self {
        Self { users }
    }

    /// Resolve an ID, or an unambiguous legacy name selection.
    pub fn resolve_user(
        &self,
        selection: &str,
    ) -> Result<Option<&'a crate::theme_user::UserTheme>, ThemeSelectionError> {
        let id_candidates = ThemeId::parse(selection).map(|id| {
            self.users
                .iter()
                .filter(move |theme| theme.id() == id)
                .collect::<Vec<_>>()
        });
        // Normalize the selection once, not once per loaded theme.
        let key = identity(selection);
        let name_candidates = self
            .users
            .iter()
            .filter(|theme| identity(&theme.meta.name) == key)
            .collect::<Vec<_>>();
        let candidates = match id_candidates {
            Some(ids) if !ids.is_empty() && !name_candidates.is_empty() => {
                if ids
                    .iter()
                    .any(|id| name_candidates.iter().any(|name| id.id() == name.id()))
                {
                    ids
                } else {
                    return Err(ThemeSelectionError::Ambiguous);
                }
            }
            Some(ids) if !ids.is_empty() => ids,
            _ => name_candidates,
        };
        match candidates.as_slice() {
            [] => Ok(None),
            [theme] => Ok(Some(*theme)),
            _ => Err(ThemeSelectionError::Ambiguous),
        }
    }
}

/// Return the normalized legacy-name lookup key and filename slug.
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
    builtin_named(name).is_some()
}

/// The built-in preset whose identity `name` claims, normalizing `name` once
/// rather than once per preset.
pub fn builtin_named(name: &str) -> Option<&'static str> {
    let key = identity(name);
    crate::theme::PRESETS
        .iter()
        .copied()
        .find(|preset| identity(preset) == key)
}

#[cfg(test)]
mod tests {
    use super::{ThemeId, builtin_named, identity, is_builtin, matches};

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

    /// The hoisted single-normalization lookup returns the canonical preset
    /// for every alias spelling and agrees with pairwise `matches`.
    #[test]
    fn builtin_named_resolves_aliases_to_the_canonical_preset() {
        for preset in crate::theme::PRESETS {
            let shouted = preset.to_ascii_uppercase().replace('-', "_");
            assert_eq!(builtin_named(&shouted), Some(*preset), "{shouted}");
            assert_eq!(
                builtin_named(&shouted),
                crate::theme::PRESETS
                    .iter()
                    .copied()
                    .find(|name| matches(name, &shouted))
            );
        }
        assert_eq!(builtin_named("definitely-not-a-theme"), None);
        assert_eq!(builtin_named(""), None);
    }

    #[test]
    fn theme_ids_are_versioned_and_unicode_canonical() {
        assert!(ThemeId::for_name("Café").is_valid());
        assert_eq!(ThemeId::for_name("Café"), ThemeId::for_name("Cafe\u{301}"));
        assert!(ThemeId::parse("theme-v2-not-an-id").is_none());
    }

    #[test]
    fn id_shaped_legacy_names_resolve_as_names_and_id_name_conflicts_are_ambiguous() {
        let name = format!("theme-v1-{}", "a".repeat(64));
        let legacy_name = crate::theme_user::UserTheme::from_palette(
            name.clone(),
            &crate::theme::Palette::default(),
        );
        let catalog = super::ThemeCatalog::new(std::slice::from_ref(&legacy_name));
        assert_eq!(
            catalog.resolve_user(&name).unwrap().map(|theme| theme.id()),
            Some(legacy_name.id())
        );

        let id_owner = crate::theme_user::UserTheme::from_palette(
            "ID owner",
            &crate::theme::Palette::default(),
        );
        let mut id_owner = id_owner;
        id_owner.meta.id = Some(ThemeId::parse(&name).unwrap());
        let conflict = [legacy_name, id_owner];
        assert_eq!(
            super::ThemeCatalog::new(&conflict).resolve_user(&name),
            Err(super::ThemeSelectionError::Ambiguous)
        );
    }
}
