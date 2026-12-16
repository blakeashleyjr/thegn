//! Client-owned capabilities. Callers provide the relation to the connected host
//! at the point where the capability is used; no capability crosses the control
//! socket boundary.

use termwiz::terminal::TerminalWaker;
use thegn_core::{
    client_scope::{self, HostRelation, Surface, Target},
    config::Config,
};
use thegn_metrics::collect::{frame::MonitorFrame, schedule::Mode};

use crate::monitor_sampler::{Demand, MonitorSampler};

/// Lazily allocated client-local capabilities.
pub(crate) struct ClientCaps {
    waker: Option<TerminalWaker>,
    perf: Option<PerfHandle>,
    #[cfg(test)]
    test_sampler: Option<MonitorSampler>,
}

impl ClientCaps {
    pub(crate) fn new(waker: TerminalWaker) -> Self {
        Self {
            waker: Some(waker),
            perf: None,
            #[cfg(test)]
            test_sampler: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_sampler(sampler: MonitorSampler) -> Self {
        Self {
            waker: None,
            perf: None,
            test_sampler: Some(sampler),
        }
    }

    /// Refresh the perf capability against the current config and host relation.
    /// A same-host server selection shares the in-process sampler; it never
    /// creates a second worker. A not-yet-visible capability stays unallocated.
    pub(crate) fn sync_perf(
        &mut self,
        config: &Config,
        relation: HostRelation,
        requested_mode: Mode,
        demand: Demand,
    ) {
        if !perf_selected_here(config, relation) {
            let retired = if let Some(perf) = self.perf.as_mut() {
                perf.sync(Mode::Closed, demand);
                perf.is_retired()
            } else {
                false
            };
            if retired {
                self.perf = None;
            }
            return;
        }

        let mode = match perf_mode(self.perf.is_some(), requested_mode) {
            Some(mode) => mode,
            None => return,
        };

        if self.perf.is_none() {
            #[cfg(test)]
            let sampler = self.test_sampler.take();
            #[cfg(not(test))]
            let sampler = None;
            let sampler = sampler.or_else(|| self.waker.clone().map(MonitorSampler::new));
            let Some(sampler) = sampler else {
                return;
            };
            self.perf = Some(PerfHandle { sampler });
        }
        let Some(perf) = self.perf.as_mut() else {
            return;
        };
        perf.sync(mode, demand);
    }

    /// The typed performance-sampler handle, when this host owns it.
    pub(crate) fn perf(&mut self) -> Option<&mut PerfHandle> {
        self.perf.as_mut()
    }
}

fn perf_mode(has_handle: bool, requested_mode: Mode) -> Option<Mode> {
    match (has_handle, requested_mode) {
        (false, Mode::Open | Mode::Paused) => Some(requested_mode),
        (false, _) => None,
        (true, Mode::Closed) => Some(Mode::Hidden),
        (true, mode) => Some(mode),
    }
}

fn perf_selected_here(config: &Config, relation: HostRelation) -> bool {
    let target = client_scope::resolve(Surface::PerfMonitor, &config.client.scope, relation);
    matches!(target, Target::Local | Target::Both)
        || (target == Target::Remote && relation == HostRelation::Same)
}

/// UI-only handle for the local performance sampler.
pub(crate) struct PerfHandle {
    sampler: MonitorSampler,
}

impl PerfHandle {
    fn sync(&mut self, mode: Mode, demand: Demand) {
        self.sampler.sync(mode, demand);
    }

    fn is_retired(&mut self) -> bool {
        self.sampler.is_retired()
    }

    pub(crate) fn take_latest(&mut self) -> Option<Box<MonitorFrame>> {
        self.sampler.take_latest()
    }

    pub(crate) fn recycle(&mut self, frame: Box<MonitorFrame>) {
        self.sampler.recycle(frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::{client_scope::HostRelation, config::Scope};

    fn config(scope: Scope) -> Config {
        let mut config = Config::default();
        config.client.scope.perf_monitor = scope;
        config
    }

    #[test]
    fn perf_target_respects_scope_and_host_relation() {
        let cases = [
            (Scope::Client, HostRelation::Same, true),
            (Scope::Client, HostRelation::Unknown, true),
            (Scope::Client, HostRelation::Different, true),
            (Scope::Server, HostRelation::Same, true),
            (Scope::Server, HostRelation::Unknown, false),
            (Scope::Server, HostRelation::Different, false),
            (Scope::Both, HostRelation::Same, true),
            (Scope::Both, HostRelation::Unknown, true),
            (Scope::Both, HostRelation::Different, true),
        ];

        for (scope, relation, expected) in cases {
            assert_eq!(
                perf_selected_here(&config(scope), relation),
                expected,
                "scope={scope:?}, relation={relation:?}"
            );
        }
    }

    #[test]
    fn perf_handle_is_lazy_then_parks_and_reopens() {
        assert_eq!(perf_mode(false, Mode::Closed), None);
        assert_eq!(perf_mode(false, Mode::Hidden), None);
        assert_eq!(perf_mode(false, Mode::Open), Some(Mode::Open));
        assert_eq!(perf_mode(true, Mode::Closed), Some(Mode::Hidden));
        assert_eq!(perf_mode(true, Mode::Hidden), Some(Mode::Hidden));
        assert_eq!(perf_mode(true, Mode::Open), Some(Mode::Open));
    }

    #[test]
    fn remote_only_scope_releases_an_existing_local_selection() {
        let client = config(Scope::Client);
        let server = config(Scope::Server);
        assert!(perf_selected_here(&client, HostRelation::Different));
        assert!(!perf_selected_here(&server, HostRelation::Different));
        assert!(!perf_selected_here(&server, HostRelation::Unknown));
        assert!(perf_selected_here(&server, HostRelation::Same));
    }
}
