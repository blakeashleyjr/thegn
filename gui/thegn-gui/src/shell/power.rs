//! Battery probe: tells the loop when the machine goes onto or off battery, so
//! the pacer can down-clock ([`thegn_gfx::FramePacer::set_on_battery`]).
//!
//! Linux asks UPower (`OnBattery`, system D-Bus) and falls back to polling
//! `/sys/class/power_supply`. All of it runs on its own thread; the event loop
//! only receives [`super::UserEvent::OnBattery`] when the value changes.
//!
//! TODO(battery): IOPowerSources on macOS and `navigator.getBattery` on web,
//! behind the same `PowerSource` trait.

#[cfg(target_os = "linux")]
pub(crate) use linux::spawn_battery_probe;

/// Something that can say whether the machine runs on battery.
/// `None` = unknown or no battery (a desktop): the pacer is left alone.
#[cfg(any(target_os = "linux", test))]
pub(crate) trait PowerSource {
    fn on_battery(&mut self) -> Option<bool>;
}

/// Turns readings into change events. Starts at "not on battery", which is the
/// pacer's default, so a first reading of `Some(false)` or `None` emits nothing.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default)]
pub(crate) struct BatteryWatch {
    last: bool,
}

#[cfg(any(target_os = "linux", test))]
impl BatteryWatch {
    /// `Some(new)` only when a known reading differs from the last one.
    /// `None` readings never emit and never change state.
    pub(crate) fn observe(&mut self, reading: Option<bool>) -> Option<bool> {
        let new = reading.filter(|&on| on != self.last)?;
        self.last = new;
        Some(new)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use futures::StreamExt;
    use winit::event_loop::EventLoopProxy;
    use zbus::names::InterfaceName;

    use super::{BatteryWatch, PowerSource};
    use crate::shell::UserEvent;

    const UPOWER: &str = "org.freedesktop.UPower";
    const UPOWER_PATH: &str = "/org/freedesktop/UPower";
    const ON_BATTERY: &str = "OnBattery";
    // mechanism: fallback cadence without UPower; only affects how soon frames down-clock.
    const SYSFS_POLL: Duration = Duration::from_secs(30);

    /// Reads the kernel's power-supply class.
    pub(super) struct SysfsSource {
        root: PathBuf,
    }

    impl SysfsSource {
        fn new() -> Self {
            Self::with_root(PathBuf::from("/sys/class/power_supply"))
        }

        pub(super) fn with_root(root: PathBuf) -> Self {
            Self { root }
        }
    }

    fn attr(supply: &Path, name: &str) -> Option<String> {
        std::fs::read_to_string(supply.join(name))
            .ok()
            .map(|value| value.trim().to_string())
    }

    impl PowerSource for SysfsSource {
        fn on_battery(&mut self) -> Option<bool> {
            // Any discharging system battery counts, even while another one (a
            // dock battery) charges: erring towards a lower frame rate is cheap.
            let mut result = None;
            for entry in std::fs::read_dir(&self.root).ok()?.flatten() {
                let supply = entry.path();
                if attr(&supply, "type").as_deref() != Some("Battery") {
                    continue;
                }
                // Mice and other peripherals report `scope` = `Device`.
                if supply.join("scope").exists()
                    && attr(&supply, "scope").as_deref() != Some("System")
                {
                    continue;
                }
                let Some(status) = attr(&supply, "status") else {
                    continue;
                };
                if status == "Discharging" {
                    return Some(true);
                }
                result = Some(false);
            }
            result
        }
    }

    /// Send a change to the loop; `false` once the loop is gone.
    fn send(proxy: &EventLoopProxy<UserEvent>, change: Option<bool>) -> bool {
        change.is_none_or(|on| proxy.send_event(UserEvent::OnBattery(on)).is_ok())
    }

    /// Follow UPower's `OnBattery`. `Ok` means the event loop is gone; `Err`
    /// means UPower cannot be used (any more). `known` is set after a reading.
    async fn upower(
        proxy: &EventLoopProxy<UserEvent>,
        watch: &mut BatteryWatch,
        known: &mut bool,
    ) -> zbus::Result<()> {
        let conn = zbus::Connection::system().await?;
        let props = zbus::fdo::PropertiesProxy::builder(&conn)
            .destination(UPOWER)?
            .path(UPOWER_PATH)?
            .build()
            .await?;
        // Subscribe before the first read so no change falls between them.
        let mut changes = props.receive_properties_changed().await?;
        let value = props
            .get(InterfaceName::from_static_str_unchecked(UPOWER), ON_BATTERY)
            .await?;
        let on = bool::try_from(value)?;
        *known = true;
        if !send(proxy, watch.observe(Some(on))) {
            return Ok(());
        }
        while let Some(signal) = changes.next().await {
            let Ok(args) = signal.args() else {
                continue;
            };
            if args.interface_name().as_str() != UPOWER {
                continue;
            }
            let reading = args
                .changed_properties()
                .get(ON_BATTERY)
                .and_then(|value| value.downcast_ref::<bool>().ok());
            if !send(proxy, watch.observe(reading)) {
                return Ok(());
            }
        }
        Err(zbus::Error::Failure("signal stream ended".into()))
    }

    /// Poll `source` until the loop is gone. A machine with no battery that
    /// never had a reading returns at once, leaving no idle wakeups.
    fn poll_source(
        source: &mut dyn PowerSource,
        proxy: &EventLoopProxy<UserEvent>,
        watch: &mut BatteryWatch,
        mut known: bool,
    ) {
        loop {
            let reading = source.on_battery();
            known |= reading.is_some();
            if !known || !send(proxy, watch.observe(reading)) {
                return;
            }
            std::thread::sleep(SYSFS_POLL);
        }
    }

    /// Start the `thegn-gui-power` thread.
    pub(crate) fn spawn_battery_probe(proxy: EventLoopProxy<UserEvent>) {
        if let Err(error) = std::thread::Builder::new()
            .name("thegn-gui-power".into())
            .spawn(move || {
                let mut watch = BatteryWatch::default();
                let mut known = false;
                // The runtime is dropped before the fallback starts polling.
                let followed = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())
                    .and_then(|runtime| {
                        runtime
                            .block_on(upower(&proxy, &mut watch, &mut known))
                            .map_err(|e| e.to_string())
                    });
                if let Err(e) = followed {
                    log::debug!(
                        "battery probe: UPower unavailable ({e}); polling /sys/class/power_supply"
                    );
                    poll_source(&mut SysfsSource::new(), &proxy, &mut watch, known);
                }
            })
        {
            log::error!("could not start the battery probe: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_gfx::FramePacer;

    struct FakeSource(Option<bool>);

    impl PowerSource for FakeSource {
        fn on_battery(&mut self) -> Option<bool> {
            self.0
        }
    }

    /// One probe reading applied the way the shell's `user_event` applies it.
    fn step(
        src: &mut dyn PowerSource,
        watch: &mut BatteryWatch,
        pacer: &mut FramePacer,
    ) -> Option<bool> {
        let change = watch.observe(src.on_battery());
        if let Some(on) = change {
            pacer.set_on_battery(on);
        }
        change
    }

    fn fast_pacer() -> FramePacer {
        let mut pacer = FramePacer::default();
        pacer.set_refresh_millihertz(Some(144_000));
        pacer
    }

    #[test]
    fn flipping_the_source_changes_the_interval() {
        let mut pacer = fast_pacer();
        let fast = pacer.output_interval();
        let mut watch = BatteryWatch::default();
        let mut src = FakeSource(Some(true));
        assert_eq!(step(&mut src, &mut watch, &mut pacer), Some(true));
        assert!(pacer.output_interval() > fast);
        assert_eq!(step(&mut src, &mut watch, &mut pacer), None);
        src.0 = Some(false);
        assert_eq!(step(&mut src, &mut watch, &mut pacer), Some(false));
        assert_eq!(pacer.output_interval(), fast);
    }

    #[test]
    fn no_probe_changes_nothing() {
        let mut pacer = fast_pacer();
        let fast = pacer.output_interval();
        let mut watch = BatteryWatch::default();
        let mut src = FakeSource(None);
        for _ in 0..3 {
            assert_eq!(step(&mut src, &mut watch, &mut pacer), None);
        }
        assert_eq!(pacer.output_interval(), fast);
    }

    #[test]
    fn first_false_reading_is_silent() {
        assert_eq!(BatteryWatch::default().observe(Some(false)), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sysfs_reads_system_battery_only() {
        /// Removes the fixture tree even when an assert fails.
        struct TempTree(std::path::PathBuf);
        impl Drop for TempTree {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).ok();
            }
        }

        let tree = TempTree(
            std::env::temp_dir().join(format!("thegn-gui-power-{}", std::process::id())),
        );
        let base = &tree.0;
        let read = |case: &str, entry: &str, attrs: &[(&str, &str)]| {
            let root = base.join(case);
            let supply = root.join(entry);
            std::fs::create_dir_all(&supply).expect("supply dir");
            for (name, value) in attrs {
                std::fs::write(supply.join(name), format!("{value}\n")).expect("attribute");
            }
            linux::SysfsSource::with_root(root).on_battery()
        };

        let discharging = [("type", "Battery"), ("status", "Discharging")];
        assert_eq!(read("discharging", "BAT0", &discharging), Some(true));
        let charging = [("type", "Battery"), ("status", "Charging")];
        assert_eq!(read("charging", "BAT0", &charging), Some(false));
        let mouse = [
            ("type", "Battery"),
            ("scope", "Device"),
            ("status", "Discharging"),
        ];
        assert_eq!(read("mouse", "hid-mouse", &mouse), None);
        assert_eq!(read("mains", "AC", &[("type", "Mains")]), None);
        assert_eq!(
            linux::SysfsSource::with_root(base.join("missing")).on_battery(),
            None
        );
    }
}
