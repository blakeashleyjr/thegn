//! The thegn design system: token palette for the native host's
//! in-process chrome (sidebar, panel, tabbar, statusbar, layers).
//!
//! Colors are "R;G;B" fragments ready for `\x1b[38;2;{}m` / `\x1b[48;2;{}m`.
//! Values are the mockup's gamut-mapped sRGB — do not re-derive from oklch.
//!
//! The default preset is "prism" (the max-TUI redesign palette): a six-step
//! foreground ramp (text → dim → faint → ghost → ghost2 → ghost3), five
//! background shades (bg0 → raise), eight semantic hues, a commit-heat ramp,
//! and shadow/chip tokens for layer compositing. Legacy presets keep their
//! 12 original slots; the extension tokens are derived via [`extend_palette`].
#![allow(dead_code)]

use std::fmt::Write as _;
mod roles;
pub use roles::{Band, OwnerRole, RampId, SeriesRole, StateRole, band_of};
mod style;
pub use style::{PaletteSlot, StyleToken};

// ---- legacy storm surfaces (the pre-prism default, kept as a preset) ----
pub const BG0: &str = "20;22;31"; // deepest background
pub const BG1: &str = "26;29;41"; // bar / surface
pub const PANEL: &str = "33;36;50"; // panel
pub const PANEL2: &str = "40;44;62"; // panel-2 / selection
pub const RAISE: &str = "47;52;72"; // raised / hover
pub const BORDER: &str = "62;68;92"; // borders / rules

// ---- legacy text ramp ----
pub const TEXT: &str = "224;228;240"; // primary
pub const DIM: &str = "154;160;180"; // secondary
pub const FAINT: &str = "101;107;128"; // tertiary / labels
pub const GHOST: &str = "72;77;96"; // connectors / disabled

// ---- legacy accents ----
pub const TEAL: &str = "118;238;222"; // storm accent (#76eede)
pub const MAGENTA: &str = "240;131;186";
pub const PURPLE: &str = "178;148;250";
pub const GREEN: &str = "121;227;165";
pub const AMBER: &str = "240;198;116";
pub const RED: &str = "247;118;142";

// ---- agent identity hues (codex=GREEN, aider=AMBER, gemini=PURPLE) ----
pub const CORAL: &str = "240;145;125"; // claude
pub const BLUE: &str = "120;170;245"; // shell

// ---- legacy focus / frame defaults ----
pub const FRAME: &str = "170;177;196"; // pane/edge frame lines (#aab1c4)
pub const FOCUS: &str = "155;209;255"; // focused frame + highlights (#9bd1ff)

// ---- prism: the redesign default (mockup-exact sRGB) ----
// surfaces b0..b4
pub const P_BG0: &str = "11;14;22"; // #0b0e16
pub const P_BG1: &str = "16;20;31"; // #10141f
pub const P_PANEL: &str = "21;26;40"; // #151a28
// The alternate list tint: `panel` half-way to `bg0`. Sidebar project blocks
// alternate panel/panel_alt so two abutting repos never read as one (the
// boundary used to be a blank row). Half and no further, so the `bg0` header
// band keeps a full surface step against BOTH parities — see `extend_palette`.
pub const P_PANEL_ALT: &str = "16;20;31"; // #10141f
pub const P_PANEL2: &str = "26;32;49"; // #1a2031
pub const P_RAISE: &str = "34;41;66"; // #222942
// fg ramp t d f g g2 g3
pub const P_TEXT: &str = "237;240;248"; // #edf0f8
pub const P_DIM: &str = "198;204;219"; // #c6ccdb (brighter secondary — readable on dark panels)
pub const P_FAINT: &str = "122;129;151"; // #7a8197
// ghost..ghost3 are the structural floor (glyph scaffolding, rules, fills), but
// chrome also tints recessive metadata with them (timestamps, counts, empty
// states, key hints, path prefixes). The earlier values read as grey-on-grey
// (~2:1 on the panel); the whole tier is now lifted so even ghost3 clears WCAG
// ~3:1 on bg0/bg1/panel, while staying strictly below `faint` and descending
// (ghost > ghost2 > ghost3). See `ghost_tier_stays_legible_on_standard_surfaces`.
pub const P_GHOST: &str = "111;120;142"; // #6f788e
pub const P_GHOST2: &str = "103;112;132"; // #677084
pub const P_GHOST3: &str = "96;104;123"; // #60687b
// layer compositing
pub const P_SHADOW_BG: &str = "5;7;12"; // #05070c
pub const P_SHADOW_FG: &str = "28;34;51"; // #1c2233
// semantic hues
pub const HUE_TEAL: &str = "110;231;216"; // #6ee7d8 (also the default accent)
pub const HUE_MAGENTA: &str = "239;143;196"; // #ef8fc4
pub const HUE_PURPLE: &str = "182;156;242"; // #b69cf2
pub const HUE_GREEN: &str = "127;220;160"; // #7fdca0
pub const HUE_AMBER: &str = "230;194;100"; // #e6c264
pub const HUE_RED: &str = "239;111;111"; // #ef6f6f
pub const HUE_BLUE: &str = "127;180;236"; // #7fb4ec
pub const HUE_ORANGE: &str = "240;157;106"; // #f09d6a
// commit-heat ramp h0..h4
pub const P_HEAT: [&str; 5] = [
    "26;35;48",    // #1a2330
    "30;64;52",    // #1e4034
    "44;106;78",   // #2c6a4e
    "69;164;114",  // #45a472
    "138;232;173", // #8ae8ad
];

pub const RESET: &str = "\u{1b}[0m";

/// The eight semantic hues, addressable by name. Chrome code uses these for
/// status/identity coloring instead of hardcoding RGB.
///
/// Serde'd as the lowercase name (`"teal"`), so a cached calendar event or a
/// plugin payload names a *role* the active theme resolves — never an RGB
/// value, which would ignore the user's palette and break light mode.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Hue {
    Teal,
    Magenta,
    Purple,
    Green,
    Amber,
    Red,
    Blue,
    Orange,
}

/// The named catalog of shared colors a frontend token table lists (stable
/// labels, stable order). Each name is one [`StyleToken`]: a palette slot or a
/// hue, and it resolves through [`Palette::resolve_style`] like any other
/// token, so the catalog adds names, never a second resolver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StyleName {
    Bg0,
    Bg1,
    Panel,
    Panel2,
    Raise,
    Border,
    Focus,
    Text,
    Dim,
    Faint,
    Ghost,
    Ghost2,
    Ghost3,
    Accent,
    ChipFg,
    Teal,
    Magenta,
    Purple,
    Green,
    Amber,
    Red,
    Blue,
    Orange,
}

impl StyleName {
    /// All tokens in stable frontend-label order.
    pub const ALL: [Self; 23] = [
        Self::Bg0,
        Self::Bg1,
        Self::Panel,
        Self::Panel2,
        Self::Raise,
        Self::Border,
        Self::Focus,
        Self::Text,
        Self::Dim,
        Self::Faint,
        Self::Ghost,
        Self::Ghost2,
        Self::Ghost3,
        Self::Accent,
        Self::ChipFg,
        Self::Teal,
        Self::Magenta,
        Self::Purple,
        Self::Green,
        Self::Amber,
        Self::Red,
        Self::Blue,
        Self::Orange,
    ];

    /// The shared [`StyleToken`] this name stands for.
    pub const fn token(self) -> StyleToken {
        match self {
            Self::Bg0 => StyleToken::Slot(PaletteSlot::Bg0),
            Self::Bg1 => StyleToken::Slot(PaletteSlot::Bg1),
            Self::Panel => StyleToken::Slot(PaletteSlot::Panel),
            Self::Panel2 => StyleToken::Slot(PaletteSlot::Panel2),
            Self::Raise => StyleToken::Slot(PaletteSlot::Raise),
            Self::Border => StyleToken::Slot(PaletteSlot::Border),
            Self::Focus => StyleToken::Slot(PaletteSlot::Focus),
            Self::Text => StyleToken::Slot(PaletteSlot::Text),
            Self::Dim => StyleToken::Slot(PaletteSlot::Dim),
            Self::Faint => StyleToken::Slot(PaletteSlot::Faint),
            Self::Ghost => StyleToken::Slot(PaletteSlot::Ghost),
            Self::Ghost2 => StyleToken::Slot(PaletteSlot::Ghost2),
            Self::Ghost3 => StyleToken::Slot(PaletteSlot::Ghost3),
            Self::Accent => StyleToken::Slot(PaletteSlot::Accent),
            Self::ChipFg => StyleToken::Slot(PaletteSlot::ChipFg),
            Self::Teal => StyleToken::Hue(Hue::Teal),
            Self::Magenta => StyleToken::Hue(Hue::Magenta),
            Self::Purple => StyleToken::Hue(Hue::Purple),
            Self::Green => StyleToken::Hue(Hue::Green),
            Self::Amber => StyleToken::Hue(Hue::Amber),
            Self::Red => StyleToken::Hue(Hue::Red),
            Self::Blue => StyleToken::Hue(Hue::Blue),
            Self::Orange => StyleToken::Hue(Hue::Orange),
        }
    }

