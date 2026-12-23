//! Pure palette resolution shared by config, user themes, and the builder.

use crate::config::{ThemeColors, ThemeHues};
use crate::theme::{Palette, extend_palette, preset};
use crate::theme_user::UserTheme;

pub(crate) const DEFAULTISH_ACCENTS: &[&str] = &["#6ee7d8", "#76eede"];
pub(crate) const DEFAULTISH_FOCUS: &[&str] = &["#6ee7d8", "#9bd1ff"];

/// Resolve a built-in preset and apply the existing config overrides.
pub fn palette_with_config(
    preset_name: &str,
    colors: &ThemeColors,
    hues: &ThemeHues,
    accent: &str,
    focus: &str,
) -> Palette {
    palette_with_catalog(preset_name, &[], colors, hues, accent, focus)
}

/// Resolve a named palette from the built-in and loaded user-theme catalogs.
/// Built-ins deliberately win name collisions, and config-shaped overrides are
/// applied after either base palette so user themes behave exactly like presets.
pub fn palette_with_catalog(
    preset_name: &str,
    user_themes: &[UserTheme],
    colors: &ThemeColors,
    hues: &ThemeHues,
    accent: &str,
    focus: &str,
) -> Palette {
    let mut palette = crate::theme::PRESETS
        .iter()
        .find(|name| crate::theme_identity::matches(name, preset_name))
        .and_then(|name| preset(name))
        .or_else(|| {
            crate::theme_identity::ThemeCatalog::new(user_themes)
                .resolve_user(preset_name)
                .ok()
                .flatten()
                .and_then(|theme| palette_from_user_theme_base(theme).ok())
        })
        .unwrap_or_default();
    apply_config_overrides(&mut palette, colors, hues, accent, focus);
    extend_palette(&mut palette);
    palette
}

