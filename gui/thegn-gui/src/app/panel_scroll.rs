//! The right panel's scroll.
//!
//! The panel is immediate-mode: its rows are placed while it is painted, and
//! the key handler (which has no text system) needs to know where they are to
//! keep the focused one on screen. So the painter leaves, for the last frame,
//! a [`PanelExtent`]: how tall the content is, how tall the viewport, and
//! where each keyboard item sat (content space, i.e. unscrolled). The pure
//! functions here turn that and a key or wheel into the next offset.

use std::cell::{Cell, RefCell};

use super::panel_focus::PanelItem;

/// What the last painted panel looked like, in physical px.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanelExtent {
    /// The worktree it was painted for (a different one starts at the top).
    pub worktree: Option<String>,
    /// Height of everything below the header.
    pub content_h: f32,
    /// Height of the area the content scrolls in.
    pub viewport_h: f32,
    /// Each keyboard item's `(item, top, height)`, content space.
    pub items: Vec<(PanelItem, f32, f32)>,
}

/// The scroll offset (px) and the extent the painter last reported.
#[derive(Debug, Default)]
pub struct PanelScroll {
    /// How far the content is scrolled up, physical px.
    pub offset: Cell<f32>,
    /// What was last painted.
    pub extent: RefCell<PanelExtent>,
}

/// `offset` kept inside `[0, content_h - viewport_h]`.
pub fn clamp(offset: f32, content_h: f32, viewport_h: f32) -> f32 {
    offset.clamp(0.0, (content_h - viewport_h).max(0.0))
}

/// The least scroll from `offset` that shows `[top, top + h]` of the content
/// inside a viewport `viewport_h` tall. An item taller than the viewport
/// shows its top.
pub fn reveal(offset: f32, top: f32, h: f32, viewport_h: f32) -> f32 {
    if top < offset || h >= viewport_h {
        top
    } else if top + h > offset + viewport_h {
        top + h - viewport_h
    } else {
        offset
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offset_stays_inside_the_content() {
        assert_eq!(clamp(-5.0, 500.0, 200.0), 0.0);
        assert_eq!(clamp(120.0, 500.0, 200.0), 120.0);
        assert_eq!(clamp(999.0, 500.0, 200.0), 300.0);
        assert_eq!(
            clamp(50.0, 100.0, 200.0),
            0.0,
            "short content does not scroll"
        );
    }

    #[test]
    fn reveal_scrolls_the_least_that_shows_the_item() {
        // Already visible: untouched.
        assert_eq!(reveal(100.0, 150.0, 20.0, 200.0), 100.0);
        // Below the fold: its bottom meets the viewport's bottom.
        assert_eq!(reveal(0.0, 300.0, 20.0, 200.0), 120.0);
        // Above: its top meets the viewport's top.
        assert_eq!(reveal(400.0, 150.0, 20.0, 200.0), 150.0);
        // Taller than the viewport: its top.
        assert_eq!(reveal(0.0, 300.0, 400.0, 200.0), 300.0);
        // Exactly on the edge: no move.
        assert_eq!(reveal(100.0, 280.0, 20.0, 200.0), 100.0);
    }
}
