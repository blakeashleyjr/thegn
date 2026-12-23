//! Retry slots for self-contained preview and corner graphics updates.

use crate::kitty_relay;

#[derive(Debug, Default)]
pub(crate) struct PendingPreviewOob {
    pending: Option<Vec<u8>>,
}

impl PendingPreviewOob {
    /// Offer a newer rendered blob. Empty frames carry no update and leave an
    /// already refused blob intact.
    pub(crate) fn offer(
        &mut self,
        bytes: Vec<u8>,
        submit: impl FnMut(Vec<u8>) -> Result<(), Vec<u8>>,
    ) {
        if bytes.is_empty() {
            return;
        }
        self.pending = Some(bytes);
        self.retry(submit);
    }

    /// Retry the retained update on an existing loop wake.
    pub(crate) fn retry(&mut self, mut submit: impl FnMut(Vec<u8>) -> Result<(), Vec<u8>>) {
        let Some(bytes) = self.pending.take() else {
            return;
        };
        if let Err(bytes) = submit(bytes) {
            self.pending = Some(bytes);
        }
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    #[cfg(test)]
    fn pending(&self) -> Option<&[u8]> {
        self.pending.as_deref()
    }
}

/// A must-deliver corner delete followed by at most one replaceable draw.
/// Draws are complete, self-contained relay units; replacing one requires a
/// delete first so partially visible prior graphics cannot survive. The shown
/// and spare buffers retain at most two copies, each bounded by the coalesced
/// draw size (`OOB_QUEUE_BYTES` at the caller).
#[derive(Debug, Default)]
pub(crate) struct PendingCornerOob {
    delete_pending: bool,
    draw: Option<Vec<u8>>,
    shown: Option<Vec<u8>>,
    spare: Option<Vec<u8>>,
}

impl PendingCornerOob {
    /// Keep a host delete ahead of every later draw and discard stale geometry
    /// for resize, truncation, dismiss and child exit.
    pub(crate) fn require_delete(&mut self) {
        self.delete_pending = true;
        self.draw = None;
        self.shown = None;
    }

    /// The corner was covered: delete it now and replay the last shown draw
    /// once it is visible again.
    pub(crate) fn occlude(&mut self) {
        self.delete_pending = true;
        if self.draw.is_none() {
            self.draw = self.shown.take();
        }
    }

    /// A full terminal clear (writer recovery, redraw, refocus) leaves the outer
    /// terminal's image state unknown: delete the corner block and replay the
    /// last shown draw once the corner is visible. A newer retained draw wins
    /// over the replay.
    pub(crate) fn screen_cleared(&mut self) {
        self.occlude();
    }

    #[cfg(test)]
    pub(crate) fn is_pending(&self) -> bool {
        self.delete_pending || self.draw.is_some()
    }

    pub(crate) fn blocks_output(&self, visible: bool) -> bool {
        self.delete_pending || (visible && self.draw.is_some())
    }

    /// Retain the newest complete draw. Hidden draws wait until the corner is
    /// visible; every admission failure leaves the bytes here for a later wake.
    #[cfg(test)]
    pub(crate) fn offer_draw(
        &mut self,
        bytes: Vec<u8>,
        visible: bool,
        mut submit: impl FnMut(Vec<u8>) -> Result<(), Vec<u8>>,
    ) {
        self.offer_draw_typed(bytes, visible, |_, bytes| submit(bytes));
    }

    pub(crate) fn offer_draw_typed(
        &mut self,
        bytes: Vec<u8>,
        visible: bool,
        submit: impl FnMut(crate::frame_writer::OobKind, Vec<u8>) -> Result<(), Vec<u8>>,
    ) {
        if bytes.is_empty() {
            return;
        }
        if visible && self.draw.is_some() {
            self.delete_pending = true;
        }
        self.draw = Some(bytes);
        self.retry_typed(visible, submit);
    }

    /// Retry on an existing OOB capacity or producer wake, without a cell frame.
    #[cfg(test)]
    pub(crate) fn retry(
        &mut self,
        visible: bool,
        mut submit: impl FnMut(Vec<u8>) -> Result<(), Vec<u8>>,
    ) {
        self.retry_typed(visible, |_, bytes| submit(bytes));
    }

