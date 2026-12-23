//! The closed, versioned on-disk model for a user theme.
//!
//! User themes deliberately contain only editable base roles.  Structural
//! extension tokens are derived by [`crate::theme::extend_palette`] when the
//! theme is resolved, so a saved theme cannot become stale as the palette
//! contract grows.

use serde::{Deserialize, Serialize};

/// The only user-theme file format currently understood by thegn.
pub const USER_THEME_VERSION: u16 = 2;
pub const LEGACY_USER_THEME_VERSION: u16 = 1;

/// Metadata stored in the `[meta]` table of a user theme.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UserThemeMeta {
    pub name: String,
    /// Stable, versioned identity. Missing only in legacy version 1 files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<crate::theme_identity::ThemeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// Editable surface, text, frame, accent, and focus roles.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UserThemeColors {
    pub bg0: String,
    pub bg1: String,
    pub panel: String,
    pub panel2: String,
    pub raise: String,
    pub border: String,
    pub text: String,
    pub dim: String,
    pub faint: String,
    pub ghost: String,
    pub accent: String,
    pub focus: String,
}

/// The eight semantic hue roles used by chrome.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UserThemeHues {
    pub teal: String,
    pub magenta: String,
    pub purple: String,
    pub green: String,
    pub amber: String,
    pub red: String,
    pub blue: String,
    pub orange: String,
}

/// A validated user theme file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UserTheme {
    pub version: u16,
    pub meta: UserThemeMeta,
    pub colors: UserThemeColors,
    pub hues: UserThemeHues,
}

pub(crate) fn safe_theme_name(name: &str) -> bool {
    !name.chars().any(|character| {
        character.is_control()
            || matches!(
                character,
                '\u{00ad}'
                    | '\u{061c}'
                    | '\u{180e}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}'
                    | '\u{feff}'
            )
    })
}

/// Render untrusted file text for an error message. Control and non-printing
/// characters (the same set [`UserTheme::validate`] refuses in names) are
/// escaped as `\u{..}` so a hostile file cannot reach the terminal through a
/// diagnostic, and the result is bounded to `max_chars` characters.
/// `keep_newlines` preserves line breaks in multi-line parser messages.
pub(crate) fn display_untrusted(value: &str, max_chars: usize, keep_newlines: bool) -> String {
    let mut out = String::with_capacity(value.len().min(max_chars));
    for (index, character) in value.chars().enumerate() {
        if index == max_chars {
            out.push('…');
            break;
        }
        let mut buffer = [0; 4];
        if (keep_newlines && character == '\n')
            || safe_theme_name(character.encode_utf8(&mut buffer))
        {
            out.push(character);
        } else {
            out.extend(character.escape_unicode());
        }
    }
    out
}

/// Errors returned while decoding or validating a user-theme TOML file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserThemeError {
    Toml(String),
    UnsupportedVersion(u16),
    InvalidHex { field: String, value: String },
    EmptyName,
    UnsafeName,
    InvalidId,
}

impl std::fmt::Display for UserThemeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Toml(error) => write!(
                f,
                "invalid user theme TOML: {}",
                display_untrusted(error, 1024, true)
            ),
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported user theme version {version}")
            }
            Self::InvalidHex { field, value } => write!(
                f,
                "invalid hex color for {}: {}",
                display_untrusted(field, 64, false),
                display_untrusted(value, 64, false)
            ),
            Self::EmptyName => f.write_str("user theme name must not be empty"),
            Self::UnsafeName => {
                f.write_str("user theme name contains control or non-printing data")
            }
            Self::InvalidId => f.write_str("user theme ID is missing or invalid for its version"),
        }
    }
}

impl std::error::Error for UserThemeError {}