    /// Stable snake-case label shared by frontend token catalogs.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bg0 => "bg0",
            Self::Bg1 => "bg1",
            Self::Panel => "panel",
            Self::Panel2 => "panel2",
            Self::Raise => "raise",
            Self::Border => "border",
            Self::Focus => "focus",
            Self::Text => "text",
            Self::Dim => "dim",
            Self::Faint => "faint",
            Self::Ghost => "ghost",
            Self::Ghost2 => "ghost2",
            Self::Ghost3 => "ghost3",
            Self::Accent => "accent",
            Self::ChipFg => "chip_fg",
            Self::Teal => "teal",
            Self::Magenta => "magenta",
            Self::Purple => "purple",
            Self::Green => "green",
            Self::Amber => "amber",
            Self::Red => "red",
            Self::Blue => "blue",
            Self::Orange => "orange",
        }
    }
}



impl Hue {
    pub const ALL: [Hue; 8] = [
        Hue::Teal,
        Hue::Magenta,
        Hue::Purple,
        Hue::Green,
        Hue::Amber,
        Hue::Red,
        Hue::Blue,
        Hue::Orange,
    ];
}

/// The semantic-hue set of a palette: identity and status colors that ride
/// with the preset (light mode swaps these for darker, paper-legible values).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hues {
    pub teal: String,
    pub magenta: String,
    pub purple: String,
    pub green: String,
    pub amber: String,
    pub red: String,
    pub blue: String,
    pub orange: String,
}

impl Hues {
    /// The prism hue set (mockup values) — the default for dark presets.
    pub fn prism() -> Hues {
        Hues {
            teal: HUE_TEAL.into(),
            magenta: HUE_MAGENTA.into(),
            purple: HUE_PURPLE.into(),
            green: HUE_GREEN.into(),
            amber: HUE_AMBER.into(),
            red: HUE_RED.into(),
            blue: HUE_BLUE.into(),
            orange: HUE_ORANGE.into(),
        }
    }
}

/// The resolved chrome palette: every surface, text, frame, hue, and
/// compositing color the host renders with, as "R;G;B" fragments. Defaults
/// mirror the prism preset; `Config::palette()` overlays any `[theme]` /
/// `[theme.colors]` / `[theme.hues]` overrides so chrome code reads colors
/// from here instead of the constants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Palette {
    pub bg0: String,
    pub bg1: String,
    pub panel: String,
    /// The alternate list tint, a shade of `panel` toward `bg0`. Sidebar
    /// project blocks alternate between `panel` and this so two abutting
    /// projects read as two blocks without spending a blank row on the
    /// boundary. Derived (see [`extend_palette`]) — it must stay between `bg0`
    /// and `panel`, and never past the midpoint, so the `bg0` header band still
    /// reads as the block start whichever tint its block took.
    pub panel_alt: String,
    pub panel2: String,
    pub raise: String,
    /// Frame lines around panes and chrome edges.
    pub border: String,
    /// The frame/highlight color of whatever owns focus.
    pub focus: String,
    pub text: String,
    pub dim: String,
    pub faint: String,
    pub ghost: String,
    pub accent: String,
    /// Foreground ramp step below ghost (mockup g2): structural glyphs.
    pub ghost2: String,
    /// Deepest structural foreground (mockup g3): rules, fills, tracks.
    pub ghost3: String,
    /// Background of layer shadow cells.
    pub shadow_bg: String,
    /// Foreground of layer shadow cells (content kept, darkened).
    pub shadow_fg: String,
    /// Text inside inverse chips (≈ bg0 so chips read as filled).
    pub chip_fg: String,
    /// Sidebar activity dot — worktree busy / agent working (white).
    pub activity_active: String,
    /// Sidebar activity dot — agent **blocked on you** (red): it asked a
    /// question, or a queue needs a human. The urgent one.
    pub activity_waiting: String,
    /// Sidebar activity dot — agent **finished** and awaiting you (amber).
    /// Distinct from `activity_waiting` so "your turn" doesn't shout as loudly
    /// as "I'm stuck on a question": both used to be the same red.
    pub activity_done: String,
    /// Semantic hues (identity + status colors).
    pub hues: Hues,
    /// Commit-calendar heat ramp, cold → hot.
    pub heat: [String; 5],
}

fn parse_rgb_fragment(fragment: &str) -> Option<(u8, u8, u8)> {
    let mut channels = fragment
        .split(';')
        .map(|channel| channel.trim().parse::<u8>().ok());
    let (r, g, b) = (channels.next()??, channels.next()??, channels.next()??);
    channels.next().is_none().then_some((r, g, b))
}

impl Default for Palette {
    fn default() -> Self {
        Palette {
            bg0: P_BG0.into(),
            bg1: P_BG1.into(),
            panel: P_PANEL.into(),
            panel_alt: P_PANEL_ALT.into(),
            panel2: P_PANEL2.into(),
            raise: P_RAISE.into(),
            border: P_GHOST.into(),
            focus: HUE_TEAL.into(),
            text: P_TEXT.into(),
            dim: P_DIM.into(),
            faint: P_FAINT.into(),
            ghost: P_GHOST.into(),
            accent: HUE_TEAL.into(),
            ghost2: P_GHOST2.into(),
            ghost3: P_GHOST3.into(),
            shadow_bg: P_SHADOW_BG.into(),
            shadow_fg: P_SHADOW_FG.into(),
            chip_fg: P_BG0.into(),
            activity_active: P_TEXT.into(),
            activity_waiting: HUE_RED.into(),
            activity_done: HUE_AMBER.into(),
            hues: Hues::prism(),
            heat: P_HEAT.map(String::from),
        }
    }
}

impl Palette {
    /// Every slot with its token name: the one list both directions of the
    /// token map use. Destructured in full, so a new slot cannot be left out.
    fn slots_mut(&mut self) -> Vec<(&'static str, &mut String)> {
        let Palette {
            bg0,
            bg1,
            panel,
            panel_alt,
            panel2,
            raise,
            border,
            focus,
            text,
            dim,
            faint,
            ghost,
            accent,
            ghost2,
            ghost3,
            shadow_bg,
            shadow_fg,
            chip_fg,
            activity_active,
            activity_waiting,
            activity_done,
            hues,
            heat,
        } = self;
        let Hues {
            teal,
            magenta,
            purple,
            green,
            amber,
            red,
            blue,
            orange,
        } = hues;
        let [heat0, heat1, heat2, heat3, heat4] = heat;
        vec![
            ("bg0", bg0),
            ("bg1", bg1),
            ("panel", panel),
            ("panel_alt", panel_alt),
            ("panel2", panel2),
            ("raise", raise),
            ("border", border),
            ("focus", focus),
            ("text", text),
            ("dim", dim),
            ("faint", faint),
            ("ghost", ghost),
            ("accent", accent),
            ("ghost2", ghost2),
            ("ghost3", ghost3),
            ("shadow_bg", shadow_bg),
            ("shadow_fg", shadow_fg),
            ("chip_fg", chip_fg),
            ("activity_active", activity_active),
            ("activity_waiting", activity_waiting),
            ("activity_done", activity_done),
            ("teal", teal),
            ("magenta", magenta),
            ("purple", purple),
            ("green", green),
            ("amber", amber),
            ("red", red),
            ("blue", blue),
            ("orange", orange),
            ("heat0", heat0),
            ("heat1", heat1),
            ("heat2", heat2),
            ("heat3", heat3),
            ("heat4", heat4),
        ]
    }

    /// Every color by token name, as `R;G;B` fragments. Names follow the
    /// `[theme.colors]` and `[theme.hues]` keys; the heat ramp is `heat0` to
    /// `heat4`.
    pub fn tokens(&self) -> std::collections::BTreeMap<String, String> {
        let mut palette = self.clone();
        palette
            .slots_mut()
            .into_iter()
            .map(|(name, slot)| (name.to_owned(), std::mem::take(slot)))
            .collect()
    }

    /// This palette with the colors `tokens` names. Unknown names and values
    /// that are not `R;G;B` are ignored.
    #[must_use]
    pub fn with_tokens(mut self, tokens: &std::collections::BTreeMap<String, String>) -> Palette {
        for (name, slot) in self.slots_mut() {
            if let Some(value) = tokens.get(name)
                && parse_rgb_fragment(value).is_some()
            {
                slot.clone_from(value);
            }
        }
        self
    }

