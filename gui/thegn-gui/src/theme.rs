//! Colours, resolved once from a `thegn_proto::theme` preset.
//!
//! The TUI's design tokens are `"R;G;B"` strings (ready for SGR); the GUI
//! parses them into [`Rgba`] here and nowhere else — no colour literal at a
//! draw site, as in the TUI's caps chokepoint. The default is the `prism`
//! preset (thegn's dark default). The terminal's 16-colour palette is derived
//! from the same preset's semantic hues, so panes and chrome agree.

use thegn_gfx::Rgba;
use thegn_proto::theme::{self, Palette, StyleToken};

/// Parse a theme token (`"R;G;B"`); `None` when malformed.
pub fn parse_rgb(token: &str) -> Option<Rgba> {
    let mut it = token.split(';').map(|p| p.trim().parse::<u8>());
    let (r, g, b) = (it.next()?.ok()?, it.next()?.ok()?, it.next()?.ok()?);
    if it.next().is_some() {
        return None;
    }
    Some(Rgba::rgb8(r, g, b))
}

/// `c` with alpha `a` (straight alpha).
pub fn alpha(c: Rgba, a: f32) -> Rgba {
    Rgba([c.0[0], c.0[1], c.0[2], a])
}

/// `a` mixed toward `b` by `t` (in sRGB space; for derived tints only).
pub fn mix(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let l = |i: usize| a.0[i] + (b.0[i] - a.0[i]) * t;
    Rgba([l(0), l(1), l(2), a.0[3] + (b.0[3] - a.0[3]) * t])
}

/// The bright variant of a hue, as the terminal's upper eight colours use it.
fn bright(c: Rgba) -> Rgba {
    mix(c, Rgba::rgb8(255, 255, 255), 0.18)
}

/// `#rrggbb` of an opaque colour.
pub fn hex(c: Rgba) -> String {
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!(
        "#{:02x}{:02x}{:02x}",
        byte(c.0[0]),
        byte(c.0[1]),
        byte(c.0[2])
    )
}

/// A six-digit hex colour, with or without the `#`.
pub fn parse_hex(text: &str) -> Option<Rgba> {
    let digits = text.trim().strip_prefix('#').unwrap_or(text.trim());
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let n = u32::from_str_radix(digits, 16).ok()?;
    Some(Rgba::rgb8((n >> 16) as u8, (n >> 8) as u8, n as u8))
}

/// The colours a theme builder edits: every role a person can pick, in the
/// order the builder lists them. The scrim and the terminal's 256-colour cube
/// are not roles: the scrim follows the preset's shadow and the cube is
/// fixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    Bg0,
    Bg1,
    Panel,
    Panel2,
    Raise,
    Border,
    Focus,
    Accent,
    Text,
    Dim,
    Faint,
    Ghost,
    Red,
    Green,
    Amber,
    Blue,
    Teal,
    Magenta,
    Purple,
    Cursor,
}

impl Role {
    /// Every role, in the builder's order.
    pub const ALL: [Role; 20] = [
        Role::Bg0,
        Role::Bg1,
        Role::Panel,
        Role::Panel2,
        Role::Raise,
        Role::Border,
        Role::Focus,
        Role::Accent,
        Role::Text,
        Role::Dim,
        Role::Faint,
        Role::Ghost,
        Role::Red,
        Role::Green,
        Role::Amber,
        Role::Blue,
        Role::Teal,
        Role::Magenta,
        Role::Purple,
        Role::Cursor,
    ];