/// Apply config-shaped overrides to a palette without performing derivation.
/// Callers can use this to layer a config over a user theme before extending.
/// A derived token whose base is overridden (and which is not itself
/// overridden) is left empty, so the caller must run `extend_palette` after.
pub fn apply_config_overrides(
    palette: &mut Palette,
    colors: &ThemeColors,
    hues: &ThemeHues,
    accent: &str,
    focus: &str,
) {
    set(&mut palette.bg0, colors.bg0.as_ref());
    set(&mut palette.bg1, colors.bg1.as_ref());
    set(&mut palette.panel, colors.panel.as_ref());
    set(&mut palette.panel_alt, colors.panel_alt.as_ref());
    set(&mut palette.panel2, colors.panel2.as_ref());
    set(&mut palette.raise, colors.raise.as_ref());
    set(&mut palette.border, colors.border.as_ref());
    set(&mut palette.text, colors.text.as_ref());
    set(&mut palette.dim, colors.dim.as_ref());
    set(&mut palette.faint, colors.faint.as_ref());
    set(&mut palette.ghost, colors.ghost.as_ref());
    set(&mut palette.ghost2, colors.ghost2.as_ref());
    set(&mut palette.ghost3, colors.ghost3.as_ref());
    set(&mut palette.shadow_bg, colors.shadow_bg.as_ref());
    set(&mut palette.shadow_fg, colors.shadow_fg.as_ref());
    set(&mut palette.chip_fg, colors.chip_fg.as_ref());
    set(
        &mut palette.activity_active,
        colors.activity_active.as_ref(),
    );
    set(
        &mut palette.activity_waiting,
        colors.activity_waiting.as_ref(),
    );
    set(&mut palette.activity_done, colors.activity_done.as_ref());

    set(&mut palette.hues.teal, hues.teal.as_ref());
    set(&mut palette.hues.magenta, hues.magenta.as_ref());
    set(&mut palette.hues.purple, hues.purple.as_ref());
    set(&mut palette.hues.green, hues.green.as_ref());
    set(&mut palette.hues.amber, hues.amber.as_ref());
    set(&mut palette.hues.red, hues.red.as_ref());
    set(&mut palette.hues.blue, hues.blue.as_ref());
    set(&mut palette.hues.orange, hues.orange.as_ref());

    // Tokens documented as *derived* from a base (`[theme.colors]` docs:
    // `panel_alt` from panel/bg0, `chip_fg` from bg0, the activity dots from
    // text / red / amber; likewise ghost2/ghost3, the shadow pair and the heat
    // ramp, which `extend_palette` derives) must follow an overridden base. Legacy presets leave
    // them empty, so `extend_palette` derives them after this; but the prism
    // default carries them pre-filled with the derivation of its *own* bases,
    // which would pin the stale value. Clear such a token when its base was
    // overridden and it was not, so the caller's `extend_palette` re-derives it.
    let given = |v: &Option<String>| v.as_deref().and_then(parse_hex_rgb).is_some();
    // The structural ghost steps fade `ghost` toward `bg0` and are nudged
    // against `bg1`/`panel`; the shadow pair blends from `bg0` and `dim`.
    let ghost_steps_base =
        given(&colors.ghost) || given(&colors.bg0) || given(&colors.bg1) || given(&colors.panel);
    for (slot, explicit, base_overridden) in [
        (&mut palette.ghost2, &colors.ghost2, ghost_steps_base),
        (&mut palette.ghost3, &colors.ghost3, ghost_steps_base),
        (
            &mut palette.shadow_bg,
            &colors.shadow_bg,
            given(&colors.bg0),
        ),
        (
            &mut palette.shadow_fg,
            &colors.shadow_fg,
            given(&colors.dim) || given(&colors.shadow_bg) || given(&colors.bg0),
        ),
        (
            &mut palette.panel_alt,
            &colors.panel_alt,
            given(&colors.bg0) || given(&colors.panel),
        ),
        (&mut palette.chip_fg, &colors.chip_fg, given(&colors.bg0)),
        (
            &mut palette.activity_active,
            &colors.activity_active,
            given(&colors.text),
        ),
        (
            &mut palette.activity_waiting,
            &colors.activity_waiting,
            given(&hues.red),
        ),
        (
            &mut palette.activity_done,
            &colors.activity_done,
            given(&hues.amber),
        ),
    ] {
        if base_overridden && !given(explicit) {
            slot.clear();
        }
    }
    // The heat ramp has no config key; it always follows green over panel.
    if given(&hues.green) || given(&colors.panel) {
        palette.heat = Default::default();
    }

    // The defaults intentionally do not clobber the accent/focus selected by
    // a preset. This preserves the long-standing cycle behavior.
    if !DEFAULTISH_FOCUS.contains(&focus)
        && let Some(rgb) = parse_hex_rgb(focus)
    {
        palette.focus = rgb;
    }
    if !DEFAULTISH_ACCENTS.contains(&accent)
        && let Some(rgb) = parse_hex_rgb(accent)
    {
        palette.accent = rgb;
    }
}

/// Resolve a validated user theme, deriving all extension tokens.
pub fn palette_from_user_theme(
    theme: &UserTheme,
) -> Result<Palette, crate::theme_user::UserThemeError> {
    let mut palette = palette_from_user_theme_base(theme)?;
    extend_palette(&mut palette);
    Ok(palette)
}

fn palette_from_user_theme_base(
    theme: &UserTheme,
) -> Result<Palette, crate::theme_user::UserThemeError> {
    theme.validate()?;
    let c = &theme.colors;
    let palette = Palette {
        bg0: required_rgb(&c.bg0),
        bg1: required_rgb(&c.bg1),
        panel: required_rgb(&c.panel),
        panel_alt: String::new(),
        panel2: required_rgb(&c.panel2),
        raise: required_rgb(&c.raise),
        border: required_rgb(&c.border),
        focus: required_rgb(&c.focus),
        text: required_rgb(&c.text),
        dim: required_rgb(&c.dim),
        faint: required_rgb(&c.faint),
        ghost: required_rgb(&c.ghost),
        accent: required_rgb(&c.accent),
        ghost2: String::new(),
        ghost3: String::new(),
        shadow_bg: String::new(),
        shadow_fg: String::new(),
        chip_fg: String::new(),
        activity_active: String::new(),
        activity_waiting: String::new(),
        activity_done: String::new(),
        hues: crate::theme::Hues {
            teal: required_rgb(&theme.hues.teal),
            magenta: required_rgb(&theme.hues.magenta),
            purple: required_rgb(&theme.hues.purple),
            green: required_rgb(&theme.hues.green),
            amber: required_rgb(&theme.hues.amber),
            red: required_rgb(&theme.hues.red),
            blue: required_rgb(&theme.hues.blue),
            orange: required_rgb(&theme.hues.orange),
        },
        heat: Default::default(),
    };
    Ok(palette)
}

