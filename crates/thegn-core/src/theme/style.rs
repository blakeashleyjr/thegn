//! Renderer-neutral semantic style tokens shared by UI frontends.
//!
//! This module resolves colors from a selected palette. It does not paint,
//! quantize terminal output, or depend on a rendering substrate.

use super::{Band, Hue, OwnerRole, Palette, RampId, SeriesRole, StateRole};
use crate::termcaps::ColorDepth;

/// Stable named color slots in a [`Palette`]. Labels are shared with plugin
/// theme-slot names and frontend adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum PaletteSlot {
    Bg0,
    Bg1,
    Panel,
    PanelAlt,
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
    ShadowBg,
    ShadowFg,
    ChipFg,
    Accent,
    ActivityActive,
    ActivityWaiting,
    ActivityDone,
}

impl PaletteSlot {
    pub const ALL: [Self; 21] = [
        Self::Bg0,
        Self::Bg1,
        Self::Panel,
        Self::PanelAlt,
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
        Self::ShadowBg,
        Self::ShadowFg,
        Self::ChipFg,
        Self::Accent,
        Self::ActivityActive,
        Self::ActivityWaiting,
        Self::ActivityDone,
    ];
    pub const COUNT: usize = Self::ALL.len();

    pub const fn label(self) -> &'static str {
        match self {
            Self::Bg0 => "bg0",
            Self::Bg1 => "bg1",
            Self::Panel => "panel",
            Self::PanelAlt => "panel_alt",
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
            Self::ShadowBg => "shadow_bg",
            Self::ShadowFg => "shadow_fg",
            Self::ChipFg => "chip_fg",
            Self::Accent => "accent",
            Self::ActivityActive => "activity_active",
            Self::ActivityWaiting => "activity_waiting",
            Self::ActivityDone => "activity_done",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|slot| slot.label() == label)
    }
}

/// A portable request for a semantic color from the active palette.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StyleToken {
    Slot(PaletteSlot),
    Hue(Hue),
    Heat(u8),
    SelAccent,
    Sel(Hue, u8),
    Ramp(RampId, u8),
    Series(SeriesRole),
    State(StateRole),
    Owner(OwnerRole),
}

impl Palette {
    /// Resolve a named foreground/background slot to its palette fragment.
    pub fn slot(&self, slot: PaletteSlot) -> &str {
        match slot {
            PaletteSlot::Bg0 => &self.bg0,
            PaletteSlot::Bg1 => &self.bg1,
            PaletteSlot::Panel => &self.panel,
            PaletteSlot::PanelAlt => &self.panel_alt,
            PaletteSlot::Panel2 => &self.panel2,
            PaletteSlot::Raise => &self.raise,
            PaletteSlot::Border => &self.border,
            PaletteSlot::Focus => &self.focus,
            PaletteSlot::Text => &self.text,
            PaletteSlot::Dim => &self.dim,
            PaletteSlot::Faint => &self.faint,
            PaletteSlot::Ghost => &self.ghost,
            PaletteSlot::Ghost2 => &self.ghost2,
            PaletteSlot::Ghost3 => &self.ghost3,
            PaletteSlot::ShadowBg => &self.shadow_bg,
            PaletteSlot::ShadowFg => &self.shadow_fg,
            PaletteSlot::ChipFg => &self.chip_fg,
            PaletteSlot::Accent => &self.accent,
            PaletteSlot::ActivityActive => &self.activity_active,
            PaletteSlot::ActivityWaiting => &self.activity_waiting,
            PaletteSlot::ActivityDone => &self.activity_done,
        }
    }

    /// Resolve a semantic token to sRGB. Frontends own conversion to their
    /// paint representation and any final output quantization.
    pub fn resolve_style(&self, token: StyleToken, depth: ColorDepth) -> Option<(u8, u8, u8)> {
        let fragment = match token {
            StyleToken::Slot(slot) => self.slot(slot),
            StyleToken::Hue(hue) => self.hue(hue),
            StyleToken::Heat(level) => self.heat(usize::from(level)),
            StyleToken::SelAccent => return parse_rgb(&self.sel_accent()),
            StyleToken::Sel(hue, percent) => {
                return parse_rgb(&self.sel(hue, f32::from(percent) / 100.0));
            }
            StyleToken::Ramp(id, level) if depth == ColorDepth::Ansi16 => {
                let band = match level.min(7) {
                    0..=4 => Band::Normal,
                    5..=6 => Band::Warn,
                    _ => Band::Crit,
                };
                self.band(id, band)
            }
            StyleToken::Ramp(id, level) => return parse_rgb(&self.ramp_level(id, level)),
            StyleToken::Series(role) => self.series(role),
            StyleToken::State(role) => self.state(role),
            StyleToken::Owner(role) => self.owner(role),
        };
        parse_rgb(fragment)
    }
}