    /// The palette fragment (`R;G;B`) of a named catalog color.
    pub fn style_token(&self, name: StyleName) -> &str {
        match name.token() {
            StyleToken::Hue(hue) => self.hue(hue),
            StyleToken::Slot(slot) => self.slot(slot),
            // `StyleName::token` only yields slots and hues.
            _ => &self.text,
        }
    }

    /// Resolve a named catalog color to sRGB through [`Self::resolve_style`].
    pub fn resolve_style_token(
        &self,
        name: StyleName,
        depth: crate::termcaps::ColorDepth,
    ) -> Option<(u8, u8, u8)> {
        self.resolve_style(name.token(), depth)
    }

    /// Resolve a monitor ramp level through [`Self::resolve_style`]: ANSI16
    /// terminals use three semantic bands; richer depths keep the eight-step
    /// palette ramp. The level is clamped in both cases.
    pub fn resolve_ramp_level(
        &self,
        id: RampId,
        level: u8,
        depth: crate::termcaps::ColorDepth,
    ) -> Option<(u8, u8, u8)> {
        self.resolve_style(StyleToken::Ramp(id, level), depth)
    }

    /// Resolve all eight monitor ramp levels together for a frontend cache.
    ///
    /// Richer depths build the palette ramp once, while ANSI16 delegates each
    /// level to the same band policy as [`Self::resolve_ramp_level`].
    pub fn resolve_ramp(
        &self,
        id: RampId,
        depth: crate::termcaps::ColorDepth,
    ) -> [Option<(u8, u8, u8)>; 8] {
        if depth == crate::termcaps::ColorDepth::Ansi16 {
            return std::array::from_fn(|level| self.resolve_ramp_level(id, level as u8, depth));
        }

        let ramp = self.ramp(id);
        std::array::from_fn(|level| parse_rgb_fragment(&ramp[level]))
    }

    /// Resolve a semantic hue to its "R;G;B" fragment.
    pub fn hue(&self, h: Hue) -> &str {
        match h {
            Hue::Teal => &self.hues.teal,
            Hue::Magenta => &self.hues.magenta,
            Hue::Purple => &self.hues.purple,
            Hue::Green => &self.hues.green,
            Hue::Amber => &self.hues.amber,
            Hue::Red => &self.hues.red,
            Hue::Blue => &self.hues.blue,
            Hue::Orange => &self.hues.orange,
        }
    }

    /// Heat-ramp color for a level 0..=4 (clamped).
    pub fn heat(&self, level: usize) -> &str {
        &self.heat[level.min(4)]
    }

    /// The accent selection-row tint: accent at ~16% over bg1 (mockup x-sel).
    pub fn sel_accent(&self) -> String {
        blend_over(&self.accent, &self.bg1, 0.16)
    }

    /// A hue-tinted selection row: `alpha` is how much hue survives
    /// (mockup x-selm = magenta 0.13, x-selr = red 0.14).
    pub fn sel(&self, h: Hue, alpha: f32) -> String {
        blend_over(self.hue(h), &self.bg1, alpha)
    }

    /// Identity hue for an agent/tool name, resolved through this palette so
    /// light mode (and user hue overrides) recolor agents consistently.
    pub fn agent_hue(&self, name: &str) -> &str {
        self.hue(agent_hue_slot(name))
    }
}

/// Fill any empty extension tokens from the 12 legacy slots. Pure and
/// preset-agnostic: every derivation blends relative to the palette's own
/// surfaces (never toward absolute black), so light mode stays light.
pub fn extend_palette(p: &mut Palette) {
    // The structural scaffolding steps (ghost2/ghost3) fade toward bg0 by
    // construction, but must not *vanish* — the contrast contract holds them to
    // a visibility floor (~1.5 WCAG) on the base surfaces. A plain fade drops
    // under that floor wherever bg0 sits far from the surface the step is drawn
    // on: light paper (bg0 near-white, so a faded step reads as white-on-white)
    // and dark presets whose `panel` sits well above `bg0`. So derive the fade,
    // then nudge back toward `ghost` until it clears — which also keeps the ramp
    // descending (a larger fraction is nearer `ghost`, farther from bg0). This
    // is `theme_contrast`'s structural rule applied at the derivation seam; the
    // preset sweep gates the result. (prism sets both steps explicitly, so this
    // is a no-op there.)
    if p.ghost3.is_empty() {
        let f3 = structural_fraction(&p.ghost, &p.bg0, &p.bg1, &p.panel, 0.38);
        p.ghost3 = blend_over(&p.ghost, &p.bg0, f3);
        if p.ghost2.is_empty() {
            // Keep more of `ghost` than ghost3 (>= its fraction) so ghost2
            // out-contrasts ghost3; nudge further if that base is still under.
            let start = (0.62_f32).max(f3 + 0.15).min(1.0);
            let f2 = structural_fraction(&p.ghost, &p.bg0, &p.bg1, &p.panel, start);
            p.ghost2 = blend_over(&p.ghost, &p.bg0, f2);
        }
    } else if p.ghost2.is_empty() {
        p.ghost2 = blend_over(&p.ghost, &p.bg0, 0.62);
    }
    // The sidebar's alternate block tint. A fraction, never an absolute shade,
    // so light presets stay light (it is a step TOWARD bg0, which on paper
    // themes is the lighter direction). Half-way splits the bg0→panel gap
    // evenly, so the project boundary reads as strongly as the header band
    // above it and neither signal swallows the other; going further would put
    // `panel_alt` past the midpoint and start eroding the header. A preset
    // whose `panel` IS its `bg0` (some flat themes) derives a no-op tint —
    // correct, since there is no room for a shade there.
    if p.panel_alt.is_empty() {
        p.panel_alt = blend_over(&p.bg0, &p.panel, 0.5);
    }
    if p.shadow_bg.is_empty() {
        // 45% of bg0 — darker than every surface but never pure black.
        p.shadow_bg = blend_over("0;0;0", &p.bg0, 0.55);
    }
    if p.shadow_fg.is_empty() {
        p.shadow_fg = blend_over(&p.dim, &p.shadow_bg, 0.22);
    }
    if p.chip_fg.is_empty() {
        p.chip_fg = p.bg0.clone();
    }
    if p.activity_active.is_empty() {
        // Regular activity reads as the brightest text tone ("white").
        p.activity_active = p.text.clone();
    }
    let d = Hues::prism();
    let h = &mut p.hues;
    for (slot, def) in [
        (&mut h.teal, d.teal),
        (&mut h.magenta, d.magenta),
        (&mut h.purple, d.purple),
        (&mut h.green, d.green),
        (&mut h.amber, d.amber),
        (&mut h.red, d.red),
        (&mut h.blue, d.blue),
        (&mut h.orange, d.orange),
    ] {
        if slot.is_empty() {
            *slot = def;
        }
    }
    if p.activity_waiting.is_empty() {
        // "Blocked on the user" borrows the red status hue (resolved above).
        p.activity_waiting = p.hues.red.clone();
    }
    if p.activity_done.is_empty() {
        // "Finished, your turn" is a notch calmer than blocked-on-a-question.
        p.activity_done = p.hues.amber.clone();
    }
    let green = p.hues.green.clone();
    for (i, t) in [0.04, 0.22, 0.45, 0.68, 0.95].into_iter().enumerate() {
        if p.heat[i].is_empty() {
            p.heat[i] = blend_over(&green, &p.panel, t);
        }
    }
}

/// The smallest blend fraction `>= start` of `ghost` over `bg0` whose result
/// clears the structural visibility floor (~1.5 WCAG, with a small margin) on
/// all three base surfaces. `start` is the plain-fade fraction; nudging the
/// fraction up moves the step back toward `ghost` (away from bg0), which is the
/// direction of *more* contrast in both light and dark modes. Returns `1.0`
/// (i.e. `ghost` itself) only if even that cannot clear — impossible once
/// `ghost` meets its own on-surface floor. Pure; used only by [`extend_palette`].
fn structural_fraction(ghost: &str, bg0: &str, bg1: &str, panel: &str, start: f32) -> f32 {
    let mut f = start.clamp(0.0, 1.0);
    while f < 1.0 {
        let c = blend_over(ghost, bg0, f);
        let m = contrast_ratio(&c, bg0)
            .min(contrast_ratio(&c, bg1))
            .min(contrast_ratio(&c, panel));
        if m >= 1.6 {
            return f;
        }
        f += 0.02;
    }
    1.0
}

