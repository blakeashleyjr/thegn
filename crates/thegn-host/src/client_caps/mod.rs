//! UI-owned handles for work that belongs to the client host.
//!
//! The module is intentionally private to the host UI. Control handlers and
//! daemon event dispatch must not reach client-local capabilities.

use thegn_core::{
    client_scope::{self, HostRelation, Surface, Target},
    config::ClientScopeConfig,
};
use thegn_metrics::collect::{frame::MonitorFrame, schedule::Mode};

use crate::{monitor_sampler::Demand, monitor_sampler::MonitorSampler};

pub(crate) struct ClientCaps {
    perf: Option<PerfHandle>,
}

impl ClientCaps {
    pub(crate) const fn new() -> Self {
        Self { perf: None }
    }

    /// Update client-local performance sampling for the current policy and UI demand.
    pub(crate) fn sync_perf(
        &mut self,
        waker: &termwiz::terminal::TerminalWaker,
        scopes: &ClientScopeConfig,
        relation: HostRelation,
        mode: Mode,
        demand: Demand,
    ) {
        let target = client_scope::resolve(Surface::PerfMonitor, scopes, relation);
        if !selects_local_perf(target, relation) {
            self.perf = None;
            return;
        }

        // Closed and covered surfaces keep an existing handle parked. A first
        // handle is allocated only after the UI presents visible demand.
        if should_create_perf(target, relation, mode, self.perf.is_some()) {
            self.perf = Some(PerfHandle {
                sampler: MonitorSampler::new(waker.clone()),
            });
        }
        if let Some(perf) = &mut self.perf {
            let mode = if mode == Mode::Closed {
                Mode::Hidden
            } else {
                mode
            };
            perf.sampler.sync(mode, demand);
        }
    }

    /// Access the UI-owned performance sampler, when client placement selected it.
    pub(crate) fn perf(&mut self) -> Option<&mut PerfHandle> {
        self.perf.as_mut()
    }
}

pub(crate) struct PerfHandle {
    sampler: MonitorSampler,
}

impl PerfHandle {
    pub(crate) fn take_latest(&mut self) -> Option<Box<MonitorFrame>> {
        self.sampler.take_latest()
    }

    pub(crate) fn recycle(&mut self, frame: Box<MonitorFrame>) {
        self.sampler.recycle(frame);
    }
}

pub(crate) fn selects_local_perf(target: Target, relation: HostRelation) -> bool {
    matches!(target, Target::Local | Target::Both)
        // A server target on a co-resident connection uses the existing UI
        // sampler route. This avoids starting a second sampler on that host.
        || (target == Target::Remote && relation == HostRelation::Same)
}

pub(crate) fn should_create_perf(
    target: Target,
    relation: HostRelation,
    mode: Mode,
    already_created: bool,
) -> bool {
    !already_created
        && selects_local_perf(target, relation)
        && mode != Mode::Closed
        && mode != Mode::Hidden
}

#[cfg(test)]
mod tests {
    use super::{selects_local_perf, should_create_perf};
    use thegn_core::client_scope::{HostRelation, Target};
    use thegn_metrics::collect::schedule::Mode;

    #[test]
    fn co_resident_server_target_keeps_the_existing_local_route() {
        assert!(selects_local_perf(Target::Remote, HostRelation::Same));
        assert!(!selects_local_perf(Target::Remote, HostRelation::Unknown));
        assert!(!selects_local_perf(Target::Remote, HostRelation::Different));
    }

    #[test]
    fn hidden_demand_does_not_create_perf_handle_but_visible_demand_does() {
        assert!(!should_create_perf(
            Target::Local,
            HostRelation::Same,
            Mode::Hidden,
            false
        ));
        assert!(!should_create_perf(
            Target::Local,
            HostRelation::Same,
            Mode::Closed,
            false
        ));
        assert!(should_create_perf(
            Target::Local,
            HostRelation::Same,
            Mode::Open,
            false
        ));
        assert!(!should_create_perf(
            Target::Local,
            HostRelation::Same,
            Mode::Open,
            true
        ));
    }
}