    /// The key a saved theme writes it under.
    pub fn key(self) -> &'static str {
        match self {
            Role::Bg0 => "bg0",
            Role::Bg1 => "bg1",
            Role::Panel => "panel",
            Role::Panel2 => "panel2",
            Role::Raise => "raise",
            Role::Border => "border",
            Role::Focus => "focus",
            Role::Accent => "accent",
            Role::Text => "text",
            Role::Dim => "dim",
            Role::Faint => "faint",
            Role::Ghost => "ghost",
            Role::Red => "red",
            Role::Green => "green",
            Role::Amber => "amber",
            Role::Blue => "blue",
            Role::Teal => "teal",
            Role::Magenta => "magenta",
            Role::Purple => "purple",
            Role::Cursor => "cursor",
        }
    }

    /// The role a saved key names.
    pub fn from_key(key: &str) -> Option<Role> {
        Role::ALL.into_iter().find(|r| r.key() == key)
    }

    /// What it is called in the builder.
    pub fn label(self) -> &'static str {
        match self {
            Role::Bg0 => "Background",
            Role::Bg1 => "Bars",
            Role::Panel => "Panels",
            Role::Panel2 => "Selection",
            Role::Raise => "Raised",
            Role::Border => "Borders",
            Role::Focus => "Focus ring",
            Role::Accent => "Accent",
            Role::Text => "Text",
            Role::Dim => "Secondary text",
            Role::Faint => "Muted text",
            Role::Ghost => "Disabled text",
            Role::Red => "Red",
            Role::Green => "Green",
            Role::Amber => "Amber",
            Role::Blue => "Blue",
            Role::Teal => "Teal",
            Role::Magenta => "Magenta",
            Role::Purple => "Purple",
            Role::Cursor => "Cursor",
        }
    }

    /// The colour this role has in `theme`.
    pub fn get(self, theme: &Theme) -> Rgba {
        match self {
            Role::Bg0 => theme.bg0,
            Role::Bg1 => theme.bg1,
            Role::Panel => theme.panel,
            Role::Panel2 => theme.panel2,
            Role::Raise => theme.raise,
            Role::Border => theme.border,
            Role::Focus => theme.focus,
            Role::Accent => theme.accent,
            Role::Text => theme.text,
            Role::Dim => theme.dim,
            Role::Faint => theme.faint,
            Role::Ghost => theme.ghost,
            Role::Red => theme.red,
            Role::Green => theme.green,
            Role::Amber => theme.amber,
            Role::Blue => theme.blue,
            Role::Teal => theme.teal,
            Role::Magenta => theme.magenta,
            Role::Purple => theme.purple,
            Role::Cursor => theme.cursor,
        }
    }
}

/// A theme a person made: a name, the preset it started from, and every
/// role's colour. Saved in the GUI config and offered beside the presets.
#[derive(Clone, Debug, PartialEq)]
pub struct CustomTheme {
    /// Its name: lower-case letters, digits, `-` and `_`.
    pub name: String,
    /// The preset it started from (what Reset in the builder returns to).
    pub base: String,
    /// Colours by role; a role not listed keeps the base preset's.
    pub colors: Vec<(Role, Rgba)>,
}

/// The longest a theme name may be.
pub const CUSTOM_NAME_MAX: usize = 32;

/// Why `name` cannot name a custom theme, or `None` when it can.
pub fn custom_name_problem(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("Give the theme a name".into());
    }
    if name.len() > CUSTOM_NAME_MAX {
        return Some(format!("A name is at most {CUSTOM_NAME_MAX} characters"));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Some("Use lower-case letters, digits, - and _".into());
    }
    if theme::PRESETS.contains(&name) {
        return Some(format!("`{name}` is a built-in theme"));
    }
    None
}

