//! Thermal-zone readings and static trip metadata.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TripKind {
    Passive,
    Active,
    Hot,
    Critical,
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThermalTrip {
    pub index: u16,
    pub kind: TripKind,
    pub temp_c: Option<f32>,
    pub hyst_c: Option<f32>,
}

#[derive(Debug, PartialEq)]
pub struct ThermalZone {
    /// Stable across kernel zone renumbering when the device path is stable.
    pub key: String,
    pub zone_type: String,
    pub device: String,
    pub policy: Option<String>,
    pub mode: Option<String>,
    pub temp_c: Option<f32>,
    pub trips: Vec<ThermalTrip>,
    pub alias: bool,
    pub alarm_events: u64,
}

fn clone_option_string(slot: &mut Option<String>, source: Option<&str>) {
    match source {
        Some(source) => match slot.as_mut() {
            Some(target) => {
                target.clear();
                target.push_str(source);
            }
            None => *slot = Some(source.to_owned()),
        },
        None => *slot = None,
    }
}

impl Clone for ThermalZone {
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            zone_type: self.zone_type.clone(),
            device: self.device.clone(),
            policy: self.policy.clone(),
            mode: self.mode.clone(),
            temp_c: self.temp_c,
            trips: self.trips.clone(),
            alias: self.alias,
            alarm_events: self.alarm_events,
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.key.clone_from(&source.key);
        self.zone_type.clone_from(&source.zone_type);
        self.device.clone_from(&source.device);
        clone_option_string(&mut self.policy, source.policy.as_deref());
        clone_option_string(&mut self.mode, source.mode.as_deref());
        self.temp_c = source.temp_c;
        self.trips.clone_from(&source.trips);
        self.alias = source.alias;
        self.alarm_events = source.alarm_events;
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct CoolingAggregate {
    pub kind: String,
    pub engaged: u16,
    pub total: u16,
}

impl Clone for CoolingAggregate {
    fn clone(&self) -> Self {
        Self {
            kind: self.kind.clone(),
            engaged: self.engaged,
            total: self.total,
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.kind.clone_from(&source.kind);
        self.engaged = source.engaged;
        self.total = source.total;
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct ThermalZonePart {
    pub zones: Vec<ThermalZone>,
    pub cooling: Vec<CoolingAggregate>,
    pub reads: u32,
    pub held_fds: u16,
}

impl Clone for ThermalZonePart {
    fn clone(&self) -> Self {
        Self {
            zones: self.zones.clone(),
            cooling: self.cooling.clone(),
            reads: self.reads,
            held_fds: self.held_fds,
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.zones.clone_from(&source.zones);
        self.cooling.clone_from(&source.cooling);
        self.reads = source.reads;
        self.held_fds = source.held_fds;
    }
}

impl crate::collect::frame::Part for ThermalZonePart {
    fn clear(&mut self) {
        self.zones.clear();
        self.cooling.clear();
        self.reads = 0;
        self.held_fds = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::{CoolingAggregate, ThermalTrip, ThermalZone, ThermalZonePart, TripKind};

    fn zone() -> ThermalZone {
        ThermalZone {
            key: "k".to_owned(),
            zone_type: "x86_pkg_temp".to_owned(),
            device: "/devices/x".to_owned(),
            policy: Some("step_wise".to_owned()),
            mode: Some("enabled".to_owned()),
            temp_c: Some(50.0),
            trips: vec![ThermalTrip {
                index: 0,
                kind: TripKind::Critical,
                temp_c: Some(95.0),
                hyst_c: Some(2.0),
            }],
            alias: false,
            alarm_events: 3,
        }
    }

    #[test]
    fn clone_from_reuses_zone_trip_cooling_and_part_capacities() {
        let source = ThermalZonePart {
            zones: vec![zone()],
            cooling: vec![CoolingAggregate {
                kind: "Fan".to_owned(),
                engaged: 1,
                total: 2,
            }],
            reads: 4,
            held_fds: 2,
        };
        let mut destination = source.clone();
        destination.zones.reserve(8);
        destination.zones[0].key.reserve(32);
        destination.zones[0].zone_type.reserve(32);
        destination.zones[0].device.reserve(32);
        destination.zones[0]
            .policy
            .as_mut()
            .expect("policy")
            .reserve(32);
        destination.zones[0]
            .mode
            .as_mut()
            .expect("mode")
            .reserve(32);
        destination.zones[0].trips.reserve(8);
        destination.cooling.reserve(8);
        destination.cooling[0].kind.reserve(32);
        let zones_capacity = destination.zones.capacity();
        let key_capacity = destination.zones[0].key.capacity();
        let zone_type_capacity = destination.zones[0].zone_type.capacity();
        let device_capacity = destination.zones[0].device.capacity();
        let policy_capacity = destination.zones[0]
            .policy
            .as_ref()
            .expect("policy")
            .capacity();
        let mode_capacity = destination.zones[0].mode.as_ref().expect("mode").capacity();
        let trips_capacity = destination.zones[0].trips.capacity();
        let cooling_capacity = destination.cooling.capacity();
        let kind_capacity = destination.cooling[0].kind.capacity();
        destination.clone_from(&source);
        assert_eq!(destination, source);
        assert_eq!(destination.zones.capacity(), zones_capacity);
        assert_eq!(destination.zones[0].key.capacity(), key_capacity);
        assert_eq!(
            destination.zones[0].zone_type.capacity(),
            zone_type_capacity
        );
        assert_eq!(destination.zones[0].device.capacity(), device_capacity);
        assert_eq!(
            destination.zones[0]
                .policy
                .as_ref()
                .expect("policy")
                .capacity(),
            policy_capacity
        );
        assert_eq!(
            destination.zones[0].mode.as_ref().expect("mode").capacity(),
            mode_capacity
        );
        assert_eq!(destination.zones[0].trips.capacity(), trips_capacity);
        assert_eq!(destination.cooling.capacity(), cooling_capacity);
        assert_eq!(destination.cooling[0].kind.capacity(), kind_capacity);
    }
}
