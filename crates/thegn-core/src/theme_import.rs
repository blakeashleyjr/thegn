//! Pure, bounded Gogh scheme parsing and palette conversion.
//!
//! The host owns path selection and file I/O.  This module receives bytes only
//! and accepts a deliberately narrow flat YAML grammar or a strict JSON object.

use std::collections::BTreeMap;

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

use crate::theme::{Hue, Palette, blend_over, contrast_ratio, extend_palette};
use crate::theme_resolve::normalize_hex;
use crate::theme_user::UserTheme;

/// Maximum size accepted by the pure importer.
pub const MAX_GOGH_BYTES: usize = 64 * 1024;

const FIELDS: &[&str] = &[
    "name",
    "variant",
    "background",
    "foreground",
    "cursor",
    "color_01",
    "color_02",
    "color_03",
    "color_04",
    "color_05",
    "color_06",
    "color_07",
    "color_08",
    "color_09",
    "color_10",
    "color_11",
    "color_12",
    "color_13",
    "color_14",
    "color_15",
    "color_16",
];

/// Metadata the published Gogh scheme files carry (`themes/*.yml` and the
/// `data/themes.json` entries). Accepted as scalar strings and ignored, so a
/// stock Gogh file imports instead of failing as an unknown field.
const IGNORED_FIELDS: &[&str] = &["author", "author_name", "author_url", "hash", "hash_bg"];

fn known_field(key: &str) -> bool {
    FIELDS.contains(&key) || IGNORED_FIELDS.contains(&key)
}

/// All sixteen Gogh ANSI values, retained as normalized hex values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ansi16 {
    pub colors: [String; 16],
}

impl Ansi16 {
    pub fn get(&self, index: usize) -> Option<&str> {
        self.colors.get(index).map(String::as_str)
    }
}

/// Parsed Gogh fields before conversion to thegn's palette roles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoghScheme {
    pub name: String,
    pub variant: Option<String>,
    pub background: String,
    pub foreground: String,
    pub cursor: String,
    pub ansi: Ansi16,
}

/// Structured errors for malformed or unsafe import input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThemeImportError {
    Oversized {
        size: usize,
        max: usize,
    },
    InvalidUtf8,
    InvalidJson(String),
    InvalidYaml {
        line: usize,
        message: String,
    },
    NotAnObject,
    UnknownField(String),
    DuplicateField(String),
    MissingField(String),
    NonStringField(String),
    InvalidVariant(String),
    VariantMismatch {
        variant: String,
        background: String,
        foreground: String,
    },
    UnsafeName,
    InvalidHex {
        field: String,
        value: String,
    },
}

impl std::fmt::Display for ThemeImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Oversized { size, max } => {
                write!(f, "theme import is {size} bytes; maximum is {max}")
            }
            Self::InvalidUtf8 => f.write_str("theme import is not UTF-8"),
            Self::InvalidJson(error) => write!(f, "invalid Gogh JSON: {}", untrusted(error, 512)),
            Self::InvalidYaml { line, message } => {
                write!(f, "invalid Gogh YAML at line {line}: {message}")
            }
            Self::NotAnObject => f.write_str("Gogh import must be an object"),
            Self::UnknownField(field) => {
                write!(f, "unsupported Gogh field: {}", untrusted(field, 64))
            }
            Self::DuplicateField(field) => {
                write!(f, "duplicate Gogh field: {}", untrusted(field, 64))
            }
            Self::MissingField(field) => write!(f, "missing Gogh field: {}", untrusted(field, 64)),
            Self::NonStringField(field) => write!(
                f,
                "Gogh field must be a scalar string: {}",
                untrusted(field, 64)
            ),
            Self::InvalidVariant(value) => {
                write!(f, "unsupported Gogh variant: {}", untrusted(value, 64))
            }
            Self::VariantMismatch {
                variant,
                background,
                foreground,
            } => write!(
                f,
                "Gogh {} variant conflicts with background {} and foreground {}",
                untrusted(variant, 64),
                untrusted(background, 64),
                untrusted(foreground, 64)
            ),
            Self::UnsafeName => {
                f.write_str("Gogh theme name contains control or non-printing data")
            }
            Self::InvalidHex { field, value } => write!(
                f,
                "invalid hex color for {}: {}",
                untrusted(field, 64),
                untrusted(value, 64)
            ),
        }
    }
}