/// Every colour the GUI paints.
#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    /// Preset name.
    pub name: String,
    /// Deepest background (center, terminal background).
    pub bg0: Rgba,
    /// Bars (masthead, tab bar, status bar).
    pub bg1: Rgba,
    /// Side panels (sidebar, right panel).
    pub panel: Rgba,
    /// Selection.
    pub panel2: Rgba,
    /// Hover / raised surfaces.
    pub raise: Rgba,
    /// Hairline separators.
    pub border: Rgba,
    /// Focus ring.
    pub focus: Rgba,
    /// Accent (active tab indicator, focused pane border).
    pub accent: Rgba,
    /// Primary text.
    pub text: Rgba,
    /// Secondary text.
    pub dim: Rgba,
    /// Tertiary text / labels.
    pub faint: Rgba,
    /// Disabled / connectors.
    pub ghost: Rgba,
    /// Semantic hues.
    pub red: Rgba,
    /// Success.
    pub green: Rgba,
    /// Warning / observer.
    pub amber: Rgba,
    /// Info.
    pub blue: Rgba,
    /// Teal.
    pub teal: Rgba,
    /// Magenta.
    pub magenta: Rgba,
    /// Purple.
    pub purple: Rgba,
    /// Overlay scrim.
    pub scrim: Rgba,
    /// Terminal default foreground.
    pub term_fg: Rgba,
    /// Terminal default background.
    pub term_bg: Rgba,
    /// Terminal cursor.
    pub cursor: Rgba,
    /// The terminal's 16 ANSI colours.
    pub ansi: [Rgba; 16],
}

impl Default for Theme {
    fn default() -> Self {
        Self::preset("prism").unwrap_or_else(|| Self::from_palette("prism", &Palette::default()))
    }
}

impl Theme {
    /// A named `thegn_proto::theme` preset (see `theme::PRESETS`).
    pub fn preset(name: &str) -> Option<Self> {
        let mut p = theme::preset(name)?;
        theme::extend_palette(&mut p);
        Some(Self::from_palette(name, &p))
    }

    /// A built-in preset or one of `customs`, by name.
    pub fn resolve(name: &str, customs: &[CustomTheme]) -> Option<Self> {
        match customs.iter().find(|c| c.name == name) {
            Some(custom) => Self::custom(custom),
            None => Self::preset(name),
        }
    }

    /// A custom theme: its base preset with its colours put over it. `None`
    /// when the base is not a preset.
    pub fn custom(custom: &CustomTheme) -> Option<Self> {
        let mut theme = Self::preset(&custom.base)?;
        for (role, color) in &custom.colors {
            theme.set_role(*role, *color);
        }
        theme.name = custom.name.clone();
        Some(theme)
    }

    /// Set one role, and everything the theme derives from it: the terminal's
    /// default colours and the ANSI entries that follow the hues and text
    /// tones, the cursor following the accent until it is set itself.
    pub fn set_role(&mut self, role: Role, c: Rgba) {
        match role {
            Role::Bg0 => {
                self.bg0 = c;
                self.term_bg = c;
            }
            Role::Bg1 => self.bg1 = c,
            Role::Panel => self.panel = c,
            Role::Panel2 => self.panel2 = c,
            Role::Raise => {
                self.raise = c;
                self.ansi[0] = c;
            }
            Role::Border => self.border = c,
            Role::Focus => self.focus = c,
            Role::Accent => {
                self.accent = c;
                self.cursor = c;
            }
            Role::Text => {
                self.text = c;
                self.term_fg = c;
                self.ansi[15] = c;
            }
            Role::Dim => {
                self.dim = c;
                self.ansi[7] = c;
            }
            Role::Faint => {
                self.faint = c;
                self.ansi[8] = c;
            }
            Role::Ghost => self.ghost = c,
            Role::Red => {
                self.red = c;
                (self.ansi[1], self.ansi[9]) = (c, bright(c));
            }
            Role::Green => {
                self.green = c;
                (self.ansi[2], self.ansi[10]) = (c, bright(c));
            }
            Role::Amber => {
                self.amber = c;
                (self.ansi[3], self.ansi[11]) = (c, bright(c));
            }
            Role::Blue => {
                self.blue = c;
                (self.ansi[4], self.ansi[12]) = (c, bright(c));
            }
            Role::Magenta => {
                self.magenta = c;
                (self.ansi[5], self.ansi[13]) = (c, bright(c));
            }
            Role::Teal => {
                self.teal = c;
                (self.ansi[6], self.ansi[14]) = (c, bright(c));
            }
            Role::Purple => self.purple = c,
            Role::Cursor => self.cursor = c,
        }
    }

