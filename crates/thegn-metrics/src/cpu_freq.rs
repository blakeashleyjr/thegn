//! CPU frequency sampling. Linux keeps the sysfs files open and reads them on
//! the slow tier; other platforms use sysinfo's frequency refresh.

use std::path::Path;

use sysinfo::CpuRefreshKind;

/// Parse a sysfs CPU frequency, expressed in kHz.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_khz(bytes: &[u8]) -> Option<u64> {
    crate::collect::parse::cpufreq::parse_khz(bytes)
}

/// Return the mean frequency in MHz from kHz readings.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn mean_mhz(khz: &[u64]) -> Option<u64> {
    crate::collect::model::cpu_freq::mean_mhz(khz)
}

/// Configure sysinfo without opening per-core frequency files on Linux.
pub(crate) fn cpu_refresh_kind() -> CpuRefreshKind {
    #[cfg(target_os = "linux")]
    {
        CpuRefreshKind::nothing().with_usage()
    }
    #[cfg(not(target_os = "linux"))]
    {
        CpuRefreshKind::nothing().with_usage().with_frequency()
    }
}

/// A slow-tier CPU frequency reader.
pub(crate) struct CpuFreqProbe {
    #[cfg(target_os = "linux")]
    root: std::path::PathBuf,
    #[cfg(target_os = "linux")]
    files: Vec<(u32, std::fs::File)>,
    #[cfg(target_os = "linux")]
    buffer: [u8; 64],
    /// `<root>/online`, held so a hotplugged CPU triggers rediscovery.
    #[cfg(target_os = "linux")]
    online: Option<std::fs::File>,
    #[cfg(target_os = "linux")]
    online_raw: Vec<u8>,
}

/// Open each CPU's preferred frequency file, in CPU index order.
#[cfg(target_os = "linux")]
fn open_frequency_files(root: &Path) -> Vec<(u32, std::fs::File)> {
    let mut cpus = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            let suffix = name.strip_prefix("cpu")?;
            if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let index = suffix.parse::<u32>().ok()?;
            let path = entry.path().join("cpufreq");
            let file = std::fs::File::open(path.join("cpuinfo_avg_freq"))
                .or_else(|_| std::fs::File::open(path.join("scaling_cur_freq")))
                .ok()?;
            Some((index, file))
        })
        .collect::<Vec<_>>();
    cpus.sort_by_key(|(index, _)| *index);
    cpus
}

/// Read the whole online cpulist from a held descriptor.
#[cfg(target_os = "linux")]
fn read_online(file: &std::fs::File) -> Option<Vec<u8>> {
    use std::os::unix::fs::FileExt;

    let mut raw = Vec::new();
    let mut chunk = [0_u8; 256];
    loop {
        let count = file.read_at(&mut chunk, raw.len() as u64).ok()?;
        if count == 0 {
            return Some(raw);
        }
        raw.extend_from_slice(&chunk[..count]);
        if raw.len() > 64 * 1024 {
            return None;
        }
    }
}

/// Count CPUs in the kernel's comma-separated online cpulist.
#[cfg(target_os = "linux")]
fn online_cpu_ids(raw: &[u8]) -> Option<Vec<u32>> {
    let text = std::str::from_utf8(raw).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    text.split(',').try_fold(Vec::new(), |mut cpus, item| {
        let mut bounds = item.split('-');
        let first = bounds.next()?.parse::<u32>().ok()?;
        let last = bounds.next().map_or(Some(first), |last| last.parse::<u32>().ok())?;
        if bounds.next().is_some() || last < first || last - first > 65_536 {
            return None;
        }
        cpus.extend(first..=last);
        Some(cpus)
    })
}

