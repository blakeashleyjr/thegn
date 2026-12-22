//! What the parser side publishes for the renderer: the latest snapshot, the
//! damage accumulated since the UI last looked, and the input modes.
//!
//! Three buffers move between two threads and never copy under a lock the
//! other side wants: the parser fills a private scratch snapshot (under the
//! emulator lock, in one pass), swaps it into the shared slot (an O(1)
//! pointer swap under a short lock), and the UI swaps the slot's snapshot
//! into its own [`PaneView`] the same way. Damage accumulates across
//! publishes until taken, so a UI that skipped frames still repaints every
//! row that changed in between.

use thegn_term::damage::{Damage, DamagedLine};
use thegn_term::input::TermModes;
use thegn_term::rich::RichSnapshot;
use thegn_term::select::{SearchMatch, SelectionRange};

/// The UI's copy of one pane: owned by the caller of `PaneTerm::take_view`,
/// read freely while building display lists (no lock is held).
#[derive(Debug, Default)]
pub struct PaneView {
    /// The visible grid, every attribute.
    pub snap: RichSnapshot,
    /// Rows changed since the previous `take_view` (`Full` for a resize,
    /// scroll, snapshot adoption or highlight change).
    pub damage: Damage,
    /// Input modes the program set.
    pub modes: TermModes,
    /// The alternate screen is showing.
    pub alt_screen: bool,
    /// Publication counter: increases with every take that carried news.
    pub seq: u64,
    /// The selection, in the absolute lines the emulator keeps (so it stays on
    /// its text while the view scrolls). Read from here, never from the
    /// emulator, while display lists are built.
    pub selection: Option<SelectionRange>,
    /// The search matches inside the visible rows (empty without a search).
    pub matches: Vec<SearchMatch>,
}

/// Facts about the latest publication that stay readable without taking the
/// snapshot (the UI swaps the snapshot buffer out on every take).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    /// Grid rows.
    pub rows: u16,
    /// Grid columns.
    pub cols: u16,
    /// Rows scrolled back into history (`0` = live tail).
    pub display_offset: usize,
    /// The publication counter of the view these facts belong to.
    pub seq: u64,
    /// Lines of history above the screen.
    pub history_len: usize,
}

/// The slot the parser fills and the UI empties.
#[derive(Debug, Default)]
pub(super) struct Slot {
    pub view: PaneView,
    /// News since the UI last took.
    pub fresh: bool,
    /// The latest publication's facts.
    pub meta: Meta,
}

impl Slot {
    /// Publish `snap` (swapped in; the caller gets the old buffer back as its
    /// next scratch) with `damage` folded into what is already pending.
    pub fn publish(
        &mut self,
        snap: &mut RichSnapshot,
        damage: Damage,
        modes: TermModes,
        alt_screen: bool,
    ) {
        std::mem::swap(&mut self.view.snap, snap);
        merge_damage(&mut self.view.damage, damage);
        self.view.modes = modes;
        self.view.alt_screen = alt_screen;
        self.view.seq += 1;
        self.fresh = true;
        let snap = &self.view.snap;
        self.meta = Meta {
            rows: snap.rows as u16,
            cols: snap.cols as u16,
            display_offset: snap.display_offset,
            seq: self.view.seq,
            history_len: snap.history_len,
        };
    }

    /// The selection and the visible search matches as of the publication
    /// just made.
    pub fn set_overlays(&mut self, selection: Option<SelectionRange>, matches: Vec<SearchMatch>) {
        self.view.selection = selection;
        self.view.matches = matches;
    }

    /// Modes changed without any grid change: refresh them, no news.
    pub fn set_modes(&mut self, modes: TermModes, alt_screen: bool) {
        self.view.modes = modes;
        self.view.alt_screen = alt_screen;
    }