impl UserTheme {
    /// Construct a complete user theme from a resolved palette.
    pub fn from_palette(name: impl Into<String>, palette: &crate::theme::Palette) -> Self {
        let name = name.into();
        Self {
            version: USER_THEME_VERSION,
            meta: UserThemeMeta {
                id: Some(crate::theme_identity::ThemeId::new()),
                name,
                variant: None,
                origin: None,
            },
            colors: UserThemeColors {
                bg0: crate::theme_resolve::rgb_to_hex(&palette.bg0),
                bg1: crate::theme_resolve::rgb_to_hex(&palette.bg1),
                panel: crate::theme_resolve::rgb_to_hex(&palette.panel),
                panel2: crate::theme_resolve::rgb_to_hex(&palette.panel2),
                raise: crate::theme_resolve::rgb_to_hex(&palette.raise),
                border: crate::theme_resolve::rgb_to_hex(&palette.border),
                text: crate::theme_resolve::rgb_to_hex(&palette.text),
                dim: crate::theme_resolve::rgb_to_hex(&palette.dim),
                faint: crate::theme_resolve::rgb_to_hex(&palette.faint),
                ghost: crate::theme_resolve::rgb_to_hex(&palette.ghost),
                accent: crate::theme_resolve::rgb_to_hex(&palette.accent),
                focus: crate::theme_resolve::rgb_to_hex(&palette.focus),
            },
            hues: UserThemeHues {
                teal: crate::theme_resolve::rgb_to_hex(&palette.hues.teal),
                magenta: crate::theme_resolve::rgb_to_hex(&palette.hues.magenta),
                purple: crate::theme_resolve::rgb_to_hex(&palette.hues.purple),
                green: crate::theme_resolve::rgb_to_hex(&palette.hues.green),
                amber: crate::theme_resolve::rgb_to_hex(&palette.hues.amber),
                red: crate::theme_resolve::rgb_to_hex(&palette.hues.red),
                blue: crate::theme_resolve::rgb_to_hex(&palette.hues.blue),
                orange: crate::theme_resolve::rgb_to_hex(&palette.hues.orange),
            },
        }
    }

    /// Decode and validate a user theme from TOML.
    pub fn from_toml(text: &str) -> Result<Self, UserThemeError> {
        let theme: Self =
            toml::from_str(text).map_err(|error| UserThemeError::Toml(error.to_string()))?;
        theme.validate()?;
        Ok(theme)
    }

    /// Serialize this theme in the stable user-theme format.
    pub fn to_toml(&self) -> Result<String, UserThemeError> {
        self.validate()?;
        let mut current = self.clone();
        current.ensure_identity();
        current.validate()?;
        toml::to_string_pretty(&current).map_err(|error| UserThemeError::Toml(error.to_string()))
    }

    /// Return the persisted ID, or the deterministic ID used to read a legacy file.
    pub fn id(&self) -> crate::theme_identity::ThemeId {
        self.meta
            .id
            .clone()
            .unwrap_or_else(|| crate::theme_identity::ThemeId::for_name(&self.meta.name))
    }

    /// Upgrade a legacy model before writing it as the current file version.
    pub fn ensure_identity(&mut self) {
        self.version = USER_THEME_VERSION;
        if self.meta.id.is_none() {
            self.meta.id = Some(crate::theme_identity::ThemeId::for_name(&self.meta.name));
        }
    }

    /// Validate the closed model before handing it to a host provider.
    pub fn validate(&self) -> Result<(), UserThemeError> {
        if self.version != USER_THEME_VERSION && self.version != LEGACY_USER_THEME_VERSION {
            return Err(UserThemeError::UnsupportedVersion(self.version));
        }
        match (&self.meta.id, self.version) {
            (None, LEGACY_USER_THEME_VERSION) => {}
            (Some(id), USER_THEME_VERSION) if id.is_valid() => {}
            _ => return Err(UserThemeError::InvalidId),
        }
        if self.meta.name.trim().is_empty() {
            return Err(UserThemeError::EmptyName);
        }
        if !safe_theme_name(&self.meta.name) {
            return Err(UserThemeError::UnsafeName);
        }
        let fields = [
            ("colors.bg0", &self.colors.bg0),
            ("colors.bg1", &self.colors.bg1),
            ("colors.panel", &self.colors.panel),
            ("colors.panel2", &self.colors.panel2),
            ("colors.raise", &self.colors.raise),
            ("colors.border", &self.colors.border),
            ("colors.text", &self.colors.text),
            ("colors.dim", &self.colors.dim),
            ("colors.faint", &self.colors.faint),
            ("colors.ghost", &self.colors.ghost),
            ("colors.accent", &self.colors.accent),
            ("colors.focus", &self.colors.focus),
            ("hues.teal", &self.hues.teal),
            ("hues.magenta", &self.hues.magenta),
            ("hues.purple", &self.hues.purple),
            ("hues.green", &self.hues.green),
            ("hues.amber", &self.hues.amber),
            ("hues.red", &self.hues.red),
            ("hues.blue", &self.hues.blue),
            ("hues.orange", &self.hues.orange),
        ];
        for (field, value) in fields {
            if crate::theme_resolve::normalize_hex(value).is_none() {
                return Err(UserThemeError::InvalidHex {
                    field: field.into(),
                    value: value.clone(),
                });
            }
        }
        Ok(())
    }

