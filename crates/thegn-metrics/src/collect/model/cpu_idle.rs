//! Per-CPU cpuidle state metadata and residency percentages.

use std::sync::Arc;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CpuIdleState {
    pub index: u8,
    pub name: Option<Arc<str>>,
    pub latency_us: Option<u64>,
    pub disabled: Option<bool>,
    pub residency_pct: Option<f32>,
}

#[derive(Debug, Default, PartialEq)]
pub struct CpuIdleCore {
    pub cpu: u16,
    pub states: Vec<CpuIdleState>,
    pub c0_pct: Option<f32>,
}

impl Clone for CpuIdleCore {
    fn clone(&self) -> Self {
        Self {
            cpu: self.cpu,
            states: self.states.clone(),
            c0_pct: self.c0_pct,
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.cpu = source.cpu;
        self.states.clone_from(&source.states);
        self.c0_pct = source.c0_pct;
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct CpuIdlePart {
    pub cores: Vec<CpuIdleCore>,
}

impl Clone for CpuIdlePart {
    fn clone(&self) -> Self {
        Self {
            cores: self.cores.clone(),
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.cores.clone_from(&source.cores);
    }
}

impl crate::collect::frame::Part for CpuIdlePart {
    fn clear(&mut self) {
        self.cores.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{CpuIdleCore, CpuIdlePart, CpuIdleState};
    use std::sync::Arc;

    #[test]
    fn clone_from_reuses_core_and_state_capacities() {
        let source = CpuIdlePart {
            cores: vec![CpuIdleCore {
                cpu: 0,
                states: vec![CpuIdleState {
                    index: 0,
                    name: Some(Arc::from("C0")),
                    latency_us: Some(1),
                    disabled: Some(false),
                    residency_pct: Some(99.5),
                }],
                c0_pct: Some(99.5),
            }],
        };
        let mut destination = source.clone();
        destination.cores.reserve(8);
        destination.cores[0].states.reserve(8);
        let cores_capacity = destination.cores.capacity();
        let states_capacity = destination.cores[0].states.capacity();
        destination.clone_from(&source);
        assert_eq!(destination, source);
        assert_eq!(destination.cores.capacity(), cores_capacity);
        assert_eq!(destination.cores[0].states.capacity(), states_capacity);
    }
}