/// Resolve a user theme and then layer the regular config overrides over it.
pub fn palette_with_user_theme(
    theme: &UserTheme,
    colors: &ThemeColors,
    hues: &ThemeHues,
    accent: &str,
    focus: &str,
) -> Result<Palette, crate::theme_user::UserThemeError> {
    let mut palette = palette_from_user_theme_base(theme)?;
    apply_config_overrides(&mut palette, colors, hues, accent, focus);
    extend_palette(&mut palette);
    Ok(palette)
}

fn set(slot: &mut String, value: Option<&String>) {
    if let Some(rgb) = value.map(String::as_str).and_then(parse_hex_rgb) {
        *slot = rgb;
    }
}

fn required_rgb(value: &str) -> String {
    parse_hex_rgb(value).unwrap_or_default()
}

/// Parse `#rgb` or `#rrggbb` into the palette's truecolor fragment.
pub(crate) fn parse_hex_rgb(hex: &str) -> Option<String> {
    let h = hex.trim().strip_prefix('#')?;
    if !h.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }

    // `from_str_radix` accepts a leading `+`, so "#+12345" would otherwise
    // pass as a six-digit color; only hex digits are part of the grammar.
    if !h.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let h = match h.len() {
        3 => h.chars().flat_map(|c| [c, c]).collect::<String>(),
        6 => h.to_string(),
        _ => return None,
    };
    let n = u32::from_str_radix(&h, 16).ok()?;
    Some(format!(
        "{};{};{}",
        (n >> 16) & 255,
        (n >> 8) & 255,
        n & 255
    ))
}

/// Normalize a hex color to lowercase six-digit form.
pub(crate) fn normalize_hex(hex: &str) -> Option<String> {
    let rgb = parse_hex_rgb(hex)?;
    let mut channels = rgb.split(';').map(str::parse::<u8>);
    Some(format!(
        "#{:02x}{:02x}{:02x}",
        channels.next()?.ok()?,
        channels.next()?.ok()?,
        channels.next()?.ok()?
    ))
}