    /// Resolve this theme through the shared palette derivation seam.
    pub fn palette(&self) -> Result<crate::theme::Palette, UserThemeError> {
        crate::theme_resolve::palette_from_user_theme(self)
    }
}

/// Resolve a valid user theme to a complete palette. Invalid programmatically
/// constructed values fall back to the normal palette; file input uses
/// [`UserTheme::from_toml`] and therefore reports those errors instead.
pub fn to_palette(theme: &UserTheme) -> crate::theme::Palette {
    theme.palette().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{Palette, extend_palette};

    #[test]
    fn user_theme_round_trips_toml_and_keeps_closed_shape() {
        let mut palette = Palette::default();
        extend_palette(&mut palette);
        let theme = UserTheme::from_palette("paperback", &palette);
        let text = theme.to_toml().unwrap();
        let decoded = UserTheme::from_toml(&text).unwrap();
        assert_eq!(decoded, theme);
        assert!(UserTheme::from_toml(&text.replace("version = 2", "version = 3")).is_err());
        assert!(UserTheme::from_toml(&format!("{text}\nextra = true\n")).is_err());
        let legacy = text
            .replace("version = 2", "version = 1")
            .lines()
            .filter(|line| !line.starts_with("id = "))
            .collect::<Vec<_>>()
            .join("\n");
        let legacy = UserTheme::from_toml(&legacy).unwrap();
        assert!(legacy.meta.id.is_none());
        // New identities are independent of the name (THE-511-S3); a legacy
        // file without an ID reads as the name-derived migration ID.
        assert_eq!(
            legacy.id(),
            crate::theme_identity::ThemeId::for_name("paperback")
        );
    }

    #[test]
    fn serialization_upgrades_only_valid_legacy_themes() {
        let current = UserTheme::from_palette("legacy", &Palette::default());
        let mut legacy = current.clone();
        legacy.version = LEGACY_USER_THEME_VERSION;
        legacy.meta.id = None;
        let serialized = legacy.to_toml().unwrap();
        let upgraded = UserTheme::from_toml(&serialized).unwrap();
        assert_eq!(upgraded.version, USER_THEME_VERSION);
        assert_eq!(
            upgraded.id(),
            crate::theme_identity::ThemeId::for_name("legacy")
        );

        let mut unsupported = current.clone();
        unsupported.version = USER_THEME_VERSION + 1;
        assert!(matches!(
            unsupported.to_toml(),
            Err(UserThemeError::UnsupportedVersion(_))
        ));

        let mut missing_current_id = current;
        missing_current_id.meta.id = None;
        assert_eq!(missing_current_id.to_toml(), Err(UserThemeError::InvalidId));
    }

    #[test]
    fn hostile_theme_file_errors_escape_control_characters() {
        let text = UserTheme::from_palette("hostile", &Palette::default())
            .to_toml()
            .unwrap();
        let bad_hex = text.replacen("bg0 = \"", "bg0 = \"\\u001b]0;pwned\\u0007", 1);
        let raw_toml = text.replacen("name = \"hostile\"", "name = \"\u{1b}[2J\"", 1);
        for input in [bad_hex, raw_toml] {
            let error = UserTheme::from_toml(&input).unwrap_err();
            let rendered = error.to_string();
            assert!(
                !rendered.chars().any(|c| c.is_control() && c != '\n'),
                "{error:?} rendered raw control text: {rendered:?}"
            );
            assert!(rendered.contains("\\u{1b}"), "{rendered:?}");
        }
    }

    #[test]
    fn user_theme_has_only_editable_roles_and_resolves_extensions() {
        let mut palette = Palette::default();
        palette.ghost2.clear();
        palette.ghost3.clear();
        palette.shadow_bg.clear();
        palette.shadow_fg.clear();
        let theme = UserTheme::from_palette("derived", &palette);
        let resolved = crate::theme_resolve::palette_from_user_theme(&theme).unwrap();
        assert!(!resolved.ghost2.is_empty());
        assert!(!resolved.ghost3.is_empty());
        assert!(!resolved.shadow_bg.is_empty());
        assert!(
            crate::theme_contrast::audit(&resolved, crate::theme_contrast::Bar::Preset)
                .iter()
                .all(|finding| finding.ratio.is_finite())
        );
    }
}
