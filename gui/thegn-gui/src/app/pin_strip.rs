//! Client projection and selection for panes shown in the shared pin strip.
//!
//! The saved session document carries this state with serde defaults so
//! layouts written before the strip existed continue to restore unchanged.

use serde::{Deserialize, Serialize};
use thegn_ui_core::PaneId;

const DEFAULT_RATIO: f32 = 0.24;
const MIN_RATIO: f32 = 0.08;
const MAX_RATIO: f32 = 0.55;
const STEP: f32 = 0.04;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinStripState {
    #[serde(default)]
    pub panes: Vec<PaneId>,
    #[serde(default)]
    pub selected: Option<PaneId>,
    #[serde(default = "default_visible")]
    pub visible: bool,
    #[serde(default = "default_ratio")]
    pub ratio: f32,
}

const fn default_visible() -> bool {
    true
}
const fn default_ratio() -> f32 {
    DEFAULT_RATIO
}

impl Default for PinStripState {
    fn default() -> Self {
        Self {
            panes: Vec::new(),
            selected: None,
            visible: true,
            ratio: DEFAULT_RATIO,
        }
    }
}

impl PinStripState {
    /// Mirror shared pin membership while keeping this client's selection and
    /// presentation preferences local.
    pub fn sync_panes(&mut self, panes: impl IntoIterator<Item = PaneId>) {
        self.panes = panes.into_iter().collect();
        let mut seen = std::collections::HashSet::new();
        self.panes.retain(|pane| seen.insert(*pane));
        if !self.selected.is_some_and(|pane| self.panes.contains(&pane)) {
            self.selected = self.panes.first().copied();
        }
    }

    /// Mirror the shared model's pin membership and strip controls while
    /// retaining this client's selected pane.
    pub fn sync_model(
        &mut self,
        panes: impl IntoIterator<Item = PaneId>,
        visible: bool,
        ratio: f32,
    ) {
        self.sync_panes(panes);
        self.visible = visible;
        self.ratio = if ratio.is_finite() {
            ratio.clamp(MIN_RATIO, MAX_RATIO)
        } else {
            DEFAULT_RATIO
        };
    }

    pub fn pin(&mut self, pane: PaneId) -> bool {
        if self.panes.contains(&pane) {
            return false;
        }
        self.panes.push(pane);
        self.selected = Some(pane);
        true
    }

    pub fn unpin(&mut self, pane: PaneId) -> bool {
        let Some(index) = self.panes.iter().position(|id| *id == pane) else {
            return false;
        };
        self.panes.remove(index);
        if self.selected == Some(pane) {
            self.selected = self
                .panes
                .get(index.min(self.panes.len().saturating_sub(1)))
                .copied();
        }
        true
    }

    pub fn select(&mut self, pane: PaneId) -> bool {
        if !self.panes.contains(&pane) || self.selected == Some(pane) {
            return false;
        }
        self.selected = Some(pane);
        true
    }

    pub fn toggle(&mut self) {
        self.visible = !self.visible;
    }

    pub fn grow(&mut self) {
        self.ratio = (self.ratio + STEP).min(MAX_RATIO);
    }

    pub fn shrink(&mut self) {
        self.ratio = (self.ratio - STEP).max(MIN_RATIO);
    }

    /// Drop pins whose pane no longer exists and repair selection/ratio.
    pub fn retain(&mut self, mut exists: impl FnMut(PaneId) -> bool) {
        self.panes.retain(|pane| exists(*pane));
        let mut seen = std::collections::HashSet::new();
        self.panes.retain(|pane| seen.insert(*pane));
        if !self.selected.is_some_and(|pane| self.panes.contains(&pane)) {
            self.selected = self.panes.first().copied();
        }
        if !self.ratio.is_finite() {
            self.ratio = DEFAULT_RATIO;
        }
        self.ratio = self.ratio.clamp(MIN_RATIO, MAX_RATIO);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_and_removal_stay_inside_the_pin_set() {
        let mut s = PinStripState::default();
        assert!(s.pin(7));
        assert!(s.pin(9));
        assert!(s.select(7));
        assert!(s.unpin(7));
        assert_eq!(s.selected, Some(9));
        assert!(!s.select(7));
    }

    #[test]
    fn restore_repairs_stale_duplicate_and_invalid_values() {
        let mut s = PinStripState {
            panes: vec![2, 2, 8],
            selected: Some(8),
            visible: false,
            ratio: f32::NAN,
        };
        s.retain(|pane| pane == 2);
        assert_eq!(s.panes, vec![2]);
        assert_eq!(s.selected, Some(2));
        assert_eq!(s.ratio, DEFAULT_RATIO);
        assert!(!s.visible);
    }

    #[test]
    fn strip_controls_clamp_and_restore_through_serde() {
        let mut s = PinStripState::default();
        for _ in 0..20 {
            s.grow();
        }
        assert_eq!(s.ratio, MAX_RATIO);
        s.toggle();
        let restored: PinStripState =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(restored, s);
        for _ in 0..20 {
            s.shrink();
        }
        assert_eq!(s.ratio, MIN_RATIO);
    }

    #[test]
    fn an_old_session_document_gets_default_strip_state() {
        let s: PinStripState = serde_json::from_str("{}").unwrap();
        assert_eq!(s, PinStripState::default());
    }
}