    /// Derive a high-contrast variant while preserving this palette's hue and
    /// surface choices. Against every common surface (or as near as the
    /// palette allows): text is 15:1, the secondary text roles 10:1 and 7:1,
    /// and borders, the focus ring and the accent 7:1 (the 3:1 non-text
    /// minimum is far below this), so panel edges and the focused control are
    /// drawn, not implied.
    pub fn high_contrast(&self) -> Self {
        let mut theme = self.clone();
        let surfaces = [self.bg0, self.bg1, self.panel, self.panel2];
        let up = |c, min| crate::ui::tokens::ensure_contrast(c, &surfaces, min);
        theme.text = up(self.text, 15.0);
        theme.dim = up(self.dim, 10.0);
        theme.faint = up(self.faint, 7.0);
        theme.ghost = up(self.ghost, 7.0);
        theme.border = up(self.border, 7.0);
        theme.focus = up(self.focus, 7.0);
        theme.accent = up(self.accent, 7.0);
        theme
    }

    /// Resolve a palette. Malformed tokens fall back to the prism default's.
    pub fn from_palette(name: &str, p: &Palette) -> Self {
        let d = Palette::default();
        let c_frag = |v: &str, fallback: &str| {
            parse_rgb(v)
                .or_else(|| parse_rgb(fallback))
                .unwrap_or(Rgba::rgb8(128, 128, 128))
        };
        let c = |token: StyleToken| {
            p.resolve_style_token(token, thegn_proto::termcaps::ColorDepth::Truecolor)
                .map(|(r, g, b)| Rgba::rgb8(r, g, b))
                .unwrap_or_else(|| c_frag(p.style_token(token), d.style_token(token)))
        };
        let bg0 = c(StyleToken::Bg0);
        let text = c(StyleToken::Text);
        let dim = c(StyleToken::Dim);
        let faint = c(StyleToken::Faint);
        let red = c(StyleToken::Red);
        let green = c(StyleToken::Green);
        let amber = c(StyleToken::Amber);
        let blue = c(StyleToken::Blue);
        let magenta = c(StyleToken::Magenta);
        let teal = c(StyleToken::Teal);
        let raise = c(StyleToken::Raise);
        let ansi = [
            raise,
            red,
            green,
            amber,
            blue,
            magenta,
            teal,
            dim,
            faint,
            bright(red),
            bright(green),
            bright(amber),
            bright(blue),
            bright(magenta),
            bright(teal),
            text,
        ];
        let accent = c(StyleToken::Accent);
        Self {
            name: name.to_string(),
            bg0,
            bg1: c(StyleToken::Bg1),
            panel: c(StyleToken::Panel),
            panel2: c(StyleToken::Panel2),
            raise,
            border: c(StyleToken::Border),
            focus: c(StyleToken::Focus),
            accent,
            text,
            dim,
            faint,
            ghost: c(StyleToken::Ghost),
            red,
            green,
            amber,
            blue,
            teal,
            magenta,
            purple: c(StyleToken::Purple),
            scrim: alpha(c_frag(&p.shadow_bg, &d.shadow_bg), 0.55),
            term_fg: text,
            term_bg: bg0,
            cursor: accent,
            ansi,
        }
    }

