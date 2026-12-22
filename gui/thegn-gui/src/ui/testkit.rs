//! Shared fixtures for the ui tests: a painter over a real text system.

use thegn_gfx::{CosmicText, DisplayList, GlyphAtlas, Rect, Rgba};

use super::hit_map::Region;
use super::painter::{Interaction, Painter};
use super::text_cache::TextCache;
use super::tokens::Tokens;
use crate::theme::Theme;

/// Owns everything a [`Painter`] borrows.
pub struct Harness {
    pub text: CosmicText,
    pub atlas: GlyphAtlas,
    pub cache: TextCache,
    pub tokens: Tokens,
    pub list: DisplayList,
    pub regions: Vec<Region>,
    pub ix: Interaction,
}

impl Harness {
    pub fn new(scale: f32) -> Self {
        Self {
            text: CosmicText::new(),
            atlas: GlyphAtlas::default(),
            cache: TextCache::default(),
            tokens: Tokens::new(scale, &Theme::default()),
            list: DisplayList::default(),
            regions: Vec::new(),
            ix: Interaction::default(),
        }
    }

    /// Paint with a fresh list and region set.
    pub fn paint<R>(&mut self, f: impl FnOnce(&mut Painter<'_>) -> R) -> R {
        self.list.clear();
        self.regions.clear();
        let mut p = Painter::new(
            1,
            &self.tokens,
            &self.ix,
            &mut self.cache,
            &mut self.text,
            &mut self.atlas,
            &mut self.list,
            &mut self.regions,
            None,
        );
        f(&mut p)
    }

    /// Quads whose fill or border is exactly `c`.
    pub fn quads_of(&self, c: Rgba) -> usize {
        self.list
            .quads()
            .iter()
            .filter(|q| q.fill == c || q.border == c)
            .count()
    }

    /// The union of every drawn quad.
    pub fn quad_rects(&self) -> Vec<Rect> {
        self.list
            .quads()
            .iter()
            .map(|q| Rect::new(q.rect[0], q.rect[1], q.rect[2], q.rect[3]))
            .collect()
    }
}