    pub(crate) fn retry_typed(
        &mut self,
        visible: bool,
        mut submit: impl FnMut(crate::frame_writer::OobKind, Vec<u8>) -> Result<(), Vec<u8>>,
    ) {
        if self.delete_pending {
            if submit(
                crate::frame_writer::OobKind::KittyDelete,
                kitty_relay::delete_all().to_vec(),
            )
            .is_err()
            {
                return;
            }
            self.delete_pending = false;
        }
        if visible
            && !self.delete_pending
            && let Some(bytes) = self.draw.take()
        {
            let mut copy = self.spare.take().unwrap_or_default();
            copy.clear();
            copy.extend_from_slice(&bytes);
            match submit(crate::frame_writer::OobKind::Graphics, bytes) {
                Ok(()) => self.spare = self.shown.replace(copy),
                Err(bytes) => {
                    self.draw = Some(bytes);
                    self.spare = Some(copy);
                }
            }
        }
    }

    #[cfg(test)]
    fn state(&self) -> (bool, Option<&[u8]>) {
        (self.delete_pending, self.draw.as_deref())
    }
}

/// Shared visibility rule for both corner graphics paths; the corner card
/// itself is never an occluder.
pub(crate) fn corner_occluded(
    popup_covers: bool,
    app_tile: bool,
    mouse_selection: bool,
    replay: bool,
) -> bool {
    popup_covers || app_tile || mouse_selection || replay
}

/// Retains the newest admissible host clipboard copy. An oversized copy is
/// warned about and dropped without displacing an already retained copy.
#[derive(Debug, Default)]
pub(crate) struct PendingClipboardOob {
    pending: Option<Vec<u8>>,
    oversized: Option<usize>,
}

impl PendingClipboardOob {
    /// Returns `true` once the bytes are queued for the writer, not once they
    /// are delivered; a later abandonment is reported separately.
    pub(crate) fn offer(
        &mut self,
        bytes: Vec<u8>,
        submit: impl FnMut(Vec<u8>) -> Result<(), Vec<u8>>,
    ) -> bool {
        if bytes.len() > crate::frame_writer::OOB_QUEUE_BYTES {
            self.oversized = Some(bytes.len());
            tracing::warn!(
                target: "thegn::frame",
                bytes = bytes.len(),
                "dropping oversized host clipboard OSC 52"
            );
            return false;
        }
        self.pending = Some(bytes);
        self.retry(submit);
        true
    }

    pub(crate) fn retry(&mut self, mut submit: impl FnMut(Vec<u8>) -> Result<(), Vec<u8>>) {
        let Some(bytes) = self.pending.take() else {
            return;
        };
        if let Err(bytes) = submit(bytes) {
            self.pending = Some(bytes);
        }
    }

    #[cfg(test)]
    fn pending(&self) -> Option<&[u8]> {
        self.pending.as_deref()
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn take_oversized(&mut self) -> Option<usize> {
        self.oversized.take()
    }
}

pub(crate) fn oversized_copy_status(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = KIB * KIB;
    let size = if bytes >= 1024 * 1024 {
        let whole = bytes / MIB;
        let tenths = ((bytes % MIB) * 10).div_ceil(MIB);
        if tenths == 10 {
            format!("{}.0 MiB", whole + 1)
        } else {
            format!("{whole}.{tenths} MiB")
        }
    } else if bytes >= KIB {
        let whole = bytes / KIB;
        let tenths = ((bytes % KIB) * 10 + KIB / 2) / KIB;
        if tenths == 10 {
            format!("{}.0 KiB", whole + 1)
        } else {
            format!("{whole}.{tenths} KiB")
        }
    } else {
        format!("{bytes} bytes")
    };
    let limit_mib = crate::frame_writer::OOB_QUEUE_BYTES / MIB;
    format!("Nothing copied: {size} is over the {limit_mib} MiB terminal clipboard limit")
}

/// Coalesces refused bells into one retained BEL.
#[derive(Debug, Default)]
pub(crate) struct PendingBellOob {
    pending: bool,
}

impl PendingBellOob {
    pub(crate) fn offer(&mut self, submit: impl FnMut(Vec<u8>) -> Result<(), Vec<u8>>) {
        self.pending = true;
        self.retry(submit);
    }