fn parse_rgb(fragment: &str) -> Option<(u8, u8, u8)> {
    let mut parts = fragment.split(';').map(str::trim).map(str::parse::<u8>);
    Some((
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_labels_are_unique_and_round_trip() {
        for slot in PaletteSlot::ALL {
            assert_eq!(PaletteSlot::from_label(slot.label()), Some(slot));
        }
        assert_eq!(PaletteSlot::ALL.len(), PaletteSlot::COUNT);
        assert!(PaletteSlot::from_label("unknown").is_none());
    }

    #[test]
    fn tokens_resolve_from_the_selected_palette_and_depth() {
        let dark = Palette::default();
        let light = super::super::preset("light").unwrap();
        let slot = StyleToken::Slot(PaletteSlot::Text);
        assert_ne!(
            dark.resolve_style(slot, ColorDepth::Truecolor),
            light.resolve_style(slot, ColorDepth::Truecolor)
        );

        let ramp = StyleToken::Ramp(RampId::Util, 3);
        assert_ne!(
            dark.resolve_style(ramp, ColorDepth::Truecolor),
            dark.resolve_style(ramp, ColorDepth::Ansi16),
        );
        assert_eq!(
            dark.resolve_style(StyleToken::Slot(PaletteSlot::Text), ColorDepth::None),
            dark.resolve_style(slot, ColorDepth::Truecolor),
            "color removal remains the painter's job",
        );
    }

    #[test]
    fn every_semantic_token_uses_the_palette_resolver() {
        let palette = Palette::default();
        let depth = ColorDepth::Truecolor;

        for slot in PaletteSlot::ALL {
            assert_eq!(
                palette.resolve_style(StyleToken::Slot(slot), depth),
                parse_rgb(palette.slot(slot)),
                "slot {}",
                slot.label()
            );
        }
        for hue in Hue::ALL {
            assert_eq!(
                palette.resolve_style(StyleToken::Hue(hue), depth),
                parse_rgb(palette.hue(hue))
            );
        }
        for level in 0..=u8::MAX {
            assert_eq!(
                palette.resolve_style(StyleToken::Heat(level), depth),
                parse_rgb(palette.heat(usize::from(level)))
            );
        }
        assert_eq!(
            palette.resolve_style(StyleToken::SelAccent, depth),
            parse_rgb(&palette.sel_accent())
        );
        assert_eq!(
            palette.resolve_style(StyleToken::Sel(Hue::Magenta, 13), depth),
            parse_rgb(&palette.sel(Hue::Magenta, 0.13))
        );
        for ramp in RampId::ALL {
            for level in 0..=7 {
                assert_eq!(
                    palette.resolve_style(StyleToken::Ramp(ramp, level), depth),
                    parse_rgb(&palette.ramp_level(ramp, level))
                );
            }
            for (level, band) in [(0, Band::Normal), (5, Band::Warn), (7, Band::Crit)] {
                assert_eq!(
                    palette.resolve_style(StyleToken::Ramp(ramp, level), ColorDepth::Ansi16),
                    parse_rgb(palette.band(ramp, band))
                );
            }
        }
        for role in SeriesRole::ALL {
            assert_eq!(
                palette.resolve_style(StyleToken::Series(role), depth),
                parse_rgb(palette.series(role))
            );
        }
        for role in StateRole::ALL {
            assert_eq!(
                palette.resolve_style(StyleToken::State(role), depth),
                parse_rgb(palette.state(role))
            );
        }
        for role in OwnerRole::ALL {
            assert_eq!(
                palette.resolve_style(StyleToken::Owner(role), depth),
                parse_rgb(palette.owner(role))
            );
        }
    }
}