impl CpuFreqProbe {
    /// Discover each CPU's preferred frequency file, in CPU index order. The
    /// set is rediscovered whenever `<root>/online` changes (CPU hotplug).
    pub(crate) fn discover(
        #[cfg(target_os = "linux")] root: &Path,
        #[cfg(not(target_os = "linux"))] _root: &Path,
    ) -> Self {
        #[cfg(target_os = "linux")]
        {
            // Without an online list (non-hotplug kernels, fixtures) the file
            // set stays as discovered.
            let online_path = root.join("online");
            let online = match std::fs::File::open(&online_path) {
                Ok(file) => Some(file),
                Err(error) => {
                    tracing::trace!(
                        target: "thegn::metrics::cpu",
                        path = %online_path.display(),
                        %error,
                        "could not open CPU online list; using discovered CPU files"
                    );
                    None
                }
            };
            let online_raw = online.as_ref().and_then(read_online).unwrap_or_default();
            Self {
                root: root.to_path_buf(),
                files: open_frequency_files(root),
                buffer: [0; 64],
                online,
                online_raw,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {}
        }
    }

    /// Reopen the per-CPU files when the online CPU set changed since the
    /// last discovery, so CPUs onlined after construction join the mean.
    #[cfg(target_os = "linux")]
    fn refresh_online(&mut self) {
        let Some(raw) = self.online.as_ref().and_then(read_online) else {
            return;
        };
        let incomplete = online_cpu_ids(&raw).is_some_and(|cpus| {
            cpus.iter()
                .any(|cpu| !self.files.iter().any(|(index, _)| index == cpu))
        });
        if raw != self.online_raw || incomplete {
            self.online_raw = raw;
            self.files = open_frequency_files(&self.root);
        }
    }

    /// Read the current mean frequency in MHz. Linux preads the held sysfs
    /// descriptors; other platforms refresh and read sysinfo's CPU values.
    pub(crate) fn read_mhz(
        &mut self,
        #[cfg(target_os = "linux")] _sys: &mut sysinfo::System,
        #[cfg(not(target_os = "linux"))] sys: &mut sysinfo::System,
    ) -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::FileExt;

            self.refresh_online();
            let mut readings = Vec::with_capacity(self.files.len());
            for (_, file) in &self.files {
                self.buffer.fill(0);
                let count = match file.read_at(&mut self.buffer, 0) {
                    Ok(count) => count,
                    Err(_) => continue,
                };
                if let Some(value) = parse_khz(&self.buffer[..count]) {
                    readings.push(value);
                }
            }
            mean_mhz(&readings)
        }
        #[cfg(not(target_os = "linux"))]
        {
            sys.refresh_cpu_frequency();
            let frequencies = sys
                .cpus()
                .iter()
                .map(|cpu| cpu.frequency())
                .filter(|frequency| *frequency > 0)
                .collect::<Vec<_>>();
            if frequencies.is_empty() {
                None
            } else {
                Some(frequencies.iter().sum::<u64>() / frequencies.len() as u64)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{mean_mhz, parse_khz};

    #[test]
    fn parse_khz_handles_valid_and_invalid_sysfs_values() {
        assert_eq!(parse_khz(b"1237661\n"), Some(1_237_661));
        assert_eq!(parse_khz(b" \t1237661\r\n"), Some(1_237_661));
        assert_eq!(parse_khz(b""), None);
        assert_eq!(parse_khz(b"abc"), None);
        assert_eq!(parse_khz(b"0"), None);
    }

    #[test]
    fn mean_mhz_returns_none_for_no_readings() {
        assert_eq!(mean_mhz(&[]), None);
        assert_eq!(mean_mhz(&[1_000_000, 2_000_000]), Some(1500));
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use crate::cpu_freq::CpuFreqProbe;
        use std::fs;
        use std::path::Path;
        use tempfile::tempdir;

        fn cpu(root: &Path, index: u32, avg: Option<&str>, scaling: Option<&str>) {
            let cpufreq = root.join(format!("cpu{index}")).join("cpufreq");
            fs::create_dir_all(&cpufreq).unwrap();
            if let Some(value) = avg {
                fs::write(cpufreq.join("cpuinfo_avg_freq"), value).unwrap();
            }
            if let Some(value) = scaling {
                fs::write(cpufreq.join("scaling_cur_freq"), value).unwrap();
            }
        }

        fn read(root: &Path) -> Option<u64> {
            let mut probe = CpuFreqProbe::discover(root);
            let mut sys = sysinfo::System::new().expect("initialize frequency test system");
            probe.read_mhz(&mut sys)
        }

        #[test]
        fn separate_fixture_trees_produce_their_own_exact_means() {
            let first = tempdir().unwrap();
            cpu(first.path(), 0, Some("1000000\n"), None);
            cpu(first.path(), 1, Some("2000000\n"), None);
            cpu(first.path(), 2, Some("3000000\n"), None);
            cpu(first.path(), 3, Some("4000000\n"), None);

            let second = tempdir().unwrap();
            cpu(second.path(), 0, Some("2000000\n"), None);
            cpu(second.path(), 1, Some("4000000\n"), None);
            cpu(second.path(), 2, Some("6000000\n"), None);
            cpu(second.path(), 3, Some("8000000\n"), None);

            assert_eq!(read(first.path()), Some(2500));
            assert_eq!(read(second.path()), Some(5000));
        }

        #[test]
        fn held_files_are_reread_after_in_place_frequency_changes() {
            let root = tempdir().unwrap();
            cpu(root.path(), 0, Some("1000000\n"), None);
            cpu(root.path(), 1, Some("1000000\n"), None);
            let mut probe = CpuFreqProbe::discover(root.path());
            let mut sys = sysinfo::System::new().expect("initialize frequency test system");
            assert_eq!(probe.read_mhz(&mut sys), Some(1000));

            fs::write(
                root.path().join("cpu0/cpufreq/cpuinfo_avg_freq"),
                "3000000\n",
            )
            .unwrap();
            fs::write(
                root.path().join("cpu1/cpufreq/cpuinfo_avg_freq"),
                "3000000\n",
            )
            .unwrap();
            assert_eq!(probe.read_mhz(&mut sys), Some(3000));
        }

        #[test]
        fn prefers_average_frequency_and_falls_back_to_scaling_frequency() {
            let root = tempdir().unwrap();
            cpu(root.path(), 0, Some("2200000\n"), Some("900000\n"));
            cpu(root.path(), 1, None, Some("1800000\n"));
            assert_eq!(read(root.path()), Some(2000));
        }

        #[test]
        fn cpu_onlined_after_discovery_joins_the_mean() {
            let root = tempdir().unwrap();
            fs::write(root.path().join("online"), "0\n").unwrap();
            cpu(root.path(), 0, Some("1000000\n"), None);
            // cpu1 is offline: its directory exists but cpufreq is absent.
            fs::create_dir(root.path().join("cpu1")).unwrap();
            let mut probe = CpuFreqProbe::discover(root.path());
            let mut sys = sysinfo::System::new().expect("initialize frequency test system");
            assert_eq!(probe.read_mhz(&mut sys), Some(1000));

            cpu(root.path(), 1, Some("3000000\n"), None);
            fs::write(root.path().join("online"), "0-1\n").unwrap();
            assert_eq!(probe.read_mhz(&mut sys), Some(2000));
        }

        #[test]
        fn incomplete_scan_retries_when_frequency_file_appears_for_same_online_set() {
            let root = tempdir().unwrap();
            fs::write(root.path().join("online"), "0-1\n").unwrap();
            cpu(root.path(), 0, Some("1000000\n"), None);
            fs::create_dir(root.path().join("cpu1")).unwrap();
            let mut probe = CpuFreqProbe::discover(root.path());
            let mut sys = sysinfo::System::new().expect("initialize frequency test system");
            assert_eq!(probe.read_mhz(&mut sys), Some(1000));

            cpu(root.path(), 1, Some("3000000\n"), None);
            assert_eq!(probe.read_mhz(&mut sys), Some(2000));
        }

        #[test]
        fn absent_and_zero_frequency_sources_are_unobserved() {
            let root = tempdir().unwrap();
            fs::create_dir(root.path().join("cpu0")).unwrap();
            cpu(root.path(), 1, Some("0\n"), None);
            assert_eq!(read(root.path()), None);

            let empty = tempdir().unwrap();
            assert_eq!(read(empty.path()), None);
        }
    }
}