impl std::error::Error for ThemeImportError {}

/// Error text quotes import input; escape it so no file byte reaches the
/// terminal as-is (theming spec: "A hostile file cannot reach the terminal").
fn untrusted(value: &str, max_chars: usize) -> String {
    crate::theme_user::display_untrusted(value, max_chars, false)
}

/// Parse a bounded Gogh YAML or JSON document.
pub fn parse_gogh(input: &[u8]) -> Result<GoghScheme, ThemeImportError> {
    if input.len() > MAX_GOGH_BYTES {
        return Err(ThemeImportError::Oversized {
            size: input.len(),
            max: MAX_GOGH_BYTES,
        });
    }
    let text = std::str::from_utf8(input).map_err(|_| ThemeImportError::InvalidUtf8)?;
    // Editors that save "UTF-8 with BOM" prefix U+FEFF, which is not
    // whitespace: left in place it hides the JSON `{` and glues itself to the
    // first YAML key.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.trim_start().starts_with('{') {
        parse_json(text)
    } else {
        parse_yaml(text)
    }
}

/// Alias used by callers that do not need to name the format.
pub fn parse(input: &[u8]) -> Result<GoghScheme, ThemeImportError> {
    parse_gogh(input)
}

/// Parse and convert a Gogh document to a validated user theme.
pub fn import_gogh(input: &[u8]) -> Result<UserTheme, ThemeImportError> {
    let scheme = parse_gogh(input)?;
    convert_gogh(&scheme)
}

