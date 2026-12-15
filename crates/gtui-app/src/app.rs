//! `ObserveApp` — the UI-thread view-model for the Observe tab.
//!
//! It owns the dashboard and the latest per-panel frames, and talks to the
//! off-loop [`crate::engine::QueryEngine`] over two channels: `cmd_tx` (requests
//! out, from `handle_input`) and `frames_rx` (results in, drained in [`tick`]).
//! Everything here is synchronous and non-blocking — no I/O, no `await` — so the
//! host loop is never stalled.
//!
//! [`tick`]: ObserveApp::tick

use std::collections::HashMap;
use std::sync::Arc;

use tokio::runtime::Handle;
use tokio::sync::mpsc;

use gtui_core::dashboard::Dashboard;
use gtui_core::datasource::{DataSource, TimeRange};

use crate::engine::{EngineCmd, PanelUpdate, QueryEngine, TargetUpdate, WakeGate, Waker};

/// The latest state of a single panel.
#[derive(Debug, Clone)]
pub enum PanelState {
    /// No result has arrived yet.
    Loading,
    /// The most recent results, preserving each target's identity and error.
    Ready(Vec<TargetUpdate>),
    /// The most recent query failed; carries a user-facing message.
    Error(String),
}

pub struct ObserveApp {
    pub dashboard: Dashboard,
    pub time_range: TimeRange,
    /// Which panel is focused (index into `dashboard.panels`), for input nav.
    pub selected_panel: usize,
    panels: HashMap<u32, PanelState>,
    windows: HashMap<u32, TimeRange>,
    generations: HashMap<u32, u64>,
    generation_counter: u64,
    time_range_epoch: u64,
    frames_rx: mpsc::Receiver<PanelUpdate>,
    cmd_tx: mpsc::UnboundedSender<EngineCmd>,
    gate: Arc<WakeGate>,
}

impl ObserveApp {
    /// Build the view-model and spawn its query engine on `rt`. `sources` maps a
    /// datasource name (matching `Panel::datasource`) to its backend.
    pub fn new(
        rt: Handle,
        dashboard: Dashboard,
        sources: HashMap<String, Arc<dyn DataSource>>,
        time_range: TimeRange,
        refresh: std::time::Duration,
        waker: Waker,
    ) -> Self {
        let panels = dashboard
            .panels
            .iter()
            .map(|p| (p.id, PanelState::Loading))
            .collect();
        // Built because the tab is being shown, so it starts visible.
        let gate = WakeGate::new(true);
        let (cmd_tx, frames_rx) = QueryEngine::spawn(
            rt,
            dashboard.clone(),
            sources,
            time_range.clone(),
            refresh,
            waker,
            gate.clone(),
        );
        Self {
            dashboard,
            time_range,
            selected_panel: 0,
            panels,
            windows: HashMap::new(),
            generations: HashMap::new(),
            generation_counter: 0,
            time_range_epoch: 0,
            frames_rx,
            cmd_tx,
            gate,
        }
    }

    /// The tab was shown or hidden. Hidden parks the engine's refresh and the
    /// datasources' background sampling and silences wakes; shown refreshes
    /// immediately. Non-blocking best-effort.
    pub fn set_visible(&self, visible: bool) {
        if self.gate.is_visible() == visible {
            return;
        }
        // The gate flips first so a result completing right now cannot wake.
        self.gate.set_visible(visible);
        let _ = self.cmd_tx.send(EngineCmd::Visible(visible)); // best-effort: engine may be shutting down
    }

    /// Drain every pending engine update into the panel map. Returns whether
    /// anything changed (so the tile can report a redraw). Non-blocking.
    pub fn tick(&mut self) -> bool {
        let mut changed = false;
        // Clear the coalesced-wake flag before draining: a result landing after
        // this point re-arms a wake instead of being swallowed by a stale flag.
        self.gate.drained();
        while let Ok(update) = self.frames_rx.try_recv() {
            changed |= self.apply_update(update);
        }
        changed
    }