    pub(crate) fn retry(&mut self, mut submit: impl FnMut(Vec<u8>) -> Result<(), Vec<u8>>) {
        if self.pending && submit(b"\x07".to_vec()).is_ok() {
            self.pending = false;
        }
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.pending
    }
}

/// The muse marker is ordered after retained output and may be cancelled by
/// newly observed PTY input before a later retry.
#[derive(Debug, Default)]
pub(crate) struct PendingReadyMarker {
    pending: bool,
}

impl PendingReadyMarker {
    pub(crate) fn offer(&mut self, submit: impl FnMut(Vec<u8>) -> Result<(), Vec<u8>>) {
        self.pending = true;
        self.retry(false, submit);
    }

    pub(crate) fn retry(
        &mut self,
        input_pending: bool,
        mut submit: impl FnMut(Vec<u8>) -> Result<(), Vec<u8>>,
    ) {
        if !self.pending || input_pending {
            return;
        }
        if submit(MUSE_READY_MARKER.to_vec()).is_ok() {
            self.pending = false;
        }
    }

    pub(crate) fn cancel(&mut self) {
        self.pending = false;
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.pending
    }
}

pub(crate) const MUSE_READY_MARKER: &[u8] = b"\x1b]5379;muse:ready\x07";

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn refused_preview_is_retained_and_submitted_once_when_capacity_returns() {
        let mut slot = PendingPreviewOob::default();
        slot.offer(vec![1, 2], Err);
        assert_eq!(slot.pending(), Some([1, 2].as_slice()));

        let submitted = RefCell::new(Vec::new());
        slot.retry(|bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(*submitted.borrow(), vec![vec![1, 2]]);
        slot.retry(|bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(*submitted.borrow(), vec![vec![1, 2]]);
    }

    #[test]
    fn newer_blob_replaces_pending_and_empty_blob_does_not_clear_it() {
        let mut slot = PendingPreviewOob::default();
        slot.offer(vec![1], Err);
        slot.offer(Vec::new(), |_| Ok(()));
        assert_eq!(slot.pending(), Some([1].as_slice()));
        slot.offer(vec![2], Err);
        assert_eq!(slot.pending(), Some([2].as_slice()));
    }

    #[test]
    fn refused_delete_stays_ahead_of_hidden_and_later_draws() {
        let mut slot = PendingCornerOob::default();
        slot.require_delete();
        slot.retry(false, Err);
        slot.offer_draw(vec![1], false, Err);
        slot.offer_draw(vec![2], false, Err);
        assert_eq!(slot.state(), (true, Some([2].as_slice())));

        let submitted = RefCell::new(Vec::new());
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(
            *submitted.borrow(),
            vec![kitty_relay::delete_all().to_vec(), vec![2]]
        );
    }

    #[test]
    fn hidden_draws_wait_and_only_latest_is_replayed_once_on_clear() {
        let mut slot = PendingCornerOob::default();
        let submitted = RefCell::new(Vec::new());
        slot.offer_draw(vec![1], false, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.offer_draw(vec![2], false, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert!(submitted.borrow().is_empty());

        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(*submitted.borrow(), vec![vec![2]]);
    }

    #[test]
    fn refused_visible_draws_replace_with_delete_then_latest() {
        let mut slot = PendingCornerOob::default();
        slot.offer_draw(vec![1], true, Err);
        slot.offer_draw(vec![2], true, Err);
        assert_eq!(slot.state(), (true, Some([2].as_slice())));

        let submitted = RefCell::new(Vec::new());
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(
            *submitted.borrow(),
            vec![kitty_relay::delete_all().to_vec(), vec![2]]
        );
    }

    #[test]
    fn require_delete_discards_draw_and_empty_offer_preserves_pending_state() {
        let mut slot = PendingCornerOob::default();
        slot.offer_draw(vec![1], false, |_| Ok(()));
        assert_eq!(slot.state(), (false, Some([1].as_slice())));
        slot.require_delete();
        assert_eq!(slot.state(), (true, None));
        slot.offer_draw(vec![2], false, |_| Ok(()));
        let pending = slot.state();
        let pending = (pending.0, pending.1.map(<[u8]>::to_vec));
        slot.offer_draw(Vec::new(), true, |_| Ok(()));
        let actual = slot.state();
        assert_eq!((actual.0, actual.1.map(<[u8]>::to_vec)), pending);
    }

    #[test]
    fn occluded_static_corner_is_redrawn_once_after_clear() {
        let mut slot = PendingCornerOob::default();
        let submitted = RefCell::new(Vec::new());
        slot.offer_draw(vec![1], true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.occlude();
        slot.retry(false, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(
            *submitted.borrow(),
            vec![vec![1], kitty_relay::delete_all().to_vec(), vec![1]]
        );
    }

    #[test]
    fn newer_hidden_draw_wins_over_the_occlusion_replay() {
        let mut slot = PendingCornerOob::default();
        let submitted = RefCell::new(Vec::new());
        slot.offer_draw(vec![1], true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.occlude();
        slot.retry(false, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.offer_draw(vec![2], false, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(
            *submitted.borrow(),
            vec![vec![1], kitty_relay::delete_all().to_vec(), vec![2]]
        );
    }

    #[test]
    fn refused_replay_is_retained_for_a_later_wake() {
        let mut slot = PendingCornerOob::default();
        let submitted = RefCell::new(Vec::new());
        slot.offer_draw(vec![1], true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.occlude();
        slot.retry(true, |bytes| {
            if bytes == kitty_relay::delete_all() {
                submitted.borrow_mut().push(bytes);
                Ok(())
            } else {
                Err(bytes)
            }
        });
        assert_eq!(slot.state(), (false, Some([1].as_slice())));
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(
            *submitted.borrow(),
            vec![vec![1], kitty_relay::delete_all().to_vec(), vec![1]]
        );
    }

    // Positive control: geometry deletes already discard stale draws.
    #[test]
    fn geometry_delete_never_replays_the_old_draw() {
        let mut slot = PendingCornerOob::default();
        let submitted = RefCell::new(Vec::new());
        slot.offer_draw(vec![1], true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.require_delete();
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(
            *submitted.borrow(),
            vec![vec![1], kitty_relay::delete_all().to_vec()]
        );
    }

    #[test]
    fn occlude_then_require_delete_discards_the_replay() {
        let mut slot = PendingCornerOob::default();
        let submitted = RefCell::new(Vec::new());
        slot.offer_draw(vec![1], true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.occlude();
        slot.require_delete();
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(
            *submitted.borrow(),
            vec![vec![1], kitty_relay::delete_all().to_vec()]
        );
    }

    #[test]
    fn screen_clear_replays_the_last_shown_draw_once() {
        let mut slot = PendingCornerOob::default();
        let submitted = RefCell::new(Vec::new());
        slot.offer_draw(vec![1], true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.screen_cleared();
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(
            *submitted.borrow(),
            vec![vec![1], kitty_relay::delete_all().to_vec(), vec![1]]
        );
    }

    #[test]
    fn screen_clear_keeps_a_newer_retained_draw() {
        let mut slot = PendingCornerOob::default();
        let submitted = RefCell::new(Vec::new());
        slot.offer_draw(vec![1], true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.offer_draw(vec![2], false, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.screen_cleared();
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(
            *submitted.borrow(),
            vec![vec![1], kitty_relay::delete_all().to_vec(), vec![2]]
        );
    }

    #[test]
    fn screen_clear_after_geometry_delete_replays_nothing() {
        let mut slot = PendingCornerOob::default();
        let submitted = RefCell::new(Vec::new());
        slot.offer_draw(vec![1], true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.require_delete();
        slot.screen_cleared();
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(
            *submitted.borrow(),
            vec![vec![1], kitty_relay::delete_all().to_vec()]
        );
    }

    #[test]
    fn refused_clipboard_is_retained_and_retried_once() {
        let mut slot = PendingClipboardOob::default();
        slot.offer(vec![1, 2], Err);
        assert_eq!(slot.pending(), Some([1, 2].as_slice()));

        let submitted = RefCell::new(Vec::new());
        slot.retry(|bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.retry(|bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(*submitted.borrow(), vec![vec![1, 2]]);
    }

    #[test]
    fn newer_clipboard_offer_supersedes_refused_copy() {
        let mut slot = PendingClipboardOob::default();
        slot.offer(vec![1], Err);
        slot.offer(vec![2], Err);
        assert_eq!(slot.pending(), Some([2].as_slice()));
        let submitted = RefCell::new(Vec::new());
        slot.retry(|bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(*submitted.borrow(), vec![vec![2]]);
    }

    #[test]
    fn oversized_clipboard_is_dropped_without_replacing_pending_copy() {
        let mut slot = PendingClipboardOob::default();
        let submitted = RefCell::new(Vec::new());
        let oversized_len = crate::frame_writer::OOB_QUEUE_BYTES + 1;
        slot.offer(vec![2; oversized_len], |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert!(submitted.borrow().is_empty());
        assert_eq!(slot.pending(), None);
        assert_eq!(slot.take_oversized(), Some(oversized_len));
        assert_eq!(slot.take_oversized(), None);

        slot.offer(vec![1], Err);
        slot.offer(vec![2; oversized_len], |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert!(submitted.borrow().is_empty());
        assert_eq!(slot.pending(), Some([1].as_slice()));
        assert_eq!(slot.take_oversized(), Some(oversized_len));
        assert_eq!(slot.pending(), Some([1].as_slice()));
    }

    #[test]
    fn oversized_copy_status_names_size_and_limit() {
        let status = oversized_copy_status(5 * 1024 * 1024 + 205 * 1024);
        assert!(status.contains("Nothing copied"));
        assert!(status.contains("5.3 MiB"));
        assert!(status.contains("4 MiB"));

        let just_over_limit = oversized_copy_status(crate::frame_writer::OOB_QUEUE_BYTES + 1);
        assert!(!just_over_limit.contains("4.0 MiB"));
    }

    #[test]
    fn refused_bell_is_retained_and_sent_once() {
        let mut bell = PendingBellOob::default();
        bell.offer(Err);
        assert!(bell.is_pending());

        let submitted = RefCell::new(Vec::new());
        bell.retry(|bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        bell.retry(|bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(*submitted.borrow(), vec![b"\x07".to_vec()]);
        assert!(!bell.is_pending());
    }

    #[test]
    fn bells_while_refused_coalesce_into_one() {
        let mut bell = PendingBellOob::default();
        bell.offer(Err);
        bell.offer(Err);
        bell.offer(Err);
        assert!(bell.is_pending());

        let submitted = RefCell::new(Vec::new());
        bell.retry(|bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(*submitted.borrow(), vec![b"\x07".to_vec()]);
        assert!(!bell.is_pending());
    }

    #[test]
    fn refused_ready_marker_waits_for_input_clear_and_can_be_cancelled() {
        let mut slot = PendingReadyMarker::default();
        slot.offer(Err);
        assert!(slot.is_pending());

        let submitted = RefCell::new(Vec::new());
        slot.retry(true, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert!(submitted.borrow().is_empty());
        assert!(slot.is_pending());

        slot.retry(false, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(*submitted.borrow(), vec![MUSE_READY_MARKER.to_vec()]);
        assert!(!slot.is_pending());

        slot.offer(Err);
        slot.cancel();
        assert!(!slot.is_pending());
    }

    #[test]
    fn hidden_retained_corner_draw_does_not_block_ready_marker() {
        let mut corner = PendingCornerOob::default();
        corner.offer_draw(vec![1], false, Err);
        assert!(corner.is_pending());
        assert!(!corner.blocks_output(false));
        assert!(corner.blocks_output(true));

        let mut marker = PendingReadyMarker::default();
        marker.offer(Err);
        let submitted = RefCell::new(Vec::new());
        if !corner.blocks_output(false) {
            marker.retry(false, |bytes| {
                submitted.borrow_mut().push(bytes);
                Ok(())
            });
        }
        assert_eq!(*submitted.borrow(), vec![MUSE_READY_MARKER.to_vec()]);
        assert!(!marker.is_pending());
    }

    #[test]
    fn corner_occluded_is_any_cover_except_the_corner_card() {
        for flags in 0_u8..16 {
            let popup_covers = flags & 1 != 0;
            let app_tile = flags & 2 != 0;
            let mouse_selection = flags & 4 != 0;
            let replay = flags & 8 != 0;
            assert_eq!(
                corner_occluded(popup_covers, app_tile, mouse_selection, replay),
                flags != 0,
                "flags={flags:04b} popup={popup_covers} app_tile={app_tile} mouse_selection={mouse_selection} replay={replay}"
            );
        }
    }

    #[test]
    fn corner_occluded_trace_keeps_the_corner_visible_until_a_popup_opens() {
        let mut slot = PendingCornerOob::default();
        let submitted = RefCell::new(Vec::new());
        let mut popup_covers = false;
        let mut was_occluded = false;

        for draw in [vec![1], vec![2]] {
            let occluded = corner_occluded(popup_covers, false, false, false);
            if occluded && !was_occluded {
                slot.occlude();
            }
            slot.offer_draw(draw, !occluded, |bytes| {
                submitted.borrow_mut().push(bytes);
                Ok(())
            });
            was_occluded = occluded;
        }
        assert_eq!(*submitted.borrow(), vec![vec![1], vec![2]]);

        popup_covers = true;
        let occluded = corner_occluded(popup_covers, false, false, false);
        if occluded && !was_occluded {
            slot.occlude();
        }
        slot.retry(!occluded, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(
            submitted.borrow().last(),
            Some(&kitty_relay::delete_all().to_vec())
        );
        slot.offer_draw(vec![3], !occluded, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.offer_draw(vec![4], !occluded, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        was_occluded = occluded;
        let hidden_count = submitted.borrow().len();
        assert_eq!(hidden_count, 3);

        popup_covers = false;
        let occluded = corner_occluded(popup_covers, false, false, false);
        if occluded && !was_occluded {
            slot.occlude();
        }
        slot.retry(!occluded, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        slot.retry(!occluded, |bytes| {
            submitted.borrow_mut().push(bytes);
            Ok(())
        });
        assert_eq!(
            *submitted.borrow(),
            vec![
                vec![1],
                vec![2],
                kitty_relay::delete_all().to_vec(),
                vec![4]
            ]
        );
    }

    struct CornerTrace {
        slot: PendingCornerOob,
        occluded: bool,
        capacity: bool,
        term: Option<Vec<u8>>,
        latest: Option<Vec<u8>>,
        log: Vec<String>,
        submitted: Vec<Vec<u8>>,
        check_after_submit: bool,
    }

    impl CornerTrace {
        fn new() -> Self {
            Self {
                slot: PendingCornerOob::default(),
                occluded: false,
                capacity: true,
                term: None,
                latest: None,
                log: Vec::new(),
                submitted: Vec::new(),
                check_after_submit: false,
            }
        }

        fn submit(&mut self, draw: Option<Vec<u8>>, visible: bool, check_after_submit: bool) {
            self.check_after_submit = check_after_submit;
            let CornerTrace {
                slot,
                occluded,
                capacity,
                term,
                log,
                submitted,
                ..
            } = self;
            let submit = |bytes: Vec<u8>| {
                let is_delete = bytes == kitty_relay::delete_all();
                if !is_delete {
                    assert!(
                        !*occluded,
                        "draw submitted while occluded; bytes={bytes:?}; trace={log:?}"
                    );
                }
                submitted.push(bytes.clone());
                if !*capacity {
                    return Err(bytes);
                }
                if is_delete {
                    *term = None;
                } else {
                    *term = Some(bytes);
                }
                Ok(())
            };
            if let Some(bytes) = draw {
                slot.offer_draw(bytes, visible, submit);
            } else {
                slot.retry(visible, submit);
            }
        }

        fn set_occluded(&mut self, now: bool) {
            self.log.push(format!("occluded={now}"));
            self.check_after_submit = false;
            if now && !self.occluded {
                self.slot.occlude();
            }
            self.occluded = now;
            self.check();
        }

        fn frame(&mut self, draw: Option<Vec<u8>>) {
            self.log.push(if draw.is_some() {
                "frame(draw)".to_owned()
            } else {
                "frame(empty)".to_owned()
            });
            if let Some(bytes) = &draw {
                self.latest = Some(bytes.clone());
            }
            self.submit(draw, !self.occluded, true);
            self.check();
        }

        fn capacity_retry(&mut self) {
            self.log.push("capacity_retry".to_owned());
            self.submit(None, !self.occluded, true);
            self.check();
        }

        fn geometry_delete(&mut self) {
            self.log.push("geometry_delete".to_owned());
            self.latest = None;
            self.check_after_submit = false;
            self.slot.require_delete();
            self.submit(None, false, false);
            self.check();
        }

        fn child_delete(&mut self) {
            self.log.push("child_delete".to_owned());
            self.latest = None;
            self.check_after_submit = false;
            self.slot.require_delete();
            self.submit(None, false, false);
            self.check();
        }

        fn writer_transient(&mut self) {
            self.log.push("writer_transient".to_owned());
            self.check_after_submit = false;
            self.term = None;
            self.slot.screen_cleared();
            self.check();
        }

        fn set_capacity(&mut self, ok: bool) {
            self.log.push(format!("capacity={ok}"));
            self.check_after_submit = false;
            self.capacity = ok;
            self.check();
        }

        fn check(&self) {
            if self.check_after_submit && self.capacity && !self.occluded {
                assert_eq!(
                    self.term, self.latest,
                    "visible terminal must show exactly the latest valid draw; trace={:?}",
                    self.log
                );
            }
            if self.check_after_submit && self.capacity && self.occluded {
                assert_eq!(
                    self.term, None,
                    "hidden terminal must have no corner draw; trace={:?}",
                    self.log
                );
            }
        }
    }

    #[test]
    fn rapid_occlude_clear_cycles_replay_only_the_latest_draw() {
        let mut trace = CornerTrace::new();
        trace.frame(Some(vec![1]));
        trace.check();
        for cycle in 1..=5 {
            trace.set_occluded(true);
            trace.frame(None);
            trace.check();
            if cycle == 2 || cycle == 4 {
                trace.frame(Some(vec![cycle as u8 + 1]));
                trace.check();
            }
            trace.set_occluded(false);
            trace.frame(None);
            trace.check();
        }
        assert_eq!(trace.term, Some(vec![5]), "trace={:?}", trace.log);
    }

    #[test]
    fn resize_during_occlusion_forgets_the_old_draw() {
        let mut trace = CornerTrace::new();
        trace.frame(Some(vec![1]));
        trace.set_occluded(true);
        trace.frame(Some(vec![2]));
        trace.geometry_delete();
        trace.set_occluded(false);
        trace.frame(None);
        assert_eq!(trace.term, None, "trace={:?}", trace.log);
    }

    #[test]
    fn child_delete_then_new_draw_while_occluded_shows_only_the_new_draw() {
        let mut trace = CornerTrace::new();
        trace.frame(Some(vec![1]));
        trace.set_occluded(true);
        trace.child_delete();
        trace.frame(Some(vec![3]));
        trace.set_occluded(false);
        trace.frame(None);
        assert_eq!(trace.term, Some(vec![3]), "trace={:?}", trace.log);
    }

    #[test]
    fn writer_transient_while_occluded_keeps_the_corner_hidden() {
        let mut trace = CornerTrace::new();
        trace.frame(Some(vec![1]));
        trace.set_occluded(true);
        trace.frame(None);
        trace.writer_transient();
        trace.capacity_retry();
        assert_eq!(trace.term, None, "trace={:?}", trace.log);
        assert_eq!(
            trace.submitted.last(),
            Some(&kitty_relay::delete_all().to_vec()),
            "trace={:?}",
            trace.log
        );
        trace.set_occluded(false);
        trace.frame(None);
        assert_eq!(trace.term, Some(vec![1]), "trace={:?}", trace.log);
    }

    #[test]
    fn refused_capacity_across_toggles_keeps_the_delete_first() {
        let mut trace = CornerTrace::new();
        trace.set_capacity(false);
        trace.frame(Some(vec![1]));
        trace.set_occluded(true);
        trace.set_occluded(false);
        trace.frame(Some(vec![2]));
        let before_retry = trace.submitted.len();
        trace.set_capacity(true);
        trace.capacity_retry();
        let after_retry = &trace.submitted[before_retry..];
        assert_eq!(
            after_retry.first(),
            Some(&kitty_relay::delete_all().to_vec()),
            "trace={:?}",
            trace.log
        );
        assert_eq!(after_retry.last(), Some(&vec![2]), "trace={:?}", trace.log);
        assert_eq!(trace.term, Some(vec![2]), "trace={:?}", trace.log);
    }

    fn next_trace_value(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn seeded_corner_traces_keep_the_occlusion_and_replay_invariants() {
        for seed in 1_u64..=256 {
            let mut state = seed;
            let mut trace = CornerTrace::new();
            for step in 0_u64..64 {
                match next_trace_value(&mut state) % 17 {
                    0..=2 => trace.frame(Some(vec![step as u8, seed as u8])),
                    3..=4 => trace.frame(None),
                    5..=6 => trace.capacity_retry(),
                    7..=8 => trace.set_occluded(true),
                    9..=10 => trace.set_occluded(false),
                    11 => trace.geometry_delete(),
                    12 => trace.child_delete(),
                    13 => trace.writer_transient(),
                    14 => trace.set_capacity(false),
                    _ => trace.set_capacity(true),
                }
                trace.check();
            }
            trace.set_capacity(true);
            trace.set_occluded(false);
            trace.frame(None);
            assert_eq!(
                trace.term, trace.latest,
                "seed={seed} final terminal differs from latest; trace={:?}",
                trace.log
            );
        }
    }
}