    /// Hand the pending view to the UI: its snapshot buffer goes back to the
    /// slot (to be overwritten by the next publish), the damage is taken.
    pub fn take(&mut self, out: &mut PaneView) -> bool {
        if !self.fresh {
            return false;
        }
        self.fresh = false;
        std::mem::swap(&mut out.snap, &mut self.view.snap);
        out.damage = std::mem::take(&mut self.view.damage);
        out.modes = self.view.modes;
        out.alt_screen = self.view.alt_screen;
        out.seq = self.view.seq;
        out.selection = self.view.selection;
        out.matches.clone_from(&self.view.matches);
        true
    }
}

/// Fold `new` into `acc`: `Full` absorbs everything; line damage unions per
/// row (the widest column span), staying sorted by row, one entry per row,
/// which is the contract `Damage::Lines` documents.
pub fn merge_damage(acc: &mut Damage, new: Damage) {
    match (&mut *acc, new) {
        (Damage::Full, _) => {}
        (_, Damage::Full) => *acc = Damage::Full,
        (Damage::Lines(a), Damage::Lines(b)) => {
            if b.is_empty() {
                return;
            }
            if a.is_empty() {
                *a = b;
                return;
            }
            let mut out: Vec<DamagedLine> = Vec::with_capacity(a.len() + b.len());
            let (mut i, mut j) = (0, 0);
            while i < a.len() || j < b.len() {
                let take_a = j >= b.len() || (i < a.len() && a[i].row <= b[j].row);
                let next = if take_a {
                    i += 1;
                    a[i - 1]
                } else {
                    j += 1;
                    b[j - 1]
                };
                match out.last_mut() {
                    Some(last) if last.row == next.row => {
                        last.left = last.left.min(next.left);
                        last.right = last.right.max(next.right);
                    }
                    _ => out.push(next),
                }
            }
            *a = out;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(row: u16, left: u16, right: u16) -> DamagedLine {
        DamagedLine { row, left, right }
    }

    #[test]
    fn full_absorbs_and_lines_union_per_row() {
        let mut d = Damage::default();
        merge_damage(&mut d, Damage::Lines(vec![line(1, 2, 3), line(5, 0, 0)]));
        merge_damage(
            &mut d,
            Damage::Lines(vec![line(0, 4, 4), line(1, 0, 1), line(9, 1, 2)]),
        );
        assert_eq!(
            d,
            Damage::Lines(vec![
                line(0, 4, 4),
                line(1, 0, 3),
                line(5, 0, 0),
                line(9, 1, 2)
            ])
        );
        merge_damage(&mut d, Damage::Lines(Vec::new()));
        assert!(!d.is_empty());
        merge_damage(&mut d, Damage::Full);
        assert_eq!(d, Damage::Full);
        merge_damage(&mut d, Damage::Lines(vec![line(2, 0, 0)]));
        assert_eq!(d, Damage::Full, "full stays full until taken");
    }

    #[test]
    fn the_slot_hands_over_news_once_with_the_accumulated_damage() {
        let mut slot = Slot::default();
        let mut ui = PaneView::default();
        assert!(!slot.take(&mut ui), "nothing published yet");
        let mut scratch = RichSnapshot::default();
        slot.publish(
            &mut scratch,
            Damage::Lines(vec![line(1, 0, 2)]),
            TermModes::default(),
            false,
        );
        slot.publish(
            &mut scratch,
            Damage::Lines(vec![line(3, 0, 2)]),
            TermModes {
                bracketed_paste: true,
                ..Default::default()
            },
            true,
        );
        assert!(slot.take(&mut ui));
        assert_eq!(ui.damage, Damage::Lines(vec![line(1, 0, 2), line(3, 0, 2)]));
        assert!(ui.modes.bracketed_paste && ui.alt_screen);
        assert_eq!(ui.seq, 2);
        assert!(!slot.take(&mut ui), "taken once");
        slot.publish(
            &mut scratch,
            Damage::Lines(vec![line(7, 0, 0)]),
            TermModes::default(),
            false,
        );
        assert!(slot.take(&mut ui));
        assert_eq!(
            ui.damage,
            Damage::Lines(vec![line(7, 0, 0)]),
            "damage restarts after a take"
        );
    }
}