/// Build a palette from 12 "R;G;B" fragments, in field order. Extension
/// tokens are left empty for [`extend_palette`] to derive.
fn pal(c: [&str; 12]) -> Palette {
    Palette {
        bg0: c[0].into(),
        bg1: c[1].into(),
        panel: c[2].into(),
        panel_alt: String::new(),
        panel2: c[3].into(),
        raise: c[4].into(),
        border: c[5].into(),
        focus: c[6].into(),
        text: c[7].into(),
        dim: c[8].into(),
        faint: c[9].into(),
        ghost: c[10].into(),
        accent: c[11].into(),
        ghost2: String::new(),
        ghost3: String::new(),
        shadow_bg: String::new(),
        shadow_fg: String::new(),
        chip_fg: String::new(),
        activity_active: String::new(),
        activity_waiting: String::new(),
        activity_done: String::new(),
        hues: Hues::default(),
        heat: Default::default(),
    }
}

/// The selectable preset names, in cycle order.
pub const PRESETS: &[&str] = &[
    "prism",
    "storm",
    "light",
    "abyss",
    "ember",
    "aurora",
    "catppuccin-macchiato",
    "nord",
    "dracula",
    "gruvbox-dark",
    "tokyo-night",
    "solarized-dark",
    "solarized-light",
    "rose-pine",
    "onedark",
    "monokai-pro",
    "ayu-dark",
    "ayu-mirage",
    "everforest-dark",
    "kanagawa",
    "night-owl",
];

/// A named palette preset. `[theme.colors]` / `[theme.hues]` overrides still
/// apply on top, so every preset stays fully customizable. `None` for unknown
/// names. Legacy presets come back with empty extension tokens — callers go
/// through `Config::palette()`, which runs [`extend_palette`]; call it
/// yourself if you use this directly.
pub fn preset(name: &str) -> Option<Palette> {
    Some(match name {
        // The prism default — the max-TUI redesign palette.
        "prism" | "" => Palette::default(),
        // The storm-blue former default.
        // Contrast-retuned (THE-6): panel2/raise darkened so text stays
        // readable on a selection/hover; faint/ghost lifted to clear the
        // metadata + structural floors. The shared legacy consts feed CLI
        // output, so the retune is inline literals, not const edits.
        "storm" => pal([
            BG0,
            BG1,
            PANEL,
            "38;42;60",
            "41;46;64",
            FRAME,
            FOCUS,
            TEXT,
            DIM,
            "113;119;138",
            "105;110;125",
            TEAL,
        ]),
        // A paper-bright light mode with an ink text ramp and deep-teal accent.
        "light" => {
            let mut p = pal([
                "245;246;250",
                "236;238;245",
                "228;231;240",
                "213;218;232",
                "201;208;226",
                "148;156;180",
                "38;99;176",
                "30;34;46",
                // dim/faint/ghost darkened to real ink (THE-6): the shipped
                // values read at ~1.5–3:1 on paper; these clear the contract's
                // metadata + structural floors (ghost2/ghost3 derive from ghost).
                "81;87;105",
                "107;112;127",
                "127;130;141",
                "0;138;125",
            ]);
            // Hand-tuned darker hues — the prism set is illegible on paper.
            p.hues = Hues {
                teal: "0;122;109".into(),
                magenta: "176;61;118".into(),
                purple: "109;79;194".into(),
                green: "43;138;78".into(),
                amber: "154;106;0".into(),
                red: "194;59;59".into(),
                blue: "47;109;184".into(),
                orange: "194;94;31".into(),
            };
            p
        }
        // True-black OLED with an electric cyan focus and mint accent.
        "abyss" => pal([
            "0;0;0",
            "8;10;14",
            "13;16;22",
            "21;26;35",
            "28;34;43",
            "56;64;84",
            "0;229;255",
            "214;222;236",
            "141;151;171",
            "100;108;125",
            "95;99;112",
            "94;234;212",
        ]),
        // Warm charcoal with amber focus and coral accent — firelight.
        "ember" => pal([
            "24;20;18",
            "30;25;22",
            "38;31;27",
            "50;40;34",
            "55;43;36",
            "106;88;75",
            "255;176;102",
            "240;230;220",
            "181;166;151",
            "131;116;103",
            "120;110;102",
            "255;122;89",
        ]),
        // Deep violet night with lavender focus and mint accent — aurora.
        "aurora" => pal([
            "16;14;26",
            "21;18;34",
            "28;24;44",
            "38;33;58",
            "47;41;69",
            "86;76;120",
            "168;130;255",
            "228;226;244",
            "163;159;187",
            "119;115;144",
            "108;105;129",
            "94;245;190",
        ]),
        "catppuccin-macchiato" => pal([
            "36;39;58",
            "48;52;70",
            "54;58;79",
            "70;73;94",
            "73;78;102",
            "128;135;162",
            "138;173;244",
            "202;211;245",
            "184;192;224",
            "165;173;203",
            "147;154;183",
            "245;189;230",
        ]),
        "nord" => {
            let mut p = pal([
                "46;52;64",
                "59;66;82",
                "67;76;94",
                "68;78;95",
                "76;100;130",
                "129;161;193",
                "136;192;208",
                "216;222;233",
                "229;233;240",
                "236;239;244",
                "150;155;167",
                "163;190;140",
            ]);
            // The shared prism red reads at ~2.6:1 on nord's lighter panel;
            // lift it just enough to clear 3:1 while staying nord-red.
            p.hues.red = "240;117;117".into();
            p
        }
        "dracula" => {
            let mut p = pal([
                "40;42;54",
                "68;71;90",
                "80;83;102",
                "73;82;116",
                "73;105;120",
                "80;250;123",
                "255;121;198",
                "248;248;242",
                "226;226;220",
                "198;198;192",
                "155;165;197",
                "189;147;249",
            ]);
            // panel2/raise were near-white accent tints (raise a bright cyan) —
            // any text on them fell to ~1.3:1; darkened to real selection
            // surfaces. Red lifted off the panel (~2.6:1) to clear 3:1.
            p.hues.red = "243;133;133".into();
            p
        }
        "gruvbox-dark" => pal([
            "40;40;40",
            "50;48;47",
            "60;56;54",
            "80;73;69",
            "90;80;74",
            "124;111;100",
            "215;153;33",
            "235;219;178",
            "213;196;161",
            "189;174;147",
            "168;153;132",
            "152;151;26",
        ]),
        "tokyo-night" => pal([
            "26;27;38",
            "36;40;59",
            "41;46;66",
            "59;66;97",
            "64;69;80",
            "121;130;142",
            "122;162;247",
            "192;202;245",
            "169;177;214",
            "154;165;206",
            "111;119;155",
            "158;206;106",
        ]),
        // panel2/raise darkened to a recessed selection (the shipped tints sat
        // above `text`'s reach, ~2.6–3.8:1); dim/ghost lifted for the copy and
        // metadata floors.
        "solarized-dark" => pal([
            "0;43;54",
            "7;54;66",
            "11;68;82",
            "12;69;82",
            "12;69;82",
            "50;154;174",
            "38;139;210",
            "180;190;190",
            "159;172;172",
            "160;175;175",
            "124;142;147",
            "133;153;0",
        ]),

        "solarized-light" => {
            let mut p = pal([
                "253;246;227",
                "238;232;213",
                "222;216;198",
                "202;197;181",
                "181;177;162",
                "160;156;143",
                "38;139;210",
                "40;50;60",
                // dim/ghost darkened for the copy + metadata floors on paper.
                "58;67;77",
                "80;90;100",
                "110;122;122",
                "85;110;0",
            ]);
            p.hues = Hues {
                teal: "0;122;109".into(),
                magenta: "176;61;118".into(),
                purple: "109;79;194".into(),
                // green/amber/orange deepened to clear 3:1 as status text on the
                // darker selection row (panel2).
                green: "37;122;69".into(),
                amber: "142;98;0".into(),
                red: "194;59;59".into(),
                blue: "47;109;184".into(),
                orange: "172;83;28".into(),
            };
            p
        }
        "rose-pine" => pal([
            "25;23;36",
            "31;29;46",
            "38;35;58",
            "50;46;76",
            "64;61;82",
            "82;79;103",
            "156;207;216",
            "224;222;244",
            "195;193;213",
            "166;164;182",
            "116;112;139",
            "235;188;186",
        ]),
        "onedark" => pal([
            "40;44;52",
            "53;59;69",
            "62;68;81",
            "64;71;82",
            "67;71;80",
            "92;99;112",
            "97;175;239",
            "186;193;202",
            "180;185;200",
            "143;147;157",
            "138;143;151",
            "152;195;121",
        ]),
        "monokai-pro" => pal([
            "45;42;46",
            "58;55;59",
            "67;64;68",
            "76;73;77",
            "99;95;100",
            "114;112;114",
            "120;220;232",
            "252;252;250",
            "220;220;218",
            "188;188;186",
            "145;143;145",
            "169;220;118",
        ]),
        "ayu-dark" => pal([
            "10;14;20",
            "15;20;25",
            "20;25;30",
            "30;35;40",
            "44;49;54",
            "60;65;70",
            "89;194;255",
            "179;177;173",
            "154;152;148",
            "129;127;123",
            "92;103;115",
            "170;217;76",
        ]),
        "ayu-mirage" => pal([
            "31;36;48",
            "36;41;54",
            "41;46;60",
            "51;56;72",
            "63;68;83",
            "80;85;104",
            "115;208;255",
            "204;202;194",
            "179;177;169",
            "154;152;144",
            "118;122;145",
            "186;230;126",
        ]),
        "everforest-dark" => pal([
            "43;51;57",
            "50;58;65",
            "58;66;73",
            "58;67;75",
            "58;67;74",
            "122;132;120",
            "127;187;179",
            "211;198;170",
            "186;173;145",
            "161;148;120",
            "133;146;137",
            "167;192;128",
        ]),
        "kanagawa" => pal([
            "31;31;40",
            "38;38;48",
            "45;45;55",
            "55;55;65",
            "65;65;75",
            "84;84;109",
            "126;156;216",
            "220;215;186",
            "195;190;161",
            "170;165;136",
            "120;119;111",
            "152;187;108",
        ]),
        "night-owl" => pal([
            "1;22;39",
            "8;30;48",
            "15;38;57",
            "27;52;73",
            "42;70;93",
            "59;88;112",
            "130;170;255",
            "214;222;235",
            "189;197;210",
            "164;172;185",
            "99;119;119",
            "173;219;103",
        ]),
        _ => return None,
    })
}

