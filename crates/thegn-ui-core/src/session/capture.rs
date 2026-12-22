//! Persistence captures: what the authority reads from live panes at persist
//! time, kept *outside* the replicated model.
//!
//! The host's `snapshot::capture_pane_state` copies each pane's cwd (a `/proc`
//! read), its last foreground command and a bounded scrollback tail into the
//! session before every layout write. Those are only ever read back by a
//! resurrect, they can be large, and nothing but the authority produces them.
//! When they lived in [`PaneSlot`](super::PaneSlot) the only way to keep them
//! off the wire was for the authority to strip them from every snapshot and
//! delta — and a stripped delta no longer reproduced the authority's revision,
//! so followers looped on snapshot refetch at every persist. So they are not
//! model state at all: [`Captures`] is an authority-side table keyed by
//! [`PaneId`], updated without an op, with no revision and no delta.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::center::PaneId;

use super::{PaneCmd, SessionModel};

/// What was captured from one live pane.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaneCapture {
    /// Last-known working directory (the spawn hint on resurrect).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Last-known non-shell foreground command (the relaunch offer).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<PaneCmd>,
    /// Bounded plain-text scrollback tail, repainted on restore.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scrollback: Option<String>,
}

impl PaneCapture {
    /// Whether nothing was captured.
    pub fn is_empty(&self) -> bool {
        self.cwd.is_none() && self.program.is_none() && self.scrollback.is_none()
    }
}

/// The authority's capture table.
pub type Captures = BTreeMap<PaneId, PaneCapture>;

impl SessionModel {
    /// Drop captures of panes that left the model, so the table cannot grow
    /// without bound as panes come and go.
    pub fn prune_captures(&self, captures: &mut Captures) {
        captures.retain(|pane, _| self.pane(*pane).is_some());
    }
}