    /// The xterm 256-colour entry `i`: 0–15 from the theme, then the
    /// standard 6×6×6 cube and grey ramp.
    pub fn indexed(&self, i: u8) -> Rgba {
        match i {
            0..=15 => self.ansi[i as usize],
            16..=231 => {
                let n = i - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                Rgba::rgb8(level(n / 36), level((n / 6) % 6), level(n % 6))
            }
            232..=255 => {
                let v = 8 + (i - 232) * 10;
                Rgba::rgb8(v, v, v)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tokens_and_rejects_junk() {
        assert_eq!(parse_rgb("11;14;22"), Some(Rgba::rgb8(11, 14, 22)));
        assert_eq!(parse_rgb("1;2"), None);
        assert_eq!(parse_rgb("1;2;3;4"), None);
        assert_eq!(parse_rgb("a;b;c"), None);
    }

    #[test]
    fn default_is_prism_and_terminal_palette_follows_the_hues() {
        let t = Theme::default();
        assert_eq!(t.name, "prism");
        assert_eq!(t.bg0, parse_rgb(theme::P_BG0).unwrap());
        assert_eq!(t.ansi[1], parse_rgb(theme::HUE_RED).unwrap());
        assert_eq!(t.ansi[6], parse_rgb(theme::HUE_TEAL).unwrap());
        assert_eq!(t.term_bg, t.bg0);
        assert_eq!(t.indexed(16), Rgba::rgb8(0, 0, 0));
        assert_eq!(t.indexed(231), Rgba::rgb8(255, 255, 255));
        assert_eq!(t.indexed(255), Rgba::rgb8(238, 238, 238));
    }

    #[test]
    fn every_preset_resolves() {
        for name in theme::PRESETS {
            assert!(Theme::preset(name).is_some(), "{name}");
        }
        assert!(Theme::preset("no-such-theme").is_none());
    }

    #[test]
    fn palette_resolution_uses_shared_style_tokens() {
        use thegn_proto::theme::Hues;

        let palette = Palette {
            bg0: "1;2;3".into(),
            bg1: "4;5;6".into(),
            panel: "7;8;9".into(),
            panel2: "10;11;12".into(),
            raise: "13;14;15".into(),
            border: "16;17;18".into(),
            focus: "19;20;21".into(),
            text: "22;23;24".into(),
            dim: "25;26;27".into(),
            faint: "28;29;30".into(),
            ghost: "31;32;33".into(),
            ghost2: "34;35;36".into(),
            ghost3: "37;38;39".into(),
            accent: "40;41;42".into(),
            chip_fg: "43;44;45".into(),
            hues: Hues {
                teal: "46;47;48".into(),
                magenta: "49;50;51".into(),
                purple: "52;53;54".into(),
                green: "55;56;57".into(),
                amber: "58;59;60".into(),
                red: "61;62;63".into(),
                blue: "64;65;66".into(),
                orange: "67;68;69".into(),
            },
            ..Palette::default()
        };

        let resolved = Theme::from_palette("custom", &palette);
        let gui_role = |token| match token {
            StyleToken::Bg0 => Role::Bg0,
            StyleToken::Bg1 => Role::Bg1,
            StyleToken::Panel => Role::Panel,
            StyleToken::Panel2 => Role::Panel2,
            StyleToken::Raise => Role::Raise,
            StyleToken::Border => Role::Border,
            StyleToken::Focus => Role::Focus,
            StyleToken::Text => Role::Text,
            StyleToken::Dim => Role::Dim,
            StyleToken::Faint => Role::Faint,
            StyleToken::Ghost => Role::Ghost,
            StyleToken::Accent => Role::Accent,
            StyleToken::Teal => Role::Teal,
            StyleToken::Magenta => Role::Magenta,
            StyleToken::Purple => Role::Purple,
            StyleToken::Green => Role::Green,
            StyleToken::Amber => Role::Amber,
            StyleToken::Red => Role::Red,
            StyleToken::Blue => Role::Blue,
            StyleToken::Ghost2 | StyleToken::Ghost3 | StyleToken::ChipFg | StyleToken::Orange => {
                panic!("TUI-only token {} has no native GUI role", token.label())
            }
        };
        let roles = [
            (StyleToken::Bg0, resolved.bg0, (1, 2, 3)),
            (StyleToken::Bg1, resolved.bg1, (4, 5, 6)),
            (StyleToken::Panel, resolved.panel, (7, 8, 9)),
            (StyleToken::Panel2, resolved.panel2, (10, 11, 12)),
            (StyleToken::Raise, resolved.raise, (13, 14, 15)),
            (StyleToken::Border, resolved.border, (16, 17, 18)),
            (StyleToken::Focus, resolved.focus, (19, 20, 21)),
            (StyleToken::Text, resolved.text, (22, 23, 24)),
            (StyleToken::Dim, resolved.dim, (25, 26, 27)),
            (StyleToken::Faint, resolved.faint, (28, 29, 30)),
            (StyleToken::Ghost, resolved.ghost, (31, 32, 33)),
            (StyleToken::Accent, resolved.accent, (40, 41, 42)),
            (StyleToken::Teal, resolved.teal, (46, 47, 48)),
            (StyleToken::Magenta, resolved.magenta, (49, 50, 51)),
            (StyleToken::Purple, resolved.purple, (52, 53, 54)),
            (StyleToken::Green, resolved.green, (55, 56, 57)),
            (StyleToken::Amber, resolved.amber, (58, 59, 60)),
            (StyleToken::Red, resolved.red, (61, 62, 63)),
            (StyleToken::Blue, resolved.blue, (64, 65, 66)),
        ];
        assert_eq!(roles.len(), 19);
        for (token, actual, expected) in roles {
            assert_eq!(
                gui_role(token).key(),
                token.label(),
                "GUI key for {}",
                token.label()
            );
            assert_eq!(
                actual,
                Rgba::rgb8(expected.0, expected.1, expected.2),
                "{}",
                token.label()
            );
            assert_eq!(
                palette.resolve_style_token(token, thegn_proto::termcaps::ColorDepth::Truecolor),
                Some(expected),
                "{} shared resolution",
                token.label()
            );
        }
    }

    #[test]
    fn hex_round_trips_every_channel_value() {
        for v in [0u8, 1, 17, 128, 254, 255] {
            let c = Rgba::rgb8(v, 255 - v, v / 2);
            assert_eq!(parse_hex(&hex(c)), Some(c), "{v}");
        }
        assert_eq!(hex(Rgba::rgb8(171, 205, 239)), "#abcdef");
        assert_eq!(
            parse_hex("ABCDEF"),
            Some(Rgba::rgb8(171, 205, 239)),
            "the # is optional, case is not significant"
        );
        assert_eq!(parse_hex(" #abcdef "), Some(Rgba::rgb8(171, 205, 239)));
        for bad in [
            "", "#", "#abc", "#abcdeg", "#abcdef0", "12345", "#12 456", "#é12345",
        ] {
            assert_eq!(parse_hex(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn setting_a_role_moves_what_the_theme_derives_from_it() {
        let mut t = Theme::default();
        let blue = Rgba::rgb8(10, 20, 250);
        t.set_role(Role::Blue, blue);
        assert_eq!((t.blue, t.ansi[4]), (blue, blue));
        assert_eq!(
            t.ansi[12],
            mix(blue, Rgba::rgb8(255, 255, 255), 0.18),
            "the bright variant follows"
        );
        let pink = Rgba::rgb8(250, 10, 120);
        t.set_role(Role::Accent, pink);
        assert_eq!(
            (t.accent, t.cursor),
            (pink, pink),
            "the cursor follows the accent"
        );
        t.set_role(Role::Cursor, blue);
        assert_eq!((t.accent, t.cursor), (pink, blue), "until it is set itself");
        let white = Rgba::rgb8(250, 250, 250);
        t.set_role(Role::Text, white);
        assert_eq!((t.term_fg, t.ansi[15]), (white, white));
        let black = Rgba::rgb8(1, 1, 1);
        t.set_role(Role::Bg0, black);
        assert_eq!(t.term_bg, black);
        // Setting every role to what it already is changes nothing.
        let before = Theme::default();
        let mut same = Theme::default();
        for role in Role::ALL {
            let c = role.get(&before);
            same.set_role(role, c);
        }
        assert_eq!(same.bg0, before.bg0);
        assert_eq!(same.ansi, before.ansi, "no derived colour drifts");
        assert_eq!(same.cursor, before.cursor);
    }

    #[test]
    fn roles_have_unique_keys_and_labels_and_read_back_what_was_set() {
        let mut keys: Vec<_> = Role::ALL.iter().map(|r| r.key()).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), Role::ALL.len());
        for role in Role::ALL {
            assert_eq!(Role::from_key(role.key()), Some(role));
            assert!(!role.label().is_empty());
            let mut t = Theme::default();
            let c = Rgba::rgb8(3, 5, 7);
            t.set_role(role, c);
            assert_eq!(role.get(&t), c, "{role:?}");
        }
        assert_eq!(Role::from_key("scrim"), None);
    }

    #[test]
    fn a_custom_theme_is_its_base_with_its_colours_over_it() {
        let red = Rgba::rgb8(200, 30, 30);
        let custom = CustomTheme {
            name: "mine".into(),
            base: "nord".into(),
            colors: vec![(Role::Red, red), (Role::Bg0, Rgba::rgb8(1, 2, 3))],
        };
        let t = Theme::custom(&custom).unwrap();
        let nord = Theme::preset("nord").unwrap();
        assert_eq!(
            (t.name.as_str(), t.red, t.bg0),
            ("mine", red, Rgba::rgb8(1, 2, 3))
        );
        assert_eq!(t.green, nord.green, "a role not listed keeps the base's");
        assert_eq!(
            Theme::resolve("mine", std::slice::from_ref(&custom)),
            Some(t)
        );
        assert_eq!(
            Theme::resolve("nord", std::slice::from_ref(&custom)),
            Some(nord)
        );
        assert_eq!(Theme::resolve("gone", std::slice::from_ref(&custom)), None);
        let orphan = CustomTheme {
            base: "no-such".into(),
            ..custom
        };
        assert_eq!(Theme::custom(&orphan), None);
    }

    #[test]
    fn custom_names_are_short_lowercase_slugs_that_are_not_presets() {
        assert_eq!(custom_name_problem("my-theme_2"), None);
        assert!(custom_name_problem("").is_some());
        assert!(custom_name_problem("My Theme").is_some());
        assert!(custom_name_problem("a.b").is_some());
        assert!(custom_name_problem(&"x".repeat(CUSTOM_NAME_MAX + 1)).is_some());
        assert_eq!(custom_name_problem(&"x".repeat(CUSTOM_NAME_MAX)), None);
        assert!(custom_name_problem("prism").unwrap().contains("built-in"));
    }

    #[test]
    fn high_contrast_variant_is_stronger_than_the_palette_for_every_preset() {
        use crate::ui::tokens::worst_contrast as contrast;
        let (white, black) = (Rgba::rgb8(255, 255, 255), Rgba::rgb8(0, 0, 0));
        for name in theme::PRESETS {
            let base = Theme::preset(name).unwrap();
            let hc = base.high_contrast();
            let surfaces = [hc.bg0, hc.bg1, hc.panel, hc.panel2];
            // The target, or the best any colour can do on these surfaces
            // (a mid-tone palette cannot reach 15:1 with anything).
            let best = contrast(white, &surfaces).max(contrast(black, &surfaces));
            let reaches = |c: Rgba, min: f32| contrast(c, &surfaces) >= min.min(best) - 0.01;
            assert!(reaches(hc.text, 15.0), "{name} text");
            assert!(reaches(hc.dim, 10.0), "{name} dim");
            for color in [hc.faint, hc.ghost, hc.accent, hc.border, hc.focus] {
                assert!(reaches(color, 7.0), "{name} AAA");
            }
            // Never weaker than the palette it came from.
            assert!(contrast(hc.border, &surfaces) >= contrast(base.border, &surfaces) - 0.01);
            assert!(contrast(hc.dim, &surfaces) >= contrast(base.dim, &surfaces) - 0.01);
        }
    }
}