/// Foreground escape for an "R;G;B" triple.
pub fn fg(rgb: &str) -> String {
    format!("\u{1b}[38;2;{rgb}m")
}

/// Background escape for an "R;G;B" triple.
pub fn bg(rgb: &str) -> String {
    format!("\u{1b}[48;2;{rgb}m")
}

pub fn bold() -> &'static str {
    "\u{1b}[1m"
}

/// Lerp a hue toward an arbitrary base color: `t` is how much of the hue
/// survives (0.0 = pure base, 1.0 = pure hue). Use this for alpha-style tints
/// on tinted surfaces (e.g. a focus pill on the panel background), where
/// blending toward BG0 would punch a dark hole in the surface.
pub fn blend_over(hue: &str, base: &str, t: f32) -> String {
    let p = |s: &str| -> [f32; 3] {
        let mut it = s.split(';').map(|n| n.parse::<f32>().unwrap_or(0.0));
        [
            it.next().unwrap_or(0.0),
            it.next().unwrap_or(0.0),
            it.next().unwrap_or(0.0),
        ]
    };
    let (h, b) = (p(hue), p(base));
    let c = |i: usize| (b[i] + (h[i] - b[i]) * t).round() as u8;
    format!("{};{};{}", c(0), c(1), c(2))
}

/// Lerp a hue toward BG0: `t` is how much of the hue survives (0.0 = pure
/// BG0, 1.0 = pure hue). `blend(hue, 0.16)` approximates the mockup's
/// 16%-alpha pill/selection tints on the storm-blue base.
pub fn blend(hue: &str, t: f32) -> String {
    blend_over(hue, BG0, t)
}

/// WCAG 2.x relative luminance of an "R;G;B" fragment (0.0 = black, 1.0 =
/// white). The perceptual basis for [`contrast_ratio`]; prefer that over the
/// crude channel-sum heuristics when judging legibility.
pub fn relative_luminance(rgb: &str) -> f32 {
    let chan = |c: f32| {
        let c = c / 255.0;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let mut it = rgb
        .split(';')
        .map(|n| n.trim().parse::<f32>().unwrap_or(0.0));
    let r = chan(it.next().unwrap_or(0.0));
    let g = chan(it.next().unwrap_or(0.0));
    let b = chan(it.next().unwrap_or(0.0));
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// WCAG contrast ratio between two "R;G;B" fragments, `1.0` (identical) ..
/// `21.0` (black on white). Order-independent. AA wants ≥ 4.5 for body text,
/// ≥ 3.0 for large/secondary text and UI affordances.
pub fn contrast_ratio(a: &str, b: &str) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// The semantic-hue slot for an agent/tool name. Known names get their
/// signature hue; unknown ones get a stable hash-picked hue so a custom agent
/// always looks the same.
pub fn agent_hue_slot(name: &str) -> Hue {
    match name.to_ascii_lowercase().as_str() {
        "claude" => Hue::Magenta,
        "codex" => Hue::Green,
        "aider" => Hue::Amber,
        "gemini" => Hue::Purple,
        "shell" | "__shell__" => Hue::Teal,
        "lazygit" => Hue::Green,
        "yazi" => Hue::Purple,
        "editor" => Hue::Blue,
        "diff" => Hue::Amber,
        other => {
            const HUES: [Hue; 6] = [
                Hue::Magenta,
                Hue::Green,
                Hue::Amber,
                Hue::Purple,
                Hue::Blue,
                Hue::Orange,
            ];
            HUES[(fnv1a(other) % HUES.len() as u64) as usize]
        }
    }
}

/// Identity hue for an agent/tool name as a static legacy fragment — used by
/// CLI output, which has no live palette. Chrome should prefer
/// [`Palette::agent_hue`].
pub fn agent_hue(name: &str) -> &'static str {
    match agent_hue_slot(name) {
        Hue::Magenta => CORAL,
        Hue::Green => GREEN,
        Hue::Amber => AMBER,
        Hue::Purple => PURPLE,
        Hue::Teal => TEAL,
        Hue::Blue => BLUE,
        Hue::Red => RED,
        Hue::Orange => AMBER,
    }
}

/// Rendered style for the agent identity marker. Resolved from the
/// `[theme] agent_glyphs` config folded with the terminal's detected glyph
/// level (see `thegn_core::theme::resolve_agent_glyph_style`, which stays in
/// core because it reads the config enum); the render site passes it to
/// [`agent_glyph`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentGlyphStyle {
    /// Compact Unicode marks (`⊞ ↟ ✎ ±`). Legible only where the font actually
    /// carries the symbol — Nerd-Font / rich emulators.
    Symbol,
    /// Universal 1–2 letter marks (`Y Lg Ed D`, …) that render in any font on
    /// any terminal. The safe default.
    Letter,
}

/// Identity glyph for an agent/tool name (1–2 cells) in the requested `style`.
/// A handful of tools carry a compact symbol mark under [`AgentGlyphStyle::Symbol`];
/// every mark has a universal letter form under [`AgentGlyphStyle::Letter`] so it
/// never degrades to a missing-glyph box. Unknown names fall back to their first
/// letter, uppercased; a name whose first char is a control char or is not
/// exactly one cell wide falls back to the empty-name glyph.
pub fn agent_glyph(name: &str, style: AgentGlyphStyle) -> String {
    let symbol = matches!(style, AgentGlyphStyle::Symbol);
    let fallback = || String::from(if symbol { "•" } else { "?" });
    match name.to_ascii_lowercase().as_str() {
        "claude" => "C".into(),
        "codex" => "Cx".into(),
        "aider" => "Ai".into(),
        "gemini" => "G".into(),
        "shell" | "__shell__" => "$".into(),
        "lazygit" => (if symbol { "↟" } else { "Lg" }).into(),
        "yazi" => (if symbol { "⊞" } else { "Y" }).into(),
        "editor" => (if symbol { "✎" } else { "Ed" }).into(),
        "diff" => (if symbol { "±" } else { "D" }).into(),
        other => other
            .chars()
            .next()
            .filter(|c| {
                !c.is_control()
                    && !crate::terminal_text::is_format(*c)
                    && unicode_width::UnicodeWidthChar::width(*c) == Some(1)
            })
            .map(|c| c.to_ascii_uppercase().to_string())
            .unwrap_or_else(fallback),
    }
}

/// A filled identity chip: the glyph in BG0 on the agent's hue.
pub fn glyph_square(glyph: &str, hue: &str) -> String {
    format!("{}{} {glyph} {RESET}", bg(hue), fg(BG0))
}

