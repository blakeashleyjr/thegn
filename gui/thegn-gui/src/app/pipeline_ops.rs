//! The pipeline board's elapsed-time deadline.
//!
//! The daemon's pipeline body carries no clock: the board derives "how long
//! has this run been going" from each row's `dispatched_at_ms` and the
//! client's own clock. The one timer that implies exists only while the board
//! is open, its snapshot is live, and at least one row is still going; with the
//! board closed, or every run finished, the app has no pipeline deadline at all.

use std::time::Duration;

use super::{App, Instant};
use crate::surfaces::{Overlay, pipeline};

impl App {
    /// When the open board's labels next change, if they can.
    fn pipeline_deadline(&self) -> Option<Instant> {
        if !self.daemon_features.pipeline_v1 || self.topic_refusal("pipeline").is_some() {
            return None;
        }
        let snapshot = self.pipeline_snapshot();
        // A stale snapshot's runs may be over: its labels do not keep counting.
        if snapshot.stale == Some(true) {
            return None;
        }
        let wait = pipeline::next_tick_ms(&snapshot.data?, self.wall_now_ms())?;
        Some(self.now + Duration::from_millis(wait))
    }

    /// Set the open board's deadline from what it shows now; clear it when the
    /// board has nothing that ticks. A no-op unless the board is open.
    pub(super) fn pipeline_arm(&mut self) {
        let due = self.pipeline_deadline();
        if let Some(Overlay::Pipeline(state)) = &mut self.surfaces.overlay {
            state.next_tick = due;
        }
    }
}