/// Convert a palette fragment to a stable six-digit hex color.
pub(crate) fn rgb_to_hex(rgb: &str) -> String {
    let mut channels = rgb.split(';').map(str::parse::<u8>);
    match (channels.next(), channels.next(), channels.next()) {
        (Some(Ok(r)), Some(Ok(g)), Some(Ok(b))) => format!("#{r:02x}{g:02x}{b:02x}"),
        _ => "#000000".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ThemeColors, ThemeHues};
    use crate::theme::PRESETS;

    #[test]
    fn config_resolution_preserves_preset_defaultish_semantics() {
        let defaults = ThemeColors::default();
        let hues = ThemeHues::default();
        let prism = palette_with_config("prism", &defaults, &hues, "#6ee7d8", "#6ee7d8");
        let light = palette_with_config("light", &defaults, &hues, "#6ee7d8", "#6ee7d8");
        assert_ne!(prism.bg0, light.bg0);
        assert_eq!(prism.accent, crate::theme::HUE_TEAL);
        assert_ne!(light.focus, prism.focus);
    }

    #[test]
    fn every_builtin_still_resolves_and_extensions_are_filled() {
        for name in PRESETS {
            let palette = palette_with_config(
                name,
                &ThemeColors::default(),
                &ThemeHues::default(),
                "#6ee7d8",
                "#6ee7d8",
            );
            assert!(!palette.ghost2.is_empty(), "{name}");
            assert!(!palette.heat[4].is_empty(), "{name}");
        }
    }

    #[test]
    fn user_theme_resolution_survives_reload_and_layers_config_overrides() {
        let mut base = Palette::default();
        extend_palette(&mut base);
        let user = UserTheme::from_palette("local-paper", &base);
        let colors = ThemeColors {
            bg0: Some("#123456".into()),
            ..ThemeColors::default()
        };
        let hues = ThemeHues::default();

        let first = palette_with_catalog(
            "local-paper",
            std::slice::from_ref(&user),
            &colors,
            &hues,
            "#6ee7d8",
            "#6ee7d8",
        );
        let after_reload = palette_with_catalog(
            "local-paper",
            std::slice::from_ref(&user),
            &colors,
            &hues,
            "#6ee7d8",
            "#6ee7d8",
        );
        assert_eq!(first, after_reload);
        assert_eq!(first.bg0, "18;52;86");
        let by_id = palette_with_catalog(
            user.id().as_str(),
            std::slice::from_ref(&user),
            &colors,
            &hues,
            "#6ee7d8",
            "#6ee7d8",
        );
        assert_eq!(first, by_id);
        assert_eq!(
            palette_with_catalog(
                "prism",
                std::slice::from_ref(&user),
                &colors,
                &hues,
                "#6ee7d8",
                "#6ee7d8",
            )
            .bg0,
            "18;52;86"
        );
    }

    #[test]
    fn named_user_theme_derives_extensions_after_config_overrides() {
        let mut base = Palette::default();
        extend_palette(&mut base);
        let user = UserTheme::from_palette("local-paper", &base);
        let colors = ThemeColors {
            bg0: Some("#ffffff".into()),
            panel: Some("#808080".into()),
            ..ThemeColors::default()
        };
        let resolved = palette_with_catalog(
            "local-paper",
            std::slice::from_ref(&user),
            &colors,
            &ThemeHues::default(),
            "#6ee7d8",
            "#6ee7d8",
        );

        assert_eq!(resolved.bg0, "255;255;255");
        assert_eq!(resolved.panel, "128;128;128");
        let mut expected = resolved.clone();
        expected.panel_alt.clear();
        expected.ghost2.clear();
        expected.ghost3.clear();
        expected.shadow_bg.clear();
        expected.shadow_fg.clear();
        expected.chip_fg.clear();
        expected.activity_active.clear();
        expected.activity_waiting.clear();
        expected.activity_done.clear();
        expected.heat = Default::default();
        extend_palette(&mut expected);
        assert_eq!(resolved.panel_alt, expected.panel_alt);
        assert_eq!(resolved.ghost2, expected.ghost2);
        assert_eq!(resolved.ghost3, expected.ghost3);
        assert_eq!(resolved.shadow_bg, expected.shadow_bg);
        assert_eq!(resolved.shadow_fg, expected.shadow_fg);
        assert_eq!(resolved.heat, expected.heat);

        let explicit = ThemeColors {
            shadow_bg: Some("#010203".into()),
            ..colors
        };
        let resolved = palette_with_catalog(
            "local-paper",
            std::slice::from_ref(&user),
            &explicit,
            &ThemeHues::default(),
            "#6ee7d8",
            "#6ee7d8",
        );
        assert_eq!(resolved.shadow_bg, "1;2;3");
        assert_eq!(
            resolved.shadow_fg,
            crate::theme::blend_over(&resolved.dim, "1;2;3", 0.22)
        );
    }

    #[test]
    fn theme_catalog_migrates_unambiguous_legacy_names_and_rejects_ambiguous_ids() {
        let user = UserTheme::from_palette("Legacy Name", &Palette::default());
        let catalog = crate::theme_identity::ThemeCatalog::new(std::slice::from_ref(&user));
        assert!(catalog.resolve_user("legacy-name").unwrap().is_some());
        assert_eq!(
            catalog
                .resolve_user(user.id().as_str())
                .unwrap()
                .map(UserTheme::id),
            Some(user.id())
        );

        let user_id = user.id().to_string();
        let duplicate = user.clone();
        let duplicates = [user, duplicate];
        let ambiguous = crate::theme_identity::ThemeCatalog::new(&duplicates);
        assert_eq!(
            ambiguous.resolve_user("Legacy Name"),
            Err(crate::theme_identity::ThemeSelectionError::Ambiguous)
        );
        assert_eq!(
            ambiguous.resolve_user(&user_id),
            Err(crate::theme_identity::ThemeSelectionError::Ambiguous)
        );
    }

    #[test]
    fn duplicate_user_theme_names_never_select_the_first_entry() {
        let first_palette = Palette {
            bg0: "1;2;3".into(),
            ..Palette::default()
        };
        let first = UserTheme::from_palette("duplicate", &first_palette);
        let second_palette = Palette {
            bg0: "9;8;7".into(),
            ..Palette::default()
        };
        let second = UserTheme::from_palette("duplicate", &second_palette);
        let fallback = palette_with_config(
            "duplicate",
            &ThemeColors::default(),
            &ThemeHues::default(),
            "#6ee7d8",
            "#6ee7d8",
        );
        let resolved = palette_with_catalog(
            "duplicate",
            &[first, second],
            &ThemeColors::default(),
            &ThemeHues::default(),
            "#6ee7d8",
            "#6ee7d8",
        );
        assert_eq!(resolved, fallback);
    }

    #[test]
    fn user_theme_aliases_use_the_shared_identity_and_collisions_fail_closed() {
        let first = UserTheme::from_palette(
            "Night/Sky",
            &Palette {
                bg0: "1;2;3".into(),
                ..Palette::default()
            },
        );
        let aliases = palette_with_catalog(
            "night_sky",
            std::slice::from_ref(&first),
            &ThemeColors::default(),
            &ThemeHues::default(),
            "#6ee7d8",
            "#6ee7d8",
        );
        assert_eq!(aliases.bg0, "1;2;3");

        let second = UserTheme::from_palette(
            "night-sky",
            &Palette {
                bg0: "9;8;7".into(),
                ..Palette::default()
            },
        );
        let ambiguous = palette_with_catalog(
            "Night/Sky",
            &[first, second],
            &ThemeColors::default(),
            &ThemeHues::default(),
            "#6ee7d8",
            "#6ee7d8",
        );
        let fallback = palette_with_config(
            "unknown",
            &ThemeColors::default(),
            &ThemeHues::default(),
            "#6ee7d8",
            "#6ee7d8",
        );
        assert_eq!(ambiguous, fallback);
    }

    #[test]
    fn builtin_aliases_take_precedence_over_user_themes() {
        let builtin = PRESETS[0];
        let colliding = UserTheme::from_palette(
            builtin.to_ascii_uppercase(),
            &Palette {
                bg0: "1;2;3".into(),
                ..Palette::default()
            },
        );
        assert_eq!(
            palette_with_catalog(
                &builtin.to_ascii_uppercase(),
                &[colliding],
                &ThemeColors::default(),
                &ThemeHues::default(),
                "#6ee7d8",
                "#6ee7d8",
            ),
            palette_with_config(
                builtin,
                &ThemeColors::default(),
                &ThemeHues::default(),
                "#6ee7d8",
                "#6ee7d8",
            )
        );
    }

    #[test]
    fn hex_helpers_normalize_short_and_reject_bad_values() {
        assert_eq!(parse_hex_rgb("#abc"), Some("170;187;204".into()));
        assert_eq!(normalize_hex("#ABC"), Some("#aabbcc".into()));
        assert!(parse_hex_rgb("#+12345").is_none());
        assert!(parse_hex_rgb("#12zz00").is_none());
        assert!(parse_hex_rgb("12ff00").is_none());
    }

    /// `from_str_radix` tolerates a sign; a `#rrggbb` color must not.
    #[test]
    fn hex_parse_rejects_a_signed_value() {
        assert!(parse_hex_rgb("#+12345").is_none());
        assert!(normalize_hex("#+12345").is_none());
        assert!(parse_hex_rgb("#+ab").is_none());
    }

    /// On the prism default (whose derived tokens are pre-filled), overriding
    /// a base must move the tokens documented as derived from it, while an
    /// explicit override of the derived token still wins.
    #[test]
    fn prism_derived_tokens_follow_overridden_bases() {
        let colors = ThemeColors {
            bg0: Some("#000000".into()),
            panel: Some("#202020".into()),
            text: Some("#fefefe".into()),
            ..Default::default()
        };
        let hues = ThemeHues {
            red: Some("#ff0000".into()),
            amber: Some("#ffaa00".into()),
            ..Default::default()
        };
        let p = palette_with_config("prism", &colors, &hues, "#6ee7d8", "#6ee7d8");
        assert_eq!(
            p.panel_alt,
            crate::theme::blend_over("0;0;0", "32;32;32", 0.5)
        );
        assert_eq!(p.chip_fg, "0;0;0");
        assert_eq!(p.activity_active, "254;254;254");
        assert_eq!(p.activity_waiting, "255;0;0");
        assert_eq!(p.activity_done, "255;170;0");

        let explicit = ThemeColors {
            panel_alt: Some("#010203".into()),
            activity_waiting: Some("#0a0b0c".into()),
            ..colors
        };
        let p = palette_with_config("prism", &explicit, &hues, "#6ee7d8", "#6ee7d8");
        assert_eq!(p.panel_alt, "1;2;3");
        assert_eq!(p.activity_waiting, "10;11;12");
        // No base override: prism's tuned values are untouched.
        let p = palette_with_config(
            "prism",
            &ThemeColors::default(),
            &ThemeHues::default(),
            "#6ee7d8",
            "#6ee7d8",
        );
        assert_eq!(p.panel_alt, crate::theme::P_PANEL_ALT);
        assert_eq!(p.activity_waiting, crate::theme::HUE_RED);
    }

    /// Prism also pre-fills ghost2/ghost3, the shadow pair and the heat ramp.
    /// Overriding their bases must re-derive them exactly as on a preset that
    /// leaves them empty, not pin prism's own derivation.
    #[test]
    fn prism_structural_shadow_and_heat_tokens_follow_overridden_bases() {
        let colors = ThemeColors {
            bg0: Some("#ffffff".into()),
            ghost: Some("#808080".into()),
            dim: Some("#404040".into()),
            ..Default::default()
        };
        let hues = ThemeHues {
            green: Some("#00ff00".into()),
            ..Default::default()
        };
        let p = palette_with_config("prism", &colors, &hues, "#6ee7d8", "#6ee7d8");

        let mut expected = p.clone();
        expected.ghost2.clear();
        expected.ghost3.clear();
        expected.shadow_bg.clear();
        expected.shadow_fg.clear();
        expected.heat = Default::default();
        extend_palette(&mut expected);
        assert_ne!(p.ghost2, crate::theme::P_GHOST2);
        assert_ne!(p.ghost3, crate::theme::P_GHOST3);
        assert_eq!(p.ghost2, expected.ghost2);
        assert_eq!(p.ghost3, expected.ghost3);
        assert_eq!(
            p.shadow_bg,
            crate::theme::blend_over("0;0;0", "255;255;255", 0.55)
        );
        assert_eq!(p.shadow_fg, expected.shadow_fg);
        assert_eq!(p.heat, expected.heat);
        assert_eq!(
            p.heat[4],
            crate::theme::blend_over("0;255;0", &p.panel, 0.95)
        );

        // Explicit overrides of the derived tokens still win.
        let explicit = ThemeColors {
            ghost2: Some("#010203".into()),
            shadow_bg: Some("#0a0b0c".into()),
            ..colors
        };
        let p = palette_with_config("prism", &explicit, &hues, "#6ee7d8", "#6ee7d8");
        assert_eq!(p.ghost2, "1;2;3");
        assert_eq!(p.shadow_bg, "10;11;12");
        assert_eq!(
            p.shadow_fg,
            crate::theme::blend_over("64;64;64", "10;11;12", 0.22)
        );

        // No base override: prism's tuned values are untouched.
        let p = palette_with_config(
            "prism",
            &ThemeColors::default(),
            &ThemeHues::default(),
            "#6ee7d8",
            "#6ee7d8",
        );
        assert_eq!(p.ghost2, crate::theme::P_GHOST2);
        assert_eq!(p.shadow_bg, crate::theme::P_SHADOW_BG);
        assert_eq!(p.heat, crate::theme::P_HEAT.map(String::from));
    }

    #[test]
    fn hex_helpers_reject_sign_prefixed_digits() {
        assert!(parse_hex_rgb("#+12345").is_none());
        assert!(normalize_hex("#+fffff").is_none());
        let mut palette = Palette::default();
        extend_palette(&mut palette);
        let mut theme = UserTheme::from_palette("signed", &palette);
        theme.colors.bg0 = "#+12345".into();
        assert!(matches!(
            theme.validate(),
            Err(crate::theme_user::UserThemeError::InvalidHex { .. })
        ));
    }
}
