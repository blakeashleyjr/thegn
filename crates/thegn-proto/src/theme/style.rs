//! Renderer-neutral semantic style tokens shared by UI frontends.
//!
//! This module resolves colors from a selected palette. It does not paint,
//! quantize terminal output, or depend on a rendering substrate.

use super::{Band, Hue, OwnerRole, Palette, PaletteSlot, RampId, SeriesRole, StateRole};
use crate::termcaps::ColorDepth;

// `PaletteSlot` itself (variants, `ALL`, `COUNT`) and `Palette::slot` live in
// the parent module: the native-client branch defined the identical enum there
// first. This module adds the label vocabulary and the semantic resolver.

impl PaletteSlot {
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
pub enum SemanticToken {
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
    /// Resolve a semantic token to sRGB. Frontends own conversion to their
    /// paint representation and any final output quantization.
    pub fn resolve_style(&self, token: SemanticToken, depth: ColorDepth) -> Option<(u8, u8, u8)> {
        let fragment = match token {
            SemanticToken::Slot(slot) => self.slot(slot),
            SemanticToken::Hue(hue) => self.hue(hue),
            SemanticToken::Heat(level) => self.heat(usize::from(level)),
            SemanticToken::SelAccent => return parse_rgb(&self.sel_accent()),
            SemanticToken::Sel(hue, percent) => {
                return parse_rgb(&self.sel(hue, f32::from(percent) / 100.0));
            }
            SemanticToken::Ramp(id, level) if depth == ColorDepth::Ansi16 => {
                let band = match level.min(7) {
                    0..=4 => Band::Normal,
                    5..=6 => Band::Warn,
                    _ => Band::Crit,
                };
                self.band(id, band)
            }
            SemanticToken::Ramp(id, level) => return parse_rgb(&self.ramp_level(id, level)),
            SemanticToken::Series(role) => self.series(role),
            SemanticToken::State(role) => self.state(role),
            SemanticToken::Owner(role) => self.owner(role),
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
        let slot = SemanticToken::Slot(PaletteSlot::Text);
        assert_ne!(
            dark.resolve_style(slot, ColorDepth::Truecolor),
            light.resolve_style(slot, ColorDepth::Truecolor)
        );

        let ramp = SemanticToken::Ramp(RampId::Util, 3);
        assert_ne!(
            dark.resolve_style(ramp, ColorDepth::Truecolor),
            dark.resolve_style(ramp, ColorDepth::Ansi16),
        );
        assert_eq!(
            dark.resolve_style(SemanticToken::Slot(PaletteSlot::Text), ColorDepth::None),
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
                palette.resolve_style(SemanticToken::Slot(slot), depth),
                parse_rgb(palette.slot(slot)),
                "slot {}",
                slot.label()
            );
        }
        for hue in Hue::ALL {
            assert_eq!(
                palette.resolve_style(SemanticToken::Hue(hue), depth),
                parse_rgb(palette.hue(hue))
            );
        }
        for level in 0..=u8::MAX {
            assert_eq!(
                palette.resolve_style(SemanticToken::Heat(level), depth),
                parse_rgb(palette.heat(usize::from(level)))
            );
        }
        assert_eq!(
            palette.resolve_style(SemanticToken::SelAccent, depth),
            parse_rgb(&palette.sel_accent())
        );
        assert_eq!(
            palette.resolve_style(SemanticToken::Sel(Hue::Magenta, 13), depth),
            parse_rgb(&palette.sel(Hue::Magenta, 0.13))
        );
        for ramp in RampId::ALL {
            for level in 0..=7 {
                assert_eq!(
                    palette.resolve_style(SemanticToken::Ramp(ramp, level), depth),
                    parse_rgb(&palette.ramp_level(ramp, level))
                );
            }
            for (level, band) in [(0, Band::Normal), (5, Band::Warn), (7, Band::Crit)] {
                assert_eq!(
                    palette.resolve_style(SemanticToken::Ramp(ramp, level), ColorDepth::Ansi16),
                    parse_rgb(palette.band(ramp, band))
                );
            }
        }
        for role in SeriesRole::ALL {
            assert_eq!(
                palette.resolve_style(SemanticToken::Series(role), depth),
                parse_rgb(palette.series(role))
            );
        }
        for role in StateRole::ALL {
            assert_eq!(
                palette.resolve_style(SemanticToken::State(role), depth),
                parse_rgb(palette.state(role))
            );
        }
        for role in OwnerRole::ALL {
            assert_eq!(
                palette.resolve_style(SemanticToken::Owner(role), depth),
                parse_rgb(palette.owner(role))
            );
        }
    }
}