/// Convert a parsed Gogh scheme using the fixed ANSI role table. Contradictory
/// variant metadata is rejected even for callers that construct a scheme
/// directly rather than going through [`parse_gogh`].
pub fn convert_gogh(scheme: &GoghScheme) -> Result<UserTheme, ThemeImportError> {
    validate_variant_contrast(
        scheme.variant.as_deref(),
        &scheme.background,
        &scheme.foreground,
    )?;
    let background = rgb(scheme.background.as_str());
    let foreground = rgb(scheme.foreground.as_str());
    let cursor = rgb(scheme.cursor.as_str());
    let ansi: [String; 16] = std::array::from_fn(|index| rgb(&scheme.ansi.colors[index]));
    let dark_anchor = blend_over(&ansi[0], &ansi[8], 0.35);
    let light_anchor = blend_over(&ansi[15], &ansi[7], 0.35);

    // Surfaces are relative blends, so a light Gogh scheme remains light and
    // a dark scheme remains dark without a hard-coded terminal assumption.
    let mut palette = Palette {
        bg0: background.clone(),
        bg1: blend_over(&dark_anchor, &background, 0.20),
        panel: blend_over(&dark_anchor, &background, 0.34),
        panel_alt: String::new(),
        panel2: blend_over(&light_anchor, &background, 0.20),
        raise: blend_over(&light_anchor, &background, 0.34),
        border: blend_over(&dark_anchor, &light_anchor, 0.50),
        focus: cursor,
        text: foreground,
        dim: blend_over(&rgb(&scheme.foreground), &background, 0.24),
        faint: blend_over(&rgb(&scheme.foreground), &background, 0.48),
        ghost: blend_over(&rgb(&scheme.foreground), &background, 0.68),
        accent: String::new(),
        ghost2: String::new(),
        ghost3: String::new(),
        shadow_bg: String::new(),
        shadow_fg: String::new(),
        chip_fg: String::new(),
        activity_active: String::new(),
        activity_waiting: String::new(),
        activity_done: String::new(),
        hues: crate::theme::Hues::default(),
        heat: Default::default(),
    };

    let pairs = [
        (Hue::Red, 1usize, 9usize),
        (Hue::Green, 2, 10),
        (Hue::Amber, 3, 11),
        (Hue::Blue, 4, 12),
        (Hue::Purple, 5, 13),
        (Hue::Teal, 6, 14),
    ];
    let mut representatives = Vec::with_capacity(pairs.len());
    let mut losers = Vec::with_capacity(pairs.len());
    for (hue, normal, bright) in pairs {
        let normal_color = &ansi[normal];
        let bright_color = &ansi[bright];
        let (winner, loser) = if contrast_ratio(normal_color, &background)
            >= contrast_ratio(bright_color, &background)
        {
            (normal_color, bright_color)
        } else {
            (bright_color, normal_color)
        };
        representatives.push((hue, winner.clone()));
        losers.push(loser.clone());
    }
    for (hue, color) in &representatives {
        match hue {
            Hue::Red => palette.hues.red = color.clone(),
            Hue::Green => palette.hues.green = color.clone(),
            Hue::Amber => palette.hues.amber = color.clone(),
            Hue::Blue => palette.hues.blue = color.clone(),
            Hue::Purple => palette.hues.purple = color.clone(),
            Hue::Teal => palette.hues.teal = color.clone(),
            Hue::Magenta | Hue::Orange => unreachable!(),
        }
    }
    palette.hues.orange = blend_over(&palette.hues.amber, &palette.hues.red, 0.5);
    palette.hues.magenta = blend_over(&palette.hues.purple, &palette.hues.red, 0.5);
    // Fold the unselected bright/normal values into the frame. This keeps
    // every ANSI input meaningful while the six visible hue roles use the
    // higher-contrast member of each pair.
    let loser_mix = average(&losers);
    palette.border = blend_over(&loser_mix, &palette.border, 0.18);
    palette.accent = representatives
        .iter()
        .max_by(|(_, left), (_, right)| {
            contrast_ratio(left, &background).total_cmp(&contrast_ratio(right, &background))
        })
        .map(|(_, color)| color.clone())
        .unwrap_or_else(|| rgb(&scheme.foreground));
    extend_palette(&mut palette);

    let mut theme = UserTheme::from_palette(&scheme.name, &palette);
    theme.meta.variant = scheme.variant.clone();
    Ok(theme)
}

fn parse_json(text: &str) -> Result<GoghScheme, ThemeImportError> {
    let JsonFields(entries) = serde_json::from_str(text).map_err(|error| {
        let message = error.to_string();
        if message.starts_with("THEGN_NOT_AN_OBJECT") {
            ThemeImportError::NotAnObject
        } else {
            ThemeImportError::InvalidJson(message)
        }
    })?;
    let mut seen = std::collections::BTreeSet::new();
    for (key, _) in &entries {
        if !known_field(key) {
            return Err(ThemeImportError::UnknownField(key.clone()));
        }
        if !seen.insert(key) {
            return Err(ThemeImportError::DuplicateField(key.clone()));
        }
    }
    let mut fields = BTreeMap::new();
    for (key, value) in entries {
        let Some(value) = value.as_str() else {
            return Err(ThemeImportError::NonStringField(key));
        };
        fields.insert(key, Some(value.to_owned()));
    }
    from_fields(fields)
}

struct JsonFields(Vec<(String, serde_json::Value)>);

impl<'de> Deserialize<'de> for JsonFields {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct FieldsVisitor;

        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = JsonFields;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a flat Gogh JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut fields = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    let value = map.next_value::<serde_json::Value>()?;
                    fields.push((key, value));
                }
                Ok(JsonFields(fields))
            }

            fn visit_seq<A>(self, _: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                Err(serde::de::Error::custom("THEGN_NOT_AN_OBJECT"))
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom("THEGN_NOT_AN_OBJECT"))
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom("THEGN_NOT_AN_OBJECT"))
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom("THEGN_NOT_AN_OBJECT"))
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom("THEGN_NOT_AN_OBJECT"))
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom("THEGN_NOT_AN_OBJECT"))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Err(E::custom("THEGN_NOT_AN_OBJECT"))
            }
        }

        deserializer.deserialize_any(FieldsVisitor)
    }
}

