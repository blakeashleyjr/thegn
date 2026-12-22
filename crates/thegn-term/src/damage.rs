//! What changed on screen since the renderer last looked.

/// One damaged viewport row: columns `left..=right` changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DamagedLine {
    /// Viewport row, `0` = top of what is currently displayed.
    pub row: u16,
    pub left: u16,
    /// Inclusive.
    pub right: u16,
}

/// The damage accumulated since the previous
/// [`PaneEmulator::take_damage`](crate::emulator::PaneEmulator::take_damage).
///
/// **Contract.**
/// - `Full` means "repaint everything". It is reported for a resize, for any
///   scroll of the display offset (scrolling the view into history changes
///   every visible row), for alternate-screen swaps, scroll-region scrolls,
///   insert mode, `apply_snapshot`, and for changes the grid cannot see:
///   selection and search highlights (the emulator reports those as `Full`
///   too, so a renderer that follows `Damage` alone never shows a stale
///   highlight).
/// - `Lines` is sorted by ascending row with one entry per damaged row, always
///   includes the cursor's old and new cell, and every entry is inside the
///   viewport (`row < rows`, `right < cols`). Rows not listed are unchanged.
/// - Damage is consumed by reading it: the next call reports only what changed
///   after this one.
///
/// Take damage **before** filling a snapshot (or use
/// [`PaneEmulator::rich_snapshot_damage_into`](crate::emulator::PaneEmulator::rich_snapshot_damage_into),
/// which does both under one lock): output that lands in between is then
/// reported again next time rather than lost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Damage {
    Full,
    Lines(Vec<DamagedLine>),
}

impl Default for Damage {
    fn default() -> Self {
        Damage::Lines(Vec::new())
    }
}

impl Damage {
    /// Nothing changed.
    pub fn is_empty(&self) -> bool {
        matches!(self, Damage::Lines(l) if l.is_empty())
    }

    /// Whether `row` must be repainted.
    pub fn touches_row(&self, row: u16) -> bool {
        match self {
            Damage::Full => true,
            Damage::Lines(l) => l.binary_search_by_key(&row, |d| d.row).is_ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touches_row_follows_the_variant() {
        assert!(Damage::Full.touches_row(7));
        let d = Damage::Lines(vec![
            DamagedLine {
                row: 1,
                left: 0,
                right: 3,
            },
            DamagedLine {
                row: 4,
                left: 2,
                right: 2,
            },
        ]);
        assert!(d.touches_row(4) && !d.touches_row(3));
        assert!(!d.is_empty() && Damage::default().is_empty());
    }
}
