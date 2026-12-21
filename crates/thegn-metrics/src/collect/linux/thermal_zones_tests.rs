use super::*;
use std::collections::HashMap;

#[derive(Default)]
struct FakeFs {
    dirs: Vec<PathBuf>,
    files: HashMap<PathBuf, Vec<u8>>,
    identities: HashMap<PathBuf, (u64, u64)>,
    opens: Vec<PathBuf>,
    read_paths: Vec<PathBuf>,
    identity_reads: usize,
}
impl ThermalFs for FakeFs {
    type Handle = PathBuf;
    fn list(&mut self, path: &Path) -> io::Result<Vec<PathBuf>> {
        Ok(self
            .dirs
            .iter()
            .filter(|entry| entry.parent() == Some(path))
            .cloned()
            .collect())
    }
    fn entry_identity(&mut self, path: &Path) -> io::Result<(u64, u64)> {
        use std::hash::{Hash, Hasher};
        self.identity_reads += 1;
        if let Some(identity) = self.identities.get(path) {
            return Ok(*identity);
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        path.hash(&mut hasher);
        Ok((0, hasher.finish()))
    }
    fn canonical(&mut self, path: &Path) -> io::Result<PathBuf> {
        self.files
            .get(path)
            .map(|_| path.to_owned())
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }
    fn read_small(&mut self, path: &Path, buffer: &mut [u8]) -> io::Result<usize> {
        self.read_paths.push(path.to_owned());
        let bytes = self.files.get(path).ok_or(io::ErrorKind::NotFound)?;
        let len = bytes.len().min(buffer.len());
        buffer[..len].copy_from_slice(&bytes[..len]);
        Ok(len)
    }
    fn open(&mut self, path: &Path) -> io::Result<Self::Handle> {
        self.opens.push(path.to_owned());
        self.files
            .contains_key(path)
            .then(|| path.to_owned())
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }
    fn pread(&mut self, handle: &Self::Handle, buffer: &mut [u8]) -> io::Result<usize> {
        self.read_small(handle, buffer)
    }
}

fn put(fs: &mut FakeFs, path: PathBuf, value: &str) {
    fs.files.insert(path, value.as_bytes().to_vec());
}

fn fixture() -> (FakeFs, PathBuf) {
    let root = PathBuf::from("/fake-sys");
    let base = root.join("class/thermal");
    let mut fs = FakeFs::default();
    for (name, zone_type, temperature, trip_kind, trip_temp, hyst) in [
        (
            "thermal_zone0",
            "acpitz",
            "48000\n",
            "passive",
            "70000\n",
            "2000\n",
        ),
        (
            "thermal_zone1",
            "x86_pkg_temp",
            "62000\n",
            "critical",
            "95000\n",
            "3000\n",
        ),
    ] {
        let zone = base.join(name);
        fs.dirs.push(zone.clone());
        put(&mut fs, zone.join("type"), &format!("{zone_type}\n"));
        put(&mut fs, zone.join("policy"), "step_wise\n");
        put(&mut fs, zone.join("mode"), "enabled\n");
        put(&mut fs, zone.join("temp"), temperature);
        put(
            &mut fs,
            zone.join("trip_point_0_type"),
            &format!("{trip_kind}\n"),
        );
        put(&mut fs, zone.join("trip_point_0_temp"), trip_temp);
        put(&mut fs, zone.join("trip_point_0_hyst"), hyst);
    }
    for (index, kind, state) in [
        (0, "Processor", "1\n"),
        (1, "Processor", "0\n"),
        (2, "Fan", "2\n"),
    ] {
        let device = base.join(format!("cooling_device{index}"));
        fs.dirs.push(device.clone());
        put(&mut fs, device.join("type"), &format!("{kind}\n"));
        put(&mut fs, device.join("max_state"), "4\n");
        put(&mut fs, device.join("cur_state"), state);
    }
    (fs, root)
}

#[test]
fn discovery_skips_acpitz_temp_and_sample_parses_trips_and_cooling_aggregate() {
    let (fs, root) = fixture();
    let mut collector = ThermalZoneCollector::with_fs(fs, &root);
    assert_eq!(collector.discover(&Env::default()), Health::Ok);
    assert!(
        !collector
            .fs
            .opens
            .contains(&root.join("class/thermal/thermal_zone0/temp"))
    );
    assert!(
        collector
            .fs
            .opens
            .contains(&root.join("class/thermal/thermal_zone1/temp"))
    );
    collector.fs.read_paths.clear();
    assert_eq!(collector.cadence(), Cadence::Every(5));

    let mut frame = MonitorFrame::default();
    collector
        .sample(
            &TickCtx {
                tick: 5,
                now_ms: 5_000,
            },
            &mut frame,
        )
        .unwrap();
    let part = &frame.parts.thermal_zone;
    assert!(
        !collector
            .fs
            .read_paths
            .contains(&root.join("class/thermal/thermal_zone0/temp"))
    );
    assert!(
        collector
            .fs
            .read_paths
            .contains(&root.join("class/thermal/thermal_zone1/temp"))
    );
    assert_eq!(part.zones.len(), 2);
    assert_eq!(part.zones[0].temp_c, None);
    assert_eq!(part.zones[0].policy.as_deref(), Some("step_wise"));
    assert_eq!(part.zones[0].mode.as_deref(), Some("enabled"));
    assert_eq!(part.zones[0].trips[0].temp_c, Some(70.0));
    assert_eq!(part.zones[0].trips[0].hyst_c, Some(2.0));
    assert_eq!(
        part.zones[0].trips[0].kind,
        crate::collect::model::thermal_zone::TripKind::Passive
    );
    assert_eq!(part.zones[1].temp_c, Some(62.0));
    assert_eq!(part.zones[1].trips[0].temp_c, Some(95.0));
    assert_eq!(part.zones[1].trips[0].hyst_c, Some(3.0));
    assert_eq!(
        part.zones[1].trips[0].kind,
        crate::collect::model::thermal_zone::TripKind::Critical
    );
    assert_eq!(
        part.cooling,
        [
            CoolingAggregate {
                kind: "Fan".to_owned(),
                engaged: 1,
                total: 1
            },
            CoolingAggregate {
                kind: "Processor".to_owned(),
                engaged: 1,
                total: 2
            },
        ]
    );
}

#[test]
fn changed_zone_count_triggers_rediscovery() {
    let (fs, root) = fixture();
    let mut collector = ThermalZoneCollector::with_fs(fs, &root);
    collector.discover(&Env::default());
    collector
        .fs
        .dirs
        .retain(|path| path.file_name().is_none_or(|name| name != "thermal_zone0"));
    let mut frame = MonitorFrame::default();
    sample_minute(&mut collector, &mut frame);
    assert_eq!(frame.parts.thermal_zone.zones.len(), 1);
    assert_eq!(frame.parts.thermal_zone.zones[0].zone_type, "x86_pkg_temp");
}

fn sample_minute(collector: &mut ThermalZoneCollector<FakeFs>, frame: &mut MonitorFrame) {
    for tick in (5..=60).step_by(5) {
        collector
            .sample(
                &TickCtx {
                    tick,
                    now_ms: tick * 1_000,
                },
                frame,
            )
            .unwrap();
    }
}

#[test]
fn rediscovery_reads_each_zone_directory_identity_once() {
    let (fs, root) = fixture();
    let mut collector = ThermalZoneCollector::with_fs(fs, &root);
    collector.discover(&Env::default());
    collector.fs.identity_reads = 0;
    collector.discover(&Env::default());
    // Five fingerprint entries, two old zone identities and two new ones.
    assert_eq!(collector.fs.identity_reads, 9);
}

#[test]
fn hot_added_cooling_device_triggers_rediscovery() {
    let (fs, root) = fixture();
    let mut collector = ThermalZoneCollector::with_fs(fs, &root);
    collector.discover(&Env::default());
    // Same zone count; one more fan appears.
    let device = root.join("class/thermal/cooling_device3");
    collector.fs.dirs.push(device.clone());
    put(&mut collector.fs, device.join("type"), "Fan\n");
    put(&mut collector.fs, device.join("max_state"), "4\n");
    put(&mut collector.fs, device.join("cur_state"), "0\n");
    let mut frame = MonitorFrame::default();
    let zone_temp = root.join("class/thermal/thermal_zone1/temp");
    put(&mut collector.fs, zone_temp, "96000\n");
    collector
        .sample(
            &TickCtx {
                tick: 5,
                now_ms: 5_000,
            },
            &mut frame,
        )
        .unwrap();
    assert_eq!(frame.parts.thermal_zone.zones[1].alarm_events, 1);
    put(
        &mut collector.fs,
        root.join("class/thermal/thermal_zone1/temp"),
        "62000\n",
    );
    sample_minute(&mut collector, &mut frame);
    assert_eq!(frame.parts.thermal_zone.zones[1].alarm_events, 1);
    assert_eq!(
        frame.parts.thermal_zone.cooling[0],
        CoolingAggregate {
            kind: "Fan".to_owned(),
            engaged: 1,
            total: 2
        }
    );
}

#[test]
fn replaced_zone_with_same_name_triggers_rediscovery() {
    let (fs, root) = fixture();
    let mut collector = ThermalZoneCollector::with_fs(fs, &root);
    collector.discover(&Env::default());
    let zone = root.join("class/thermal/thermal_zone1");
    collector.fs.identities.insert(zone.clone(), (0, 991));
    put(&mut collector.fs, zone.join("type"), "iwlwifi\n");
    put(&mut collector.fs, zone.join("temp"), "41000\n");
    let mut frame = MonitorFrame::default();
    sample_minute(&mut collector, &mut frame);
    assert_eq!(frame.parts.thermal_zone.zones[1].zone_type, "iwlwifi");
    assert_eq!(frame.parts.thermal_zone.zones[1].temp_c, Some(41.0));
}

#[test]
fn replaced_zone_with_same_count_triggers_rediscovery() {
    let (fs, root) = fixture();
    let mut collector = ThermalZoneCollector::with_fs(fs, &root);
    collector.discover(&Env::default());
    let base = root.join("class/thermal");
    collector
        .fs
        .dirs
        .retain(|path| path.file_name().is_none_or(|name| name != "thermal_zone1"));
    let zone = base.join("thermal_zone2");
    collector.fs.dirs.push(zone.clone());
    put(&mut collector.fs, zone.join("type"), "iwlwifi\n");
    put(&mut collector.fs, zone.join("temp"), "41000\n");
    let mut frame = MonitorFrame::default();
    sample_minute(&mut collector, &mut frame);
    let types: Vec<&str> = frame
        .parts
        .thermal_zone
        .zones
        .iter()
        .map(|zone| zone.zone_type.as_str())
        .collect();
    assert_eq!(types, ["acpitz", "iwlwifi"]);
    assert_eq!(frame.parts.thermal_zone.zones[1].temp_c, Some(41.0));
}

#[test]
fn failed_second_temperature_read_clears_the_previous_sample() {
    let (fs, root) = fixture();
    let mut collector = ThermalZoneCollector::with_fs(fs, &root);
    collector.discover(&Env::default());
    let mut frame = MonitorFrame::default();
    let ctx = TickCtx {
        tick: 5,
        now_ms: 5_000,
    };
    collector.sample(&ctx, &mut frame).unwrap();
    assert_eq!(frame.parts.thermal_zone.zones.len(), 2);
    assert_eq!(frame.parts.thermal_zone.zones[1].temp_c, Some(62.0));

    collector
        .fs
        .files
        .remove(&root.join("class/thermal/thermal_zone1/temp"));
    collector.sample(&ctx, &mut frame).unwrap();
    assert_eq!(frame.parts.thermal_zone.zones.len(), 2);
    assert_eq!(frame.parts.thermal_zone.zones[1].temp_c, None);
}

#[test]
fn device_less_zones_of_the_same_type_get_enumeration_ordinals() {
    let (mut fs, root) = fixture();
    let zone = root.join("class/thermal/thermal_zone2");
    fs.dirs.push(zone.clone());
    put(&mut fs, zone.join("type"), "x86_pkg_temp\n");
    put(&mut fs, zone.join("temp"), "63000\n");

    let mut collector = ThermalZoneCollector::with_fs(fs, &root);
    collector.discover(&Env::default());
    let mut frame = MonitorFrame::default();
    collector
        .sample(
            &TickCtx {
                tick: 5,
                now_ms: 5_000,
            },
            &mut frame,
        )
        .unwrap();
    let zones = &frame.parts.thermal_zone.zones;
    assert_eq!(zones.len(), 3);
    assert_eq!(zones[1].key, "x86_pkg_temp:/unknown#0");
    assert_eq!(zones[2].key, "x86_pkg_temp:/unknown#1");
    assert_ne!(zones[1].key, zones[2].key);
}

#[test]
fn sample_after_close_rediscovers_zones() {
    let (fs, root) = fixture();
    let mut collector = ThermalZoneCollector::with_fs(fs, &root);
    collector.discover(&Env::default());
    collector.close();
    let mut frame = MonitorFrame::default();
    collector
        .sample(
            &TickCtx {
                tick: 5,
                now_ms: 5_000,
            },
            &mut frame,
        )
        .unwrap();
    assert_eq!(frame.parts.thermal_zone.zones.len(), 2);
}

#[test]
fn device_key_path_removes_thermal_zone_index() {
    assert_eq!(
        index_free_device_path(Path::new("devices/platform/thermal_zone4")),
        "/devices/platform/thermal_zone"
    );
}