fn parse_yaml(text: &str) -> Result<GoghScheme, ThemeImportError> {
    let mut fields = BTreeMap::new();
    for (line_index, raw_line) in text.lines().enumerate() {
        let line_number = line_index + 1;
        let line = raw_line.trim();
        if line.is_empty() || line == "---" || line == "..." || line.starts_with('#') {
            continue;
        }
        let Some((raw_key, raw_value)) = line.split_once(':') else {
            return Err(yaml_error(line_number, "expected a key: value pair"));
        };
        let key = raw_key.trim();
        if key.is_empty() || key.chars().any(char::is_whitespace) {
            return Err(yaml_error(line_number, "invalid field name"));
        }
        if !known_field(key) {
            return Err(ThemeImportError::UnknownField(key.into()));
        }
        let value = parse_yaml_scalar(raw_value.trim(), line_number)?;
        if fields.insert(key.into(), Some(value)).is_some() {
            return Err(ThemeImportError::DuplicateField(key.into()));
        }
    }
    from_fields(fields)
}

fn parse_yaml_scalar(value: &str, line: usize) -> Result<String, ThemeImportError> {
    if value.is_empty()
        || value.starts_with('&')
        || value.starts_with('*')
        || value.starts_with('!')
    {
        return Err(yaml_error(line, "value must be a scalar"));
    }
    if value.starts_with('[')
        || value.starts_with('{')
        || value.starts_with('|')
        || value.starts_with('>')
        || value.starts_with('-')
    {
        return Err(yaml_error(line, "collections and code are not accepted"));
    }
    if value.starts_with('"') || value.starts_with('\'') {
        // A quoted scalar owns every `#` inside its quotes; only text after
        // the closing quote can be a comment.
        let (quoted, rest) =
            split_quoted_scalar(value).ok_or_else(|| yaml_error(line, "invalid quoted scalar"))?;
        if !(rest.is_empty()
            || (rest.starts_with([' ', '\t']) && rest.trim_start().starts_with('#')))
        {
            return Err(yaml_error(line, "unexpected text after quoted scalar"));
        }
        if quoted.starts_with('"') {
            return serde_json::from_str(quoted)
                .map_err(|_| yaml_error(line, "invalid quoted scalar"));
        }
        return Ok(quoted[1..quoted.len() - 1].replace("''", "'"));
    }
    let value = strip_yaml_comment(value);
    if value.contains('\n') || value.contains('\r') {
        return Err(yaml_error(line, "multiline scalar is not accepted"));
    }
    Ok(value.to_owned())
}

/// Split a leading quoted scalar (quotes included) from the text after it.
/// Double quotes use backslash escapes; single quotes escape as `''`.
fn split_quoted_scalar(value: &str) -> Option<(&str, &str)> {
    let quote = value.chars().next()?;
    let mut chars = value.char_indices().skip(1).peekable();
    while let Some((index, ch)) = chars.next() {
        if quote == '"' && ch == '\\' {
            chars.next();
        } else if ch == quote {
            if quote == '\'' && chars.peek().is_some_and(|&(_, next)| next == '\'') {
                chars.next();
                continue;
            }
            let end = index + ch.len_utf8();
            return Some((&value[..end], &value[end..]));
        }
    }
    None
}

fn strip_yaml_comment(value: &str) -> &str {
    value
        .find(" #")
        .map(|index| &value[..index])
        .unwrap_or(value)
        .trim()
}

