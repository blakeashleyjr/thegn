//! Client-process-owned capabilities.
//!
//! This module is called by the UI loop and is not exposed to control handlers
//! or daemon event dispatch.

use thegn_core::{
    client_scope::{self, HostRelation, Surface, Target},
    config::Config,
};

use crate::monitor_sampler::{Demand, Mode, MonitorSampler};

/// Typed owner for the client-local performance sampler.
pub(crate) struct ClientCaps {
    waker: termwiz::terminal::TerminalWaker,
    perf: Option<PerfHandle>,
}

impl ClientCaps {
    pub(crate) fn new(waker: termwiz::terminal::TerminalWaker) -> Self {
        Self { waker, perf: None }
    }

    /// Resolve current config at the call site and sync the client performance
    /// sampler. It is created only for an open, locally selected surface.
    pub(crate) fn sync_perf(
        &mut self,
        config: &Config,
        relation: HostRelation,
        mode: Mode,
        demand: Demand,
    ) {
        if !selects_local_perf(config, relation) {
            self.perf = None;
            return;
        }

        let Some(mode) = effective_sampler_mode(self.perf.is_some(), mode) else {
            return;
        };
        if self.perf.is_none() && mode == Mode::Open {
            self.perf = Some(PerfHandle {
                sampler: MonitorSampler::new(self.waker.clone()),
            });
        }
        if let Some(perf) = self.perf.as_mut() {
            perf.sampler.sync(mode, demand);
        }
    }

    /// Return the already-owned client performance handle when this host is
    /// selected by the current scope and host relation.
    pub(crate) fn perf(
        &mut self,
        config: &Config,
        relation: HostRelation,
    ) -> Option<&mut PerfHandle> {
        if selects_local_perf(config, relation) {
            self.perf.as_mut()
        } else {
            None
        }
    }
}

/// The UI-facing performance surface. Construction remains private to the
/// capability owner so the loop cannot accidentally create a second sampler.
pub(crate) struct PerfHandle {
    sampler: MonitorSampler,
}

impl PerfHandle {
    pub(crate) fn take_latest(
        &mut self,
    ) -> Option<Box<thegn_metrics::collect::frame::MonitorFrame>> {
        self.sampler.take_latest()
    }

    pub(crate) fn recycle(
        &mut self,
        frame: Box<thegn_metrics::collect::frame::MonitorFrame>,
    ) {
        self.sampler.recycle(frame);
    }
}

fn selects_local_perf(config: &Config, relation: HostRelation) -> bool {
    match client_scope::resolve(Surface::PerfMonitor, &config.client.scope, relation) {
        Target::Local | Target::Both => true,
        // Keep the existing co-resident route for the default `server` scope.
        Target::Remote => relation == HostRelation::Same,
    }
}

fn effective_sampler_mode(has_sampler: bool, requested: Mode) -> Option<Mode> {
    match (has_sampler, requested) {
        (false, Mode::Open) => Some(Mode::Open),
        (false, Mode::Closed | Mode::Hidden | Mode::Paused) => None,
        (true, Mode::Closed) => Some(Mode::Hidden),
        (true, mode) => Some(mode),
    }
}

#[cfg(test)]
mod tests {
    use super::{effective_sampler_mode, selects_local_perf};
    use crate::monitor_sampler::Mode;
    use thegn_core::{
        client_scope::HostRelation,
        config::{Config, Scope},
    };

    #[test]
    fn sampler_starts_on_visible_demand_and_parks_across_hide_and_reopen() {
        assert_eq!(effective_sampler_mode(false, Mode::Closed), None);
        assert_eq!(effective_sampler_mode(false, Mode::Hidden), None);
        assert_eq!(effective_sampler_mode(false, Mode::Paused), None);
        assert_eq!(effective_sampler_mode(false, Mode::Open), Some(Mode::Open));

        assert_eq!(effective_sampler_mode(true, Mode::Closed), Some(Mode::Hidden));
        assert_eq!(effective_sampler_mode(true, Mode::Hidden), Some(Mode::Hidden));
        assert_eq!(effective_sampler_mode(true, Mode::Paused), Some(Mode::Paused));
        assert_eq!(effective_sampler_mode(true, Mode::Open), Some(Mode::Open));
    }

    #[test]
    fn local_perf_selection_uses_scope_and_host_relation() {
        let mut config = Config::default();
        assert!(selects_local_perf(&config, HostRelation::Same));
        assert!(!selects_local_perf(&config, HostRelation::Different));
        assert!(!selects_local_perf(&config, HostRelation::Unknown));

        config.client.scope.perf_monitor = Scope::Client;
        assert!(selects_local_perf(&config, HostRelation::Different));

        config.client.scope.perf_monitor = Scope::Both;
        assert!(selects_local_perf(&config, HostRelation::Same));
        assert!(selects_local_perf(&config, HostRelation::Unknown));
        assert!(selects_local_perf(&config, HostRelation::Different));
    }
}