    fn apply_update(&mut self, update: PanelUpdate) -> bool {
        if update.time_range_epoch != self.time_range_epoch {
            return false;
        }
        self.generation_counter = self.generation_counter.wrapping_add(1);
        self.generations
            .insert(update.panel_id, self.generation_counter);
        self.panels
            .insert(update.panel_id, PanelState::Ready(update.targets));
        self.windows.insert(update.panel_id, update.window);
        true
    }

    /// Latest state for a panel (`Loading` until its first result lands).
    pub fn panel_state(&self, panel_id: u32) -> &PanelState {
        self.panels.get(&panel_id).unwrap_or(&PanelState::Loading)
    }

    /// Latest resolved query window for a panel, if a refresh has completed.
    pub fn panel_window(&self, panel_id: u32) -> Option<&TimeRange> {
        self.windows.get(&panel_id)
    }

    /// Monotonic identity for the latest drained result for this panel.
    /// Returns zero until the panel has received an update.
    pub fn panel_generation(&self, panel_id: u32) -> u64 {
        self.generations.get(&panel_id).copied().unwrap_or(0)
    }

    /// Ask the engine to re-run every panel now. Non-blocking best-effort.
    pub fn request_requery(&self) {
        let _ = self.cmd_tx.send(EngineCmd::Requery); // best-effort: engine may be shutting down
    }