fn from_fields(fields: BTreeMap<String, Option<String>>) -> Result<GoghScheme, ThemeImportError> {
    let required = |name: &str| {
        fields
            .get(name)
            .and_then(Option::as_deref)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ThemeImportError::MissingField(name.into()))
    };
    let name = required("name")?.to_owned();
    if name.trim().is_empty() {
        return Err(ThemeImportError::MissingField("name".into()));
    }
    if !crate::theme_user::safe_theme_name(&name) {
        return Err(ThemeImportError::UnsafeName);
    }
    let variant = fields
        .get("variant")
        .and_then(|value| value.as_deref())
        .map(str::to_ascii_lowercase);
    if let Some(variant) = &variant
        && variant != "dark"
        && variant != "light"
    {
        return Err(ThemeImportError::InvalidVariant(variant.clone()));
    }
    let color = |name: &str| -> Result<String, ThemeImportError> {
        let value = required(name)?;
        normalize_hex(value).ok_or_else(|| ThemeImportError::InvalidHex {
            field: name.into(),
            value: value.into(),
        })
    };
    let mut colors = std::array::from_fn(|_| String::new());
    for (index, slot) in colors.iter_mut().enumerate() {
        *slot = color(&format!("color_{:02}", index + 1))?;
    }
    let background = color("background")?;
    let foreground = color("foreground")?;
    validate_variant_contrast(variant.as_deref(), &background, &foreground)?;
    Ok(GoghScheme {
        name,
        variant,
        background,
        foreground,
        cursor: color("cursor")?,
        ansi: Ansi16 { colors },
    })
}

fn validate_variant_contrast(
    variant: Option<&str>,
    background: &str,
    foreground: &str,
) -> Result<(), ThemeImportError> {
    let Some(variant) = variant else {
        return Ok(());
    };
    let background_luma = crate::theme::relative_luminance(&rgb(background));
    let foreground_luma = crate::theme::relative_luminance(&rgb(foreground));
    let consistent = match variant {
        "light" => background_luma > foreground_luma,
        "dark" => background_luma < foreground_luma,
        _ => return Err(ThemeImportError::InvalidVariant(variant.into())),
    };
    if consistent {
        Ok(())
    } else {
        Err(ThemeImportError::VariantMismatch {
            variant: variant.into(),
            background: background.into(),
            foreground: foreground.into(),
        })
    }
}

fn yaml_error(line: usize, message: impl Into<String>) -> ThemeImportError {
    ThemeImportError::InvalidYaml {
        line,
        message: message.into(),
    }
}

fn rgb(hex: &str) -> String {
    crate::theme_resolve::parse_hex_rgb(hex).unwrap_or_default()
}