/// A kbd-hint strip: keys in `accent` on PANEL, labels DIM, "·" GHOST between
/// pairs — e.g. `kbd(&[("d","full diff"),("c","PR")], TEAL)`.
pub fn kbd(pairs: &[(&str, &str)], accent: &str) -> String {
    let mut out = String::new();
    for (i, (key, label)) in pairs.iter().enumerate() {
        if i > 0 {
            write!(out, " {}·{RESET} ", fg(GHOST)).expect("writing to String cannot fail");
        }
        write!(
            out,
            "{}{} {key} {RESET} {}{label}{RESET}",
            bg(PANEL),
            fg(accent),
            fg(DIM)
        )
        .expect("writing to String cannot fail");
    }
    out
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_slots_match_the_host_lookup_field_for_field() {
        let mut palette = Palette::default();
        let expected = [
            (PaletteSlot::Bg0, "slot-00"),
            (PaletteSlot::Bg1, "slot-01"),
            (PaletteSlot::Panel, "slot-02"),
            (PaletteSlot::PanelAlt, "slot-03"),
            (PaletteSlot::Panel2, "slot-04"),
            (PaletteSlot::Raise, "slot-05"),
            (PaletteSlot::Border, "slot-06"),
            (PaletteSlot::Focus, "slot-07"),
            (PaletteSlot::Text, "slot-08"),
            (PaletteSlot::Dim, "slot-09"),
            (PaletteSlot::Faint, "slot-10"),
            (PaletteSlot::Ghost, "slot-11"),
            (PaletteSlot::Ghost2, "slot-12"),
            (PaletteSlot::Ghost3, "slot-13"),
            (PaletteSlot::ShadowBg, "slot-14"),
            (PaletteSlot::ShadowFg, "slot-15"),
            (PaletteSlot::ChipFg, "slot-16"),
            (PaletteSlot::Accent, "slot-17"),
            (PaletteSlot::ActivityActive, "slot-18"),
            (PaletteSlot::ActivityWaiting, "slot-19"),
            (PaletteSlot::ActivityDone, "slot-20"),
        ];
        palette.bg0 = "slot-00".into();
        palette.bg1 = "slot-01".into();
        palette.panel = "slot-02".into();
        palette.panel_alt = "slot-03".into();
        palette.panel2 = "slot-04".into();
        palette.raise = "slot-05".into();
        palette.border = "slot-06".into();
        palette.focus = "slot-07".into();
        palette.text = "slot-08".into();
        palette.dim = "slot-09".into();
        palette.faint = "slot-10".into();
        palette.ghost = "slot-11".into();
        palette.ghost2 = "slot-12".into();
        palette.ghost3 = "slot-13".into();
        palette.shadow_bg = "slot-14".into();
        palette.shadow_fg = "slot-15".into();
        palette.chip_fg = "slot-16".into();
        palette.accent = "slot-17".into();
        palette.activity_active = "slot-18".into();
        palette.activity_waiting = "slot-19".into();
        palette.activity_done = "slot-20".into();

        assert_eq!(PaletteSlot::ALL.len(), expected.len());
        for (slot, value) in expected {
            assert_eq!(palette.slot(slot), value, "{slot:?}");
        }
    }

    fn lum(s: &str) -> u32 {
        s.split(';').map(|n| n.parse::<u32>().unwrap()).sum::<u32>()
    }

    #[test]
    fn shared_style_tokens_have_unique_labels_and_resolve_selected_palette() {
        let palette = Palette {
            accent: "1;2;3".into(),
            hues: Hues {
                orange: "4;5;6".into(),
                ..Hues::prism()
            },
            ..Palette::default()
        };

        let labels: std::collections::HashSet<_> = StyleName::ALL.map(StyleName::label).into();
        assert_eq!(labels.len(), StyleName::ALL.len());
        assert_eq!(palette.style_token(StyleName::Accent), "1;2;3");
        assert_eq!(palette.style_token(StyleName::Orange), "4;5;6");
        assert_eq!(palette.style_token(StyleName::Ghost2), P_GHOST2);
        assert_eq!(
            palette.resolve_style_token(StyleName::Accent, crate::termcaps::ColorDepth::Truecolor),
            Some((1, 2, 3))
        );
        assert_eq!(
            palette.resolve_style_token(StyleName::Orange, crate::termcaps::ColorDepth::Ansi16),
            Some((4, 5, 6))
        );
        assert_eq!(
            palette.resolve_style_token(StyleName::Accent, crate::termcaps::ColorDepth::None),
            Some((1, 2, 3))
        );
        assert_eq!(
            palette.resolve_style_token(StyleName::Accent, crate::termcaps::ColorDepth::Ansi16),
            Some((1, 2, 3)),
            "semantic slots stay in sRGB until frontend painting"
        );
    }

    #[test]
    fn ramp_resolution_selects_ansi16_bands_and_keeps_truecolor_steps() {
        let palette = Palette::default();
        for (level, band) in [
            (0, Band::Normal),
            (4, Band::Normal),
            (5, Band::Warn),
            (6, Band::Warn),
            (7, Band::Crit),
            (255, Band::Crit),
        ] {
            assert_eq!(
                palette.resolve_ramp_level(
                    RampId::Util,
                    level,
                    crate::termcaps::ColorDepth::Ansi16
                ),
                parse_rgb_fragment(palette.band(RampId::Util, band)),
                "ANSI16 level {level}"
            );
        }
        for level in 0..=7 {
            assert_eq!(
                palette.resolve_ramp_level(
                    RampId::Util,
                    level,
                    crate::termcaps::ColorDepth::Truecolor
                ),
                parse_rgb_fragment(&palette.ramp_level(RampId::Util, level)),
                "truecolor level {level}"
            );
        }
        assert_eq!(
            palette.resolve_ramp_level(RampId::Util, 255, crate::termcaps::ColorDepth::Ansi256),
            parse_rgb_fragment(&palette.ramp_level(RampId::Util, 7)),
            "ANSI256 retains the full ramp, clamped to its last level"
        );
    }

    #[test]
    fn presets_resolve_and_cycle_names_are_complete() {
        for name in PRESETS {
            let mut p = preset(name).expect(name);
            extend_palette(&mut p);
            // Every fragment parses as R;G;B.
            for frag in [&p.bg0, &p.text, &p.accent, &p.focus] {
                assert_eq!(frag.split(';').count(), 3, "{name}: {frag}");
            }
        }
        assert_eq!(preset(""), Some(Palette::default()));
        assert_eq!(preset("prism"), Some(Palette::default()));
        assert!(preset("nope").is_none());
        // Light mode really is light (bg brighter than text).
        let l = preset("light").unwrap();
        assert!(lum(&l.bg0) > lum(&l.text));
    }

    /// The sidebar alternates project blocks between `panel` and `panel_alt`
    /// while workspace headers keep the `bg0` band, so the two signals only
    /// compose if `panel_alt` lands BETWEEN the two and stays nearer `panel`.
    /// If it ever drifted past the midpoint the header would stop being the
    /// darkest row on alt-tinted blocks and the boundary would read backwards.
    #[test]
    fn panel_alt_sits_between_bg0_and_panel_on_every_preset() {
        let chans =
            |s: &str| -> Vec<i32> { s.split(';').map(|n| n.parse::<i32>().unwrap()).collect() };
        for name in PRESETS {
            let mut p = preset(name).expect(name);
            extend_palette(&mut p);
            assert_eq!(
                p.panel_alt.split(';').count(),
                3,
                "{name}: panel_alt must be derived, got {:?}",
                p.panel_alt
            );
            let (bg0, panel, alt) = (chans(&p.bg0), chans(&p.panel), chans(&p.panel_alt));
            for c in 0..3 {
                let (lo, hi) = (bg0[c].min(panel[c]), bg0[c].max(panel[c]));
                assert!(
                    (lo..=hi).contains(&alt[c]),
                    "{name}: panel_alt channel {c} ({}) escaped [{lo}, {hi}]",
                    alt[c]
                );
            }
            // Never meaningfully past the midpoint: the header band keeps at
            // least as much of the bg0→panel gap as the block boundary takes,
            // so a header still reads as the block start on an alt-tinted
            // block. Summed over the channels with a 3-unit tolerance — a
            // midpoint blend rounds each of the three channels by up to half a
            // unit, which is drift in the arithmetic, not in the design.
            let dist = |a: &[i32], b: &[i32]| -> i32 { (0..3).map(|c| (a[c] - b[c]).abs()).sum() };
            assert!(
                dist(&alt, &panel) <= dist(&alt, &bg0) + 3,
                "{name}: panel_alt drifted past the midpoint (bg0 {:?}, panel {:?}, alt {:?})",
                bg0,
                panel,
                alt
            );
        }
    }

    #[test]
    fn presets_list_has_at_least_twenty_high_quality_themes() {
        assert!(
            PRESETS.len() >= 20,
            "Must have at least 20 themes, found {}",
            PRESETS.len()
        );
        for name in PRESETS {
            assert!(preset(name).is_some(), "Theme {} must resolve", name);
        }
    }

    #[test]
    fn prism_default_is_fully_specified() {
        let p = Palette::default();
        for frag in [
            &p.ghost2,
            &p.ghost3,
            &p.shadow_bg,
            &p.shadow_fg,
            &p.chip_fg,
            &p.hues.teal,
            &p.hues.magenta,
            &p.hues.purple,
            &p.hues.green,
            &p.hues.amber,
            &p.hues.red,
            &p.hues.blue,
            &p.hues.orange,
        ] {
            assert_eq!(frag.split(';').count(), 3, "{frag}");
        }
        for h in &p.heat {
            assert_eq!(h.split(';').count(), 3);
        }
        // The default accent and focus are the prism teal.
        assert_eq!(p.accent, HUE_TEAL);
        assert_eq!(p.focus, HUE_TEAL);
        // Extension is a no-op on a fully specified palette.
        let mut q = p.clone();
        extend_palette(&mut q);
        assert_eq!(p, q);
    }

    #[test]
    fn extend_derives_every_legacy_preset() {
        for name in &["storm", "light", "abyss", "ember", "aurora"] {
            let mut p = preset(name).unwrap();
            extend_palette(&mut p);
            // fg ramp keeps descending contrast order relative to bg0.
            let bg = lum(&p.bg0);
            let dist = |s: &str| lum(s).abs_diff(bg);
            assert!(
                dist(&p.ghost) >= dist(&p.ghost2) && dist(&p.ghost2) >= dist(&p.ghost3),
                "{name}: ghost ramp must fade toward bg0"
            );
            // Shadow is darker than bg0 (an absolute floor, both modes).
            assert!(lum(&p.shadow_bg) < lum(&p.bg0).max(1), "{name}: shadow");
            assert_eq!(p.chip_fg, p.bg0, "{name}: chip fg");
            // Hues and heat fully populated.
            for h in Hue::ALL {
                assert_eq!(p.hue(h).split(';').count(), 3, "{name}: {h:?}");
            }
            for h in &p.heat {
                assert_eq!(h.split(';').count(), 3, "{name}: heat");
            }
            // Heat ramps monotonically away from the panel surface.
            let panel = lum(&p.panel);
            let dists: Vec<u32> = p.heat.iter().map(|h| lum(h).abs_diff(panel)).collect();
            for w in dists.windows(2) {
                assert!(w[0] <= w[1], "{name}: heat ramp {dists:?}");
            }
        }
    }

    /// Contract: `text`, `dim`, and `faint` are the tiers the chrome may use for
    /// readable text. Every one of them must clear a comfortable contrast margin
    /// against every background surface it can be drawn on — this is the
    /// machine-checkable "is everything readable?" guard. (`ghost`/`ghost2`/
    /// `ghost3` are the structural floor — borders, rules, fills, glyph
    /// scaffolding — and are intentionally exempt; chrome must not render text
    /// the user needs to read below the `faint` tier.)
    /// The shipped default (prism) is held to a strict WCAG bar: `text`/`dim`
    /// are body/secondary copy (AA 4.5+, and `text` to AAA 7), `faint` is the
    /// muted label tier (path prefixes, hints) that must still clear AA-large
    /// (3.0) on every surface it lands on. The `ghost*` ramp is the structural
    /// floor (rules, fills, glyph scaffolding) — chrome must not render text the
    /// user needs to read below `faint`. This is the guard that the directory
    /// prefix (once `ghost2`, ~2.1:1 on the panel) regressed.
    #[test]
    fn readable_text_tiers_clear_contrast_on_every_surface() {
        let p = Palette::default();
        let surfaces = [
            ("bg0", &p.bg0),
            ("bg1", &p.bg1),
            ("panel", &p.panel),
            ("panel2", &p.panel2),
            ("raise", &p.raise),
        ];
        // (tier, color, min WCAG ratio)
        let tiers = [
            ("text", &p.text, 7.0_f32),
            ("dim", &p.dim, 4.5),
            ("faint", &p.faint, 3.0),
        ];
        for (sname, surf) in surfaces {
            for (fname, fg, min) in tiers {
                let r = contrast_ratio(fg, surf);
                assert!(
                    r >= min,
                    "prism `{fname}` on `{sname}` = {r:.2}:1 (want ≥ {min})"
                );
            }
        }
    }

    /// The `ghost` floor is the faintest tier chrome still renders text in
    /// (recessive metadata: timestamps, counts, empty states, key hints, path
    /// prefixes). It is *below* `faint`, but must still clear WCAG large-text
    /// (3.0) on the standard backgrounds it lands on — `panel2`/`raise` are
    /// selection/hover tints where that text rises to a brighter tier. This is
    /// the guard for the palette-wide lift of the prism floor.
    #[test]
    fn ghost_tier_stays_legible_on_standard_surfaces() {
        let p = Palette::default();
        let surfaces = [("bg0", &p.bg0), ("bg1", &p.bg1), ("panel", &p.panel)];
        let floor = [
            ("ghost", &p.ghost),
            ("ghost2", &p.ghost2),
            ("ghost3", &p.ghost3),
        ];
        for (sname, surf) in surfaces {
            for (fname, fg) in floor {
                let r = contrast_ratio(fg, surf);
                assert!(
                    r >= 3.0,
                    "prism `{fname}` on `{sname}` = {r:.2}:1 (want ≥ 3.0)"
                );
            }
        }
        // And the floor stays strictly below `faint`, descending.
        let order = [&p.faint, &p.ghost, &p.ghost2, &p.ghost3];
        for w in order.windows(2) {
            assert!(
                relative_luminance(w[0]) > relative_luminance(w[1]),
                "fg ramp must descend through the ghost floor"
            );
        }
    }

    // The loose all-preset floors (`every_preset_keeps_copy_legible`) and the
    // filled-chip check (`filled_chip_text_is_legible_on_every_hue`) are
    // subsumed by the exhaustive contrast contract:
    // `theme_contrast::tests::every_builtin_theme_meets_contrast_for_core_pairs`
    // sweeps every preset × the full rule table (readable tiers on all five
    // surfaces, the ghost/structural floors, chip text, hues-as-text,
    // affordances, and the selection tint) — one source of floors.

    /// The default foreground ramp must descend monotonically in contrast
    /// (text brightest → ghost3 dimmest). The legacy-preset version of this
    /// (`extend_derives_every_legacy_preset`) only covers ghost..ghost3 after
    /// derivation; prism sets every step explicitly, so guard the full ramp.
    #[test]
    fn default_fg_ramp_descends_in_contrast() {
        let p = Palette::default();
        let bg = lum(&p.bg0);
        let dist = |s: &str| lum(s).abs_diff(bg);
        let ramp = [
            ("text", &p.text),
            ("dim", &p.dim),
            ("faint", &p.faint),
            ("ghost", &p.ghost),
            ("ghost2", &p.ghost2),
            ("ghost3", &p.ghost3),
        ];
        for pair in ramp.windows(2) {
            let (hi_name, hi) = pair[0];
            let (lo_name, lo) = pair[1];
            assert!(
                dist(hi) > dist(lo),
                "fg ramp must descend: `{hi_name}` ({}) should out-contrast `{lo_name}` ({})",
                dist(hi),
                dist(lo)
            );
        }
    }

    // `light_preset_hues_are_paper_legible` (a channel-sum brightness heuristic)
    // is subsumed by the contract's `hue-as-text` rule (WCAG >= 3:1 on
    // bg0/bg1/panel/panel2), swept over every light preset.

    #[test]
    fn selection_tints() {
        let p = Palette::default();
        // sel_accent is accent@16% over bg1 — between the two, nearer bg1.
        assert_eq!(p.sel_accent(), blend_over(&p.accent, &p.bg1, 0.16));
        assert_eq!(p.sel(Hue::Red, 1.0), p.hues.red);
        assert_eq!(p.sel(Hue::Red, 0.0), p.bg1);
    }

    #[test]
    fn hue_lookup_is_exhaustive_and_heat_clamps() {
        let p = Palette::default();
        assert_eq!(p.hue(Hue::Teal), HUE_TEAL);
        assert_eq!(p.hue(Hue::Magenta), HUE_MAGENTA);
        assert_eq!(p.hue(Hue::Purple), HUE_PURPLE);
        assert_eq!(p.hue(Hue::Green), HUE_GREEN);
        assert_eq!(p.hue(Hue::Amber), HUE_AMBER);
        assert_eq!(p.hue(Hue::Red), HUE_RED);
        assert_eq!(p.hue(Hue::Blue), HUE_BLUE);
        assert_eq!(p.hue(Hue::Orange), HUE_ORANGE);
        assert_eq!(p.heat(0), P_HEAT[0]);
        assert_eq!(p.heat(4), P_HEAT[4]);
        assert_eq!(p.heat(99), P_HEAT[4]);
    }

    #[test]
    fn wcag_contrast_anchors() {
        // Black on white is the WCAG maximum (21:1); identical colors are 1:1.
        assert!((contrast_ratio("0;0;0", "255;255;255") - 21.0).abs() < 0.01);
        assert!((contrast_ratio("128;128;128", "128;128;128") - 1.0).abs() < 0.001);
        // Order-independent.
        assert_eq!(
            contrast_ratio(P_TEXT, P_PANEL),
            contrast_ratio(P_PANEL, P_TEXT)
        );
        // Luminance is monotonic and bounded.
        assert!(relative_luminance("0;0;0") < relative_luminance("128;128;128"));
        assert!(relative_luminance("255;255;255") <= 1.0 + 1e-6);
        // The original bug: near-black chip text on the dark `raise` surface is
        // well under AA; on the teal accent it is comfortably legible.
        assert!(contrast_ratio(P_BG0, P_RAISE) < 3.0);
        assert!(contrast_ratio(P_BG0, HUE_TEAL) > 4.5);
    }

    #[test]
    fn blend_endpoints() {
        assert_eq!(blend(GREEN, 0.0), BG0);
        assert_eq!(blend(GREEN, 1.0), GREEN);
    }

    #[test]
    fn blend_is_tinted_toward_bg() {
        // 16% green tint stays dark but greener than BG0.
        let t = blend(GREEN, 0.16);
        let g: Vec<u8> = t.split(';').map(|n| n.parse().unwrap()).collect();
        assert!(g[1] > 22 && g[1] < 121); // between BG0.g and GREEN.g
    }

    #[test]
    fn blend_over_endpoints_and_midpoint() {
        assert_eq!(blend_over(GREEN, PANEL, 0.0), PANEL);
        assert_eq!(blend_over(GREEN, PANEL, 1.0), GREEN);
        // Midpoint is the per-channel average (rounded).
        assert_eq!(blend_over("100;200;0", "0;100;200", 0.5), "50;150;100");
    }

    #[test]
    fn blend_delegates_to_blend_over_bg0() {
        for t in [0.0, 0.16, 0.5, 1.0] {
            assert_eq!(blend(AMBER, t), blend_over(AMBER, BG0, t));
        }
    }

    #[test]
    fn blend_over_tolerates_malformed_fragments() {
        // Unparseable channels degrade to 0 instead of panicking.
        assert_eq!(blend_over("not;a;color", "0;0;0", 1.0), "0;0;0");
        assert_eq!(blend_over("10;20", "0;0;0", 1.0), "10;20;0");
    }

    #[test]
    fn agent_hue_known_and_stable() {
        assert_eq!(agent_hue("claude"), CORAL);
        assert_eq!(agent_hue("Claude"), CORAL);
        assert_eq!(agent_hue("shell"), TEAL);
        assert_eq!(agent_hue("__shell__"), TEAL);
        // Unknown names: stable across calls and inside the legacy set.
        let h = agent_hue("my-custom-agent");
        assert_eq!(h, agent_hue("my-custom-agent"));
        assert!([CORAL, GREEN, AMBER, PURPLE, BLUE, MAGENTA, TEAL].contains(&h));
    }

    #[test]
    fn palette_agent_hue_follows_the_live_hues() {
        let p = Palette::default();
        assert_eq!(p.agent_hue("claude"), HUE_MAGENTA);
        assert_eq!(p.agent_hue("shell"), HUE_TEAL);
        let mut l = preset("light").unwrap();
        extend_palette(&mut l);
        assert_eq!(l.agent_hue("claude"), "176;61;118");
        // Unknown names stay stable and inside the identity set.
        let slot = agent_hue_slot("my-custom-agent");
        assert_eq!(slot, agent_hue_slot("my-custom-agent"));
        assert!(
            [
                Hue::Magenta,
                Hue::Green,
                Hue::Amber,
                Hue::Purple,
                Hue::Blue,
                Hue::Orange,
            ]
            .contains(&slot)
        );
    }

    #[test]
    fn agent_glyph_known_and_fallback() {
        use AgentGlyphStyle::Letter;
        assert_eq!(agent_glyph("claude", Letter), "C");
        assert_eq!(agent_glyph("codex", Letter), "Cx");
        assert_eq!(agent_glyph("shell", Letter), "$");
        assert_eq!(agent_glyph("goose", Letter), "G");
    }

    #[test]
    fn agent_glyph_letter_style_is_pure_ascii() {
        // The whole point of the letter style: nothing that can tofu. Every
        // symbol-bearing tool degrades to a universal letter mark.
        use AgentGlyphStyle::Letter;
        for name in ["lazygit", "yazi", "editor", "diff", "claude", "unknown", ""] {
            let g = agent_glyph(name, Letter);
            assert!(g.is_ascii(), "{name} letter glyph not ASCII: {g:?}");
            assert!(!g.is_empty(), "{name} letter glyph empty");
        }
        assert_eq!(agent_glyph("yazi", Letter), "Y");
        assert_eq!(agent_glyph("lazygit", Letter), "Lg");
        assert_eq!(agent_glyph("editor", Letter), "Ed");
        assert_eq!(agent_glyph("diff", Letter), "D");
        assert_eq!(agent_glyph("", Letter), "?");
    }

    #[test]
    fn agent_glyph_symbol_style_keeps_marks() {
        use AgentGlyphStyle::Symbol;
        assert_eq!(agent_glyph("yazi", Symbol), "⊞");
        assert_eq!(agent_glyph("lazygit", Symbol), "↟");
        assert_eq!(agent_glyph("editor", Symbol), "✎");
        assert_eq!(agent_glyph("diff", Symbol), "±");
        assert_eq!(agent_glyph("", Symbol), "•");
        // Named letter-only tools are identical in both styles.
        assert_eq!(agent_glyph("claude", Symbol), "C");
    }

    #[test]
    fn escape_helpers() {
        assert_eq!(fg("1;2;3"), "\u{1b}[38;2;1;2;3m");
        assert_eq!(bg("1;2;3"), "\u{1b}[48;2;1;2;3m");
        assert_eq!(bold(), "\u{1b}[1m");
    }

    #[test]
    fn every_agent_hue_and_glyph_arm() {
        for (name, hue, glyph) in [
            ("claude", CORAL, "C"),
            ("codex", GREEN, "Cx"),
            ("aider", AMBER, "Ai"),
            ("gemini", PURPLE, "G"),
            ("lazygit", GREEN, "↟"),
            ("yazi", PURPLE, "⊞"),
            ("editor", BLUE, "✎"),
            ("diff", AMBER, "±"),
        ] {
            assert_eq!(agent_hue(name), hue, "{name} hue");
            assert_eq!(
                agent_glyph(name, AgentGlyphStyle::Symbol),
                glyph,
                "{name} glyph"
            );
        }
        // empty fallback glyph
        assert_eq!(agent_glyph("", AgentGlyphStyle::Symbol), "•");
    }

    #[test]
    fn glyph_square_and_kbd_render() {
        let sq = glyph_square("C", CORAL);
        assert!(sq.contains("C") && sq.contains(RESET));
        let strip = kbd(&[("d", "diff"), ("c", "PR")], TEAL);
        // both labels + the "·" separator between pairs.
        assert!(strip.contains("diff") && strip.contains("PR") && strip.contains('·'));
    }

    /// `PRESETS` and `preset()` are the two halves of one table: every listed
    /// name resolves (the test above), and — scanned from this file's source —
    /// every `"name" =>` arm in `preset()` is listed, so a preset can't be
    /// reachable by `[theme] preset` yet invisible to `thegn theme list`.
    #[test]
    fn every_preset_arm_is_listed() {
        let src = include_str!("theme.rs");
        let start = src.find("pub fn preset(name: &str)").unwrap();
        let end = src[start..].find("\n}\n").unwrap() + start;
        let arms: Vec<&str> = src[start..end]
            .lines()
            .filter_map(|l| {
                let l = l.trim();
                if !l.starts_with('"') || !l.contains("=>") {
                    return None;
                }
                // `"a" | "b" => …` — take every quoted name on the line.
                Some(l.split("=>").next().unwrap())
            })
            .flat_map(|lhs| {
                lhs.split('|')
                    .map(|n| n.trim().trim_matches('"'))
                    .filter(|n| !n.is_empty())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert!(arms.len() >= 20, "arm scan broke: {arms:?}");
        let unlisted: Vec<&str> = arms
            .iter()
            .copied()
            .filter(|a| !PRESETS.contains(a))
            .collect();
        assert!(
            unlisted.is_empty(),
            "preset() arms missing from PRESETS: {unlisted:?}"
        );
    }
}