    /// Change the query window and re-query. Non-blocking best-effort.
    pub fn set_time_range(&mut self, time_range: TimeRange) {
        self.time_range = time_range.clone();
        self.time_range_epoch = self.time_range_epoch.wrapping_add(1);
        let _ = self.cmd_tx.send(EngineCmd::SetTimeRange(
            time_range,
            self.time_range_epoch,
        )); // best-effort: engine may be shutting down
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use gtui_core::dashboard::builtin_host_dashboard;

    fn now_range() -> TimeRange {
        let to = Utc::now();
        TimeRange {
            from: to - chrono::Duration::minutes(15),
            to,
        }
    }

    #[tokio::test]
    async fn panels_start_loading_and_absent_ids_report_loading() {
        let app = ObserveApp::new(
            Handle::current(),
            builtin_host_dashboard(),
            HashMap::new(),
            now_range(),
            std::time::Duration::from_secs(15),
            Arc::new(|| {}),
        );
        assert!(matches!(app.panel_state(1), PanelState::Loading));
        // An id with no panel still reports Loading, never panics.
        assert!(matches!(app.panel_state(9999), PanelState::Loading));
        assert_eq!(app.panel_generation(1), 0);
    }

    #[tokio::test]
    async fn tick_folds_engine_results_into_panel_state() {
        // No sources ⇒ the engine emits a target-scoped error for each panel;
        // a short pump lets those land, exercising the drain path.
        let mut app = ObserveApp::new(
            Handle::current(),
            builtin_host_dashboard(),
            HashMap::new(),
            now_range(),
            std::time::Duration::from_secs(15),
            Arc::new(|| {}),
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(app.tick(), "expected at least one panel update to drain");
        let first = app.panel_generation(1);
        assert!(first > 0, "a drained update advances the panel generation");
        assert!(
            matches!(app.panel_state(1), PanelState::Ready(targets) if targets.iter().all(|target| target.result.is_err()))
        );
        let window = app
            .panel_window(1)
            .expect("drained update carries its query window");
        assert_eq!(window.to - window.from, chrono::Duration::minutes(15));
        app.request_requery();
        for _ in 0..200 {
            if app.tick() && app.panel_generation(1) > first {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            app.panel_generation(1) > first,
            "expected a requery update to advance the panel generation"
        );
    }

    #[tokio::test]
    async fn first_show_drains_results_that_arrived_before_activation() {
        let mut app = ObserveApp::new(
            Handle::current(),
            builtin_host_dashboard(),
            HashMap::new(),
            now_range(),
            std::time::Duration::from_secs(15),
            Arc::new(|| {}),
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        // The engine was constructed with its gate visible before the host's
        // change hook was enabled. Its signal can be lost, but the first show
        // still drains buffered results and clears the coalesced pending bit.
        app.set_visible(true);
        assert!(
            app.tick(),
            "first show must drain the buffered panel result"
        );
        assert!(app.panel_generation(1) > 0);
    }

    #[tokio::test]
    async fn each_panel_update_advances_only_that_panel_generation() {
        let mut app = ObserveApp::new(
            Handle::current(),
            builtin_host_dashboard(),
            HashMap::new(),
            now_range(),
            std::time::Duration::from_secs(15),
            Arc::new(|| {}),
        );
        let window = now_range();
        app.apply_update(PanelUpdate {
            panel_id: 1,
            targets: Vec::new(),
            window: window.clone(),
            time_range_epoch: app.time_range_epoch,
        });
        let first = app.panel_generation(1);
        assert!(first > 0);
        assert_eq!(app.panel_generation(2), 0);
        app.apply_update(PanelUpdate {
            panel_id: 1,
            targets: Vec::new(),
            window,
            time_range_epoch: app.time_range_epoch,
        });
        assert!(app.panel_generation(1) > first);
        assert_eq!(app.panel_generation(2), 0);
    }

    #[tokio::test]
    async fn buffered_update_from_previous_time_range_is_ignored() {
        let dashboard = builtin_host_dashboard();
        let panels = dashboard
            .panels
            .iter()
            .map(|panel| (panel.id, PanelState::Loading))
            .collect();
        let (frames_tx, frames_rx) = mpsc::channel(4);
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let gate = WakeGate::new(true);
        let old_window = now_range();
        let mut app = ObserveApp {
            dashboard,
            time_range: old_window.clone(),
            selected_panel: 0,
            panels,
            windows: HashMap::new(),
            generations: HashMap::new(),
            generation_counter: 0,
            time_range_epoch: 0,
            frames_rx,
            cmd_tx,
            gate,
        };
        frames_tx
            .send(PanelUpdate {
                panel_id: 1,
                targets: Vec::new(),
                window: old_window.clone(),
                time_range_epoch: 0,
            })
            .await
            .expect("receiver is available");
        assert!(app.tick(), "the current-range result triggers a redraw");
        let generation = app.panel_generation(1);
        assert!(generation > 0, "the current range result was applied");

        let new_window = TimeRange {
            from: old_window.from - chrono::Duration::minutes(15),
            to: old_window.to - chrono::Duration::minutes(15),
        };
        app.set_time_range(new_window.clone());

        frames_tx
            .send(PanelUpdate {
                panel_id: 1,
                targets: Vec::new(),
                window: old_window.clone(),
                time_range_epoch: 0,
            })
            .await
            .expect("receiver is available");
        assert!(!app.tick(), "a stale-only drain does not trigger a redraw");
        assert_eq!(app.panel_generation(1), generation);
        let displayed_window = app.panel_window(1).expect("the accepted result has a window");
        assert_eq!(
            (&displayed_window.from, &displayed_window.to),
            (&old_window.from, &old_window.to)
        );

        let new_epoch = app.time_range_epoch;
        frames_tx
            .send(PanelUpdate {
                panel_id: 1,
                targets: Vec::new(),
                window: new_window.clone(),
                time_range_epoch: new_epoch,
            })
            .await
            .expect("receiver is available");
        assert!(app.tick(), "the current-range result triggers a redraw");
        assert!(app.panel_generation(1) > generation);
        let displayed_window = app.panel_window(1).expect("the new result has a window");
        assert_eq!(
            (&displayed_window.from, &displayed_window.to),
            (&new_window.from, &new_window.to)
        );
    }
}