fn average(colors: &[String]) -> String {
    let mut total = [0u32; 3];
    for color in colors {
        let mut channels = color
            .split(';')
            .map(|channel| channel.parse::<u32>().unwrap_or(0));
        for channel in &mut total {
            *channel += channels.next().unwrap_or(0);
        }
    }
    let divisor = colors.len().max(1) as u32;
    format!(
        "{};{};{}",
        total[0] / divisor,
        total[1] / divisor,
        total[2] / divisor
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme_contrast::{Bar, audit};
    use std::fmt::Write as _;

    fn yaml() -> String {
        let mut text = String::from(
            "name: \"Test Gogh\"\nvariant: dark\nbackground: \"#101820\"\nforeground: \"#f0f0f0\"\ncursor: \"#00ffcc\"\n",
        );
        for index in 1..=16 {
            writeln!(
                text,
                "color_{index:02}: \"#{:02x}{:02x}{:02x}\"",
                index,
                index + 1,
                index + 2
            )
            .expect("writing to String cannot fail");
        }
        text
    }

    #[test]
    fn yaml_parser_retains_all_sixteen_values_and_mappings() {
        let scheme = parse_gogh(yaml().as_bytes()).unwrap();
        assert_eq!(scheme.ansi.colors.len(), 16);
        assert_eq!(scheme.ansi.get(0), Some("#010203"));
        assert_eq!(scheme.ansi.get(15), Some("#101112"));
        assert_eq!(scheme.background, "#101820");
        assert_eq!(scheme.foreground, "#f0f0f0");
        assert_eq!(scheme.cursor, "#00ffcc");
        let theme = convert_gogh(&scheme).unwrap();
        let palette = crate::theme_resolve::palette_from_user_theme(&theme).unwrap();
        assert_eq!(palette.bg0, "16;24;32");
        assert_eq!(palette.text, "240;240;240");
        assert_eq!(palette.focus, "0;255;204");
        assert!(!palette.ghost2.is_empty());
        assert!(
            audit(&palette, Bar::Preset)
                .iter()
                .all(|finding| finding.ratio.is_finite())
        );
    }

    #[test]
    fn json_and_light_variant_are_supported() {
        let mut object = serde_json::json!({
            "name": "Light",
            "variant": "light",
            "background": "#f8f7f2",
            "foreground": "#202020",
            "cursor": "#006666",
        });
        for index in 1..=16 {
            object[format!("color_{index:02}")] =
                serde_json::json!(format!("#{:02x}{:02x}{:02x}", index, index, index));
        }
        let bytes = serde_json::to_vec(&object).unwrap();
        let theme = import_gogh(&bytes).unwrap();
        assert_eq!(theme.meta.variant.as_deref(), Some("light"));
        let palette = crate::theme_resolve::palette_from_user_theme(&theme).unwrap();
        assert!(luma(&palette.bg0) > luma(&palette.text));
    }

    #[test]
    fn json_duplicate_fields_are_rejected() {
        assert_eq!(
            parse_gogh(br##"{"background":"#000000","background":"#ffffff"}"##),
            Err(ThemeImportError::DuplicateField("background".into()))
        );
    }

    #[test]
    fn json_field_errors_keep_full_keys_and_validate_complete_syntax() {
        assert_eq!(
            parse_gogh(br#"{"bad at line label": "x"}"#),
            Err(ThemeImportError::UnknownField("bad at line label".into()))
        );
        assert!(matches!(
            parse_gogh(br#"{"unknown"}"#),
            Err(ThemeImportError::InvalidJson(_))
        ));
        assert_eq!(
            parse_gogh(br##"{"background":0,"background":"#ffffff"}"##),
            Err(ThemeImportError::DuplicateField("background".into()))
        );
    }

    #[test]
    fn contradictory_light_and_dark_variants_are_rejected() {
        let mut direct = parse_gogh(yaml().as_bytes()).unwrap();
        direct.variant = Some("light".into());
        assert!(matches!(
            convert_gogh(&direct),
            Err(ThemeImportError::VariantMismatch { variant, .. }) if variant == "light"
        ));

        let light_with_dark_surface = yaml()
            .replacen("variant: dark", "variant: light", 1)
            .replacen("background: \"#101820\"", "background: \"#101010\"", 1);
        assert!(matches!(
            parse_gogh(light_with_dark_surface.as_bytes()),
            Err(ThemeImportError::VariantMismatch { variant, .. }) if variant == "light"
        ));

        let dark_with_light_surface = yaml()
            .replacen("background: \"#101820\"", "background: \"#f8f8f8\"", 1)
            .replacen("foreground: \"#f0f0f0\"", "foreground: \"#202020\"", 1);
        assert!(matches!(
            parse_gogh(dark_with_light_surface.as_bytes()),
            Err(ThemeImportError::VariantMismatch { variant, .. }) if variant == "dark"
        ));
    }

    #[test]
    fn malformed_missing_and_oversized_input_is_rejected() {
        assert!(matches!(
            parse_gogh(b"name: x\n"),
            Err(ThemeImportError::MissingField(_))
        ));
        assert!(matches!(
            parse_gogh(b"name: x\nbackground: '#12zz00'\n"),
            Err(ThemeImportError::MissingField(_))
        ));
        assert!(matches!(
            parse_gogh(&vec![b'x'; MAX_GOGH_BYTES + 1]),
            Err(ThemeImportError::Oversized { .. })
        ));
        assert!(matches!(
            parse_gogh(b"{\"name\": 1}"),
            Err(ThemeImportError::NonStringField(_))
        ));
        assert!(matches!(
            parse_gogh(b"name: x\nnope: y\n"),
            Err(ThemeImportError::UnknownField(_))
        ));
    }

    #[test]
    fn hostile_metadata_name_is_rejected_before_import() {
        let input = yaml().replacen("name: \"Test Gogh\"", "name: bad\u{1b}name", 1);
        assert!(matches!(
            parse_gogh(input.as_bytes()),
            Err(ThemeImportError::UnsafeName)
        ));
        let mut theme = convert_gogh(&parse_gogh(yaml().as_bytes()).unwrap()).unwrap();
        theme.meta.name = "bad\u{1b}name".into();
        assert!(matches!(
            theme.validate(),
            Err(crate::theme_user::UserThemeError::UnsafeName)
        ));
    }

    #[test]
    fn hostile_input_echoed_in_errors_never_reaches_the_terminal_raw() {
        let input = yaml().replacen(
            "background: \"#101820\"",
            "background: \"\\u001b]52;c;SGVsbG8=\\u0007\"",
            1,
        );
        assert_ne!(input, yaml());
        let errors = [
            parse_gogh(input.as_bytes()).unwrap_err(),
            parse_gogh(b"name: x\nbad\x1b[31mkey: y\n").unwrap_err(),
            parse_gogh(b"{\"\\u001b[2Jkey\": \"y\"}").unwrap_err(),
            parse_gogh(b"name: x\nvariant: \"\\u001b[5mdark\"\n").unwrap_err(),
        ];
        for error in errors {
            let rendered = error.to_string();
            assert!(
                !rendered.chars().any(|c| c.is_control()),
                "{error:?} rendered raw control text: {rendered:?}"
            );
            assert!(rendered.contains("\\u{1b}"), "{rendered:?}");
        }
        let long = ThemeImportError::UnknownField("k".repeat(10_000)).to_string();
        assert!(long.chars().count() < 200, "{}", long.len());
    }

    #[test]
    fn whitespace_only_name_is_rejected_before_conversion() {
        let input = yaml().replacen("name: \"Test Gogh\"", "name: '   '", 1);
        assert!(matches!(
            import_gogh(input.as_bytes()),
            Err(ThemeImportError::MissingField(field)) if field == "name"
        ));
    }

    #[test]
    fn quoted_yaml_scalars_keep_hash_text_and_strip_trailing_comments() {
        let input = yaml()
            .replacen("name: \"Test Gogh\"", "name: \"Solarized #2\" # comment", 1)
            .replacen("cursor: \"#00ffcc\"", "cursor: '#00ffcc' # caret", 1);
        let scheme = parse_gogh(input.as_bytes()).unwrap();
        assert_eq!(scheme.name, "Solarized #2");
        assert_eq!(scheme.cursor, "#00ffcc");

        let single = yaml().replacen("name: \"Test Gogh\"", "name: 'It''s #1'", 1);
        assert_eq!(parse_gogh(single.as_bytes()).unwrap().name, "It's #1");

        for bad in ["name: \"open #1", "name: \"a\" junk", "name: 'a'#x"] {
            let input = yaml().replacen("name: \"Test Gogh\"", bad, 1);
            assert!(
                matches!(
                    parse_gogh(input.as_bytes()),
                    Err(ThemeImportError::InvalidYaml { .. })
                ),
                "{bad}"
            );
        }
    }

    /// A verbatim published Gogh file (themes/Dracula.yml) carries author
    /// metadata; it must import, not fail as an unknown field.
    const STOCK_DRACULA_YML: &str = "---
name: 'Dracula'
author: 'Dracula (https://draculatheme.com/)'
author_name: 'Dracula'
author_url: 'https://draculatheme.com/'
variant: 'dark'            # dark or light

color_01: '#21222C'    # Black (Host)
color_02: '#FF5555'    # Red (Syntax string)
color_03: '#50FA7B'    # Green (Command)
color_04: '#F1FA8C'    # Yellow (Command second)
color_05: '#BD93F9'    # Blue (Path)
color_06: '#FF79C6'    # Magenta (Syntax var)
color_07: '#8BE9FD'    # Cyan (Prompt)
color_08: '#F8F8F2'    # White

color_09: '#6272A4'    # Bright Black
color_10: '#FF6E6E'    # Bright Red (Command error)
color_11: '#69FF94'    # Bright Green (Exec)
color_12: '#FFFFA5'    # Bright Yellow
color_13: '#D6ACFF'    # Bright Blue (Folder)
color_14: '#FF92DF'    # Bright Magenta
color_15: '#A4FFFF'    # Bright Cyan
color_16: '#FFFFFF'    # Bright White

background: '#282A36'  # Background
foreground: '#F8F8F2'  # Foreground (Text)

cursor: '#F8F8F2'      # Cursor
";

    #[test]
    fn stock_gogh_yaml_and_json_metadata_fields_import() {
        let theme = import_gogh(STOCK_DRACULA_YML.as_bytes()).unwrap();
        assert_eq!(theme.meta.name, "Dracula");
        assert_eq!(theme.colors.bg0, "#282a36");
        assert_eq!(theme.colors.text, "#f8f8f2");

        // A `data/themes.json` entry also carries content hashes.
        let mut object = serde_json::json!({
            "name": "Dracula",
            "author": "Dracula (https://draculatheme.com/)",
            "author_name": "Dracula",
            "author_url": "https://draculatheme.com/",
            "variant": "dark",
            "background": "#282A36",
            "foreground": "#F8F8F2",
            "cursor": "#F8F8F2",
            "hash": "db472a2834338e20d08e71d171a35ee3ad66968f98676d320a3e2279c5bd1dad",
            "hash_bg": "b3173f7850fdd7a379ec402284c92aaff799ad5d57684eb78a2fa01a748d214b",
        });
        for index in 1..=16 {
            object[format!("color_{index:02}")] = serde_json::json!("#336699");
        }
        let from_json = import_gogh(&serde_json::to_vec(&object).unwrap()).unwrap();
        assert_eq!(from_json.colors.bg0, "#282a36");

        // Metadata stays a scalar string, and arbitrary keys stay rejected.
        object["author"] = serde_json::json!(["x"]);
        assert_eq!(
            import_gogh(&serde_json::to_vec(&object).unwrap()),
            Err(ThemeImportError::NonStringField("author".into()))
        );
        assert!(matches!(
            parse_gogh(format!("{STOCK_DRACULA_YML}license: 'MIT'\n").as_bytes()),
            Err(ThemeImportError::UnknownField(field)) if field == "license"
        ));
    }

    #[test]
    fn utf8_bom_prefixed_yaml_and_json_import() {
        let yaml = format!("\u{feff}{}", yaml());
        assert_eq!(parse_gogh(yaml.as_bytes()).unwrap().name, "Test Gogh");

        let mut object = serde_json::json!({
            "name": "Bom",
            "background": "#101010",
            "foreground": "#f0f0f0",
            "cursor": "#00ffcc",
        });
        for index in 1..=16 {
            object[format!("color_{index:02}")] = serde_json::json!("#336699");
        }
        let mut bytes = "\u{feff}".as_bytes().to_vec();
        bytes.extend(serde_json::to_vec(&object).unwrap());
        assert_eq!(parse_gogh(&bytes).unwrap().name, "Bom");
    }

    fn luma(rgb: &str) -> u32 {
        rgb.split(';').map(|v| v.parse::<u32>().unwrap()).sum()
    }
}
