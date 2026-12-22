//! Cross-platform system metrics for the thegn masthead + "LOOP" telemetry
//! overlay. Sampled on the host's refresh-ticker thread (never the event loop)
//! and handed over as a [`StatsSnapshot`].
//!
//! Linux reads base CPU/memory/network values directly and uses the shared
//! policy collector for CPU frequency, with `sysinfo` retained for targeted
//! process accounting and the remaining system data. Other
//! platforms use `sysinfo` for CPU/mem/swap/net/disk and components, plus two
//! things sysinfo does not cover:
//! - **GPU** — Linux sysfs (`/sys/class/drm`) + `nvidia-smi`; `None` elsewhere.
//! - **Battery** — native sysfs + adapter `online` flag on Linux,
//!   `starship-battery` on other platforms.
//!
//! sysinfo does no background work; cost is paid only when the host calls
//! [`StatsSampler::sample`], preserving thegn's ~0%-idle invariant.

#[cfg(target_os = "linux")]
mod base_cpu;
#[cfg(target_os = "linux")]
mod base_mem;
#[cfg(target_os = "linux")]
mod base_net;
#[cfg(target_os = "linux")]
mod base_temp;
mod battery;
pub mod collect;
mod coverage;
mod disk_aggregate;
mod gpu;
mod gpu_exec;
mod gpu_monitor;
#[cfg(target_os = "linux")]
mod gpu_nvml;
mod gpu_sysfs;
mod net_kind;
mod net_medium;
mod power_presence;
mod procs;
pub mod procs_fs;
#[cfg(target_os = "linux")]
pub mod procs_linux;
pub mod procs_model;
pub mod procs_parse;
mod sample;
mod thermal;
mod vmstat;

/// Run a helper under the shared bounded runner (deadline, stdout cap, process
/// group kill, guaranteed reap). Errors are human-readable.
pub fn run_command_bounded(
    program: &std::ffi::OsStr,
    args: &[&std::ffi::OsStr],
    deadline: std::time::Duration,
    cap: usize,
) -> Result<Vec<u8>, String> {
    gpu_exec::run_bounded(program, args, deadline, cap).map_err(|e| e.to_string())
}

pub use battery::{read_battery, read_battery_power};
pub use coverage::{
    AbsentReason, Coverage, FamilyReport, MetricFamily, collector_families, coverage,
    coverage_with_collectors,
};
pub use net_kind::{IfaceKind, NetIface};
pub use net_medium::{
    IfaceFact, MediumReason, MediumSelection, NetMedium, select_medium, select_medium_explained,
};
pub use procs::{
    MAX_SCOPES, MIN_INTERVAL as PROC_MIN_INTERVAL, ProcOwner, ProcOwnerSummary, ProcOwnerTotals,
    ProcSample, ProcSampler, ProcSnapshot, ProcSummary, ScopeTotals, UNNAMED_SCOPES,
};
pub use sample::{StatsSampler, SystemInfo, TrackedSpec, probe_net_path};

/// One sampled reading; `None`/empty fields render as absent widgets, so a
/// platform that cannot supply a metric (e.g. temperatures on Windows) simply
/// hides it rather than showing a wrong value.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatsSnapshot {
    /// CPU utilization 0–100 (delta over the sample interval).
    pub cpu_pct: Option<u8>,
    /// Per-core utilization 0–100, in core order. Empty until the first delta
    /// is available.
    pub cpu_cores: Vec<u8>,
    /// Mean CPU frequency in MHz across cores. The lightweight `StatsSampler`
    /// leaves this absent; monitor frequency is available through shared
    /// collectors where supported.
    pub cpu_freq_mhz: Option<u64>,
    /// CPU/package temperature in °C (the hottest CPU-ish sensor).
    pub cpu_temp_c: Option<f32>,
    /// Memory as (used GiB, total GiB); used is total minus available.
    pub mem_gib: Option<(f32, f32)>,
    /// Truly free memory in GiB (MemFree on Linux; excludes reclaimable cache).
    pub mem_free_gib: Option<f32>,
    /// Swap as (used GiB, total GiB). Absent when there is no swap.
    pub swap_gib: Option<(f32, f32)>,
    /// Pages reclaimed **synchronously** (`pgsteal_direct`), per second.
    ///
    /// Direct reclaim is a thread being made to free memory before its own
    /// allocation can proceed — it is the mechanism by which a machine stops
    /// responding, as distinct from swap simply being *occupied*. Swap fullness
    /// is a lagging proxy and can sit comfortably under any threshold while this
    /// is enormous, which is exactly what happened on a box that stalled at 41%
    /// swap. Linux only (`/proc/vmstat`); `None` elsewhere, never `0.0`.
    ///
    /// A RATE, not the raw counter: `pgsteal_direct` is monotonic since boot, so
    /// an absolute value says nothing about now.
    pub reclaim_per_s: Option<f32>,
    /// GPU utilization 0–100 (Linux sysfs / NVIDIA only; absent otherwise).
    pub gpu_pct: Option<u8>,
    /// GPU memory as (used MiB, total MiB). NVIDIA (`nvidia-smi`) and AMD
    /// sysfs (`mem_info_vram_*`); APUs include GTT when available.
    pub gpu_mem_mib: Option<(u64, u64)>,
    /// True when `gpu_mem_mib` is VRAM+GTT on an APU.
    pub gpu_mem_shared: bool,
    /// GPU temperature in °C (absent when unavailable).
    pub gpu_temp_c: Option<f32>,
    /// GPU board power draw in watts (absent when unavailable).
    pub gpu_power_w: Option<f32>,
    /// Network as (rx, tx) bytes/sec summed over physical links; tunnels and
    /// virtual links are excluded to avoid counting VPN traffic twice.
    pub net_bps: Option<(u64, u64)>,
    /// Network as (rx, tx) bytes/sec summed across all non-loopback links.
    pub net_bps_all: Option<(u64, u64)>,
    /// Every non-loopback interface, including idle and down links.
    pub net_ifaces: Vec<NetIface>,
    /// Selected medium for the system network path. Unknown means the path
    /// could not be identified without guessing.
    pub net_medium: NetMedium,
    /// Battery as (percent 0–100, on AC). The bool is "plugged in", not
    /// "actively charging", so a charge-capped battery still reads as on AC.
    /// Absent on desktops / machines without a battery.
    pub battery: Option<(u8, bool)>,
    /// Battery power flow in watts (magnitude; discharging or charging rate).
    /// Absent when the platform exposes no power/current reading.
    pub battery_power_w: Option<f32>,
    /// Estimated seconds to empty (discharging) or to full (charging), computed
    /// from the native energy/charge and power counters. Absent when idle or
    /// unavailable.
    pub battery_eta_secs: Option<u64>,
    /// Static indication that the machine exposes power rails, a platform
    /// profile, or an AC/USB power source. Probed once by the sampler.
    pub power_present: bool,
    /// Free space on the worktrees' filesystem, as a percentage 0–100.
    pub disk_free_pct: Option<u8>,
    /// Worktrees' filesystem capacity as (total bytes, available bytes). Absent
    /// on non-unix targets or a `statvfs` error, exactly like `disk_free_pct`.
    pub disk_bytes: Option<(u64, u64)>,
    /// Physical disk read/write bytes per second. None means unobserved, never zero.
    pub disk_io: Option<(u64, u64)>,
    /// One row per filesystem, shared between fast samples.
    pub disks: std::sync::Arc<[DiskInfo]>,
    /// Temperature sensors as (label, °C). Drives the telemetry thermal row.
    pub temps: Vec<(String, f32)>,
    /// Load average (1, 5, 15 min). `None` on platforms without it (Windows).
    pub load_avg: Option<(f32, f32, f32)>,
    /// System uptime in seconds.
    pub uptime_secs: Option<u64>,
    /// Resident-set size of the thegn (compositor) process itself, in bytes.
    /// Feeds the daemon/status modal's "this process" history graph.
    pub self_rss_bytes: Option<u64>,
    /// CPU utilization of the thegn process (delta over the interval). May
    /// exceed 100 on a multi-threaded burst — it is a per-core sum, not clamped.
    pub self_cpu_pct: Option<f32>,
    /// Resident-set size of the pane-daemon process, in bytes. Absent until the
    /// daemon PID is known (see [`StatsSampler::set_daemon_pid`]).
    pub daemon_rss_bytes: Option<u64>,
    /// CPU utilization of the pane-daemon process (delta over the interval).
    pub daemon_cpu_pct: Option<f32>,
    /// Registered child processes, rolled up per group and sorted heaviest
    /// first — language servers, plugin hosts, watchers.
    ///
    /// Empty is the ordinary zero-language-server case, not an error. These are
    /// the costs that used to appear in no metric at all: on one session the
    /// compositor reported 507 MB while its children held 1,016 MB.
    ///
    /// Pane processes are NOT here. They belong to the user, and they hang off
    /// the pane daemon rather than the compositor, so they are excluded by
    /// process topology rather than by filtering.
    pub children: Vec<ChildGroup>,
}

impl StatsSnapshot {
    /// Total resident memory of all registered children.
    pub fn children_rss_bytes(&self) -> u64 {
        self.children
            .iter()
            .fold(0u64, |a, g| a.saturating_add(g.rss_bytes))
    }

    /// Total CPU of all registered children (per-core sum, so it can exceed 100).
    /// `None` while any group's CPU delta is still priming.
    pub fn children_cpu_pct(&self) -> Option<f32> {
        self.children.iter().map(|g| g.cpu_pct).sum()
    }

    /// How many child processes are accounted for.
    pub fn children_count(&self) -> usize {
        self.children.iter().map(|g| g.count).sum()
    }

    /// thegn's whole resident footprint: compositor + daemon + registered
    /// children. This is the number a user means by "how much RAM is thegn
    /// using", and the one `self_rss_bytes` alone under-reports.
    pub fn total_rss_bytes(&self) -> u64 {
        self.self_rss_bytes
            .unwrap_or(0)
            .saturating_add(self.daemon_rss_bytes.unwrap_or(0))
            .saturating_add(self.children_rss_bytes())
    }
}

/// Registered children of one group, summed.
#[derive(Debug, Clone, PartialEq)]
pub struct ChildGroup {
    /// The group key, e.g. `"lsp"` — `thegn_core::proc_registry`'s `GROUP_*`.
    pub group: String,
    /// How many live processes contributed.
    pub count: usize,
    pub rss_bytes: u64,
    /// Per-core sum across the group, unclamped (same convention as
    /// [`StatsSnapshot::self_cpu_pct`]). `None` until the CPU delta is primed
    /// (the first sample after the tracked set changes or metrics re-enable).
    pub cpu_pct: Option<f32>,
}

/// A mounted disk's snapshot. `read_bps`/`write_bps` are bytes/sec over the
/// sample interval (0 when IO accounting is unavailable on the platform).
#[derive(Debug, Clone, PartialEq)]
pub struct DiskInfo {
    pub name: String,
    pub mount: String,
    pub free_pct: u8,
    pub read_bps: u64,
    pub write_bps: u64,
    pub kind: DiskKind,
    /// Other mounts of the same filesystem/device.
    pub extra_mounts: u32,
}

/// Storage medium, mirrored from sysinfo so consumers needn't depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskKind {
    Hdd,
    Ssd,
    Unknown,
}

/// Capacity of the filesystem containing `path` as `(total bytes, available
/// bytes, free percentage 0–100)`. Walks up to the first existing ancestor so a
/// not-yet-created worktrees dir still reports its parent fs. `None` on a
/// non-unix target or `statvfs` error.
#[cfg(unix)]
pub fn disk_space(path: &std::path::Path) -> Option<(u64, u64, u8)> {
    let mut p = path;
    while !p.exists() {
        let parent = p.parent()?;
        // A relative path's last ancestor is the empty path, which never
        // "exists"; its filesystem is the working directory's.
        if parent.as_os_str().is_empty() {
            return statvfs_space(std::path::Path::new("."));
        }
        p = parent;
    }
    statvfs_space(p)
}

/// [`disk_space`] for exactly `path`, without the ancestor walk: a path that
/// cannot be stat'ed is `None` rather than its parent filesystem's capacity.
#[cfg(unix)]
// The statvfs widenings below are identity conversions on 64-bit Linux
// (fsblkcnt_t/c_ulong are u64 there) but real u32→u64 widenings on macOS —
// clippy only sees the native target, so it calls them useless.
#[allow(clippy::useless_conversion)]
pub(crate) fn statvfs_space(path: &std::path::Path) -> Option<(u64, u64, u8)> {
    let st = nix::sys::statvfs::statvfs(path).ok()?;
    // Widen everything to u64 up front: `fsblkcnt_t` is u32 on macOS (u64 on
    // Linux) while `f_frsize` is c_ulong, so the field types only agree on
    // 64-bit Linux. `Into` is an identity there and lossless on macOS —
    // unlike `as u64`, it can't clippy-warn as an unnecessary cast natively.
    let blocks: u64 = st.blocks().into();
    if blocks == 0 {
        return None;
    }
    // f_bavail = blocks available to unprivileged users (the headroom you'd
    // actually get), which is what "free" should reflect. f_frsize is the
    // fundamental block size the block counts are expressed in.
    let avail_blocks: u64 = st.blocks_available().into();
    let frsize: u64 = st.fragment_size().into();
    let total_bytes = blocks.saturating_mul(frsize);
    let avail_bytes = avail_blocks.saturating_mul(frsize);
    let pct = ((avail_blocks as f64 / blocks as f64) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u8;
    Some((total_bytes, avail_bytes, pct))
}

#[cfg(not(unix))]
pub fn disk_space(_path: &std::path::Path) -> Option<(u64, u64, u8)> {
    // sysinfo's per-disk free % still populates `StatsSnapshot::disks` on
    // Windows; this convenience value is the unix-only statvfs fast path.
    None
}

/// Free space on the filesystem containing `path`, as a percentage (0–100).
/// Thin wrapper over [`disk_space`] for callers that only need the percentage.
pub fn disk_free_pct(path: &std::path::Path) -> Option<u8> {
    disk_space(path).map(|(_, _, pct)| pct)
}

/// Fixed-width (6 char) bytes/sec for the NET widget — stable width so the
/// right-aligned stats block never shifts as numbers grow.
pub fn fmt_rate(bps: u64) -> String {
    // One decimal fits six columns only below 999.95; from there the rounded
    // value gains a fourth integer digit, so drop the decimal instead.
    let scaled = |value: f64, unit: char| {
        if value < 999.95 {
            format!("{value:.1}{unit}")
        } else {
            format!("{value:.0}{unit}")
        }
    };
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    const TIB: u64 = GIB * 1024;
    const PIB: u64 = TIB * 1024;
    const EIB: u64 = PIB * 1024;
    let s = match bps {
        b if b >= EIB => scaled(b as f64 / EIB as f64, 'E'),
        b if b >= PIB => scaled(b as f64 / PIB as f64, 'P'),
        b if b >= TIB => scaled(b as f64 / TIB as f64, 'T'),
        b if b >= GIB => scaled(b as f64 / GIB as f64, 'G'),
        b if b >= MIB => scaled(b as f64 / MIB as f64, 'M'),
        b if b >= KIB => format!("{:.0}K", b as f64 / KIB as f64),
        b => format!("{b}B"),
    };
    format!("{s:>6}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The registry's whole point: a registered child's memory must actually
    /// reach the snapshot. Uses THIS process as a stand-in child — it certainly
    /// exists and certainly has RSS — so the assertion needs no fixture.
    #[test]
    fn a_registered_child_lands_in_the_rollup_and_the_total() {
        let mut s = StatsSampler::new(std::env::temp_dir());
        // A group name that is not one of the real ones, so this can never be
        // confused with a genuine reading.
        s.set_tracked(vec![TrackedSpec {
            pid: std::process::id(),
            group: "test-group".into(),
        }]);
        let _ = s.sample(); // best-effort: primes the CPU delta; sample value irrelevant in test
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        let snap = s.sample();

        let g = snap
            .children
            .iter()
            .find(|g| g.group == "test-group")
            .expect("the registered child is accounted for");
        assert_eq!(g.count, 1);
        assert!(g.rss_bytes > 0, "a live process has resident memory");
        assert_eq!(snap.children_count(), 1);
        assert_eq!(snap.children_rss_bytes(), g.rss_bytes);
        // The headline number must include it — under-reporting the total is
        // the bug this whole seam exists to fix.
        assert!(
            snap.total_rss_bytes() >= g.rss_bytes,
            "total folds in the children"
        );
    }

    /// No language servers, no plugins, no watchers: the ordinary case. The
    /// snapshot must degrade to exactly the old self+daemon shape rather than
    /// reporting an empty group or a zero row.
    #[test]
    fn no_registered_children_reports_nothing_rather_than_zeroes() {
        let mut s = StatsSampler::new(std::env::temp_dir());
        let _ = s.sample(); // best-effort: primes the CPU delta; sample value irrelevant in test
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        let snap = s.sample();
        assert!(snap.children.is_empty());
        assert_eq!(snap.children_rss_bytes(), 0);
        assert_eq!(snap.children_count(), 0);
    }

    #[test]
    fn hidden_process_metrics_skip_targeted_refresh_until_reenabled() {
        let mut sampler = StatsSampler::new(std::env::temp_dir());
        sampler.set_tracked(vec![TrackedSpec {
            pid: std::process::id(),
            group: "test-group".into(),
        }]);
        sampler.set_daemon_pid(Some(std::process::id()));
        sampler.set_process_metrics_enabled(false);

        let hidden = sampler.sample();
        assert!(hidden.self_rss_bytes.is_none());
        assert!(hidden.daemon_rss_bytes.is_none());
        assert!(hidden.children.is_empty());

        sampler.set_process_metrics_enabled(true);
        let visible = sampler.sample();
        assert!(visible.self_rss_bytes.unwrap_or(0) > 0);
        assert!(visible.daemon_rss_bytes.unwrap_or(0) > 0);
        assert!(
            visible
                .children
                .iter()
                .any(|group| group.group == "test-group")
        );
    }

    /// A registration is a hint, not a promise: a handle can outlive a process
    /// that crashed or was killed. A PID the OS no longer knows must contribute
    /// nothing, or the totals would report memory that does not exist.
    #[test]
    fn a_dead_pid_contributes_nothing() {
        let mut s = StatsSampler::new(std::env::temp_dir());
        // PID 0 is never a real user process on any supported platform.
        s.set_tracked(vec![TrackedSpec {
            pid: 0,
            group: "ghost".into(),
        }]);
        let _ = s.sample(); // best-effort: primes the CPU delta; sample value irrelevant in test
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        let snap = s.sample();
        assert!(
            !snap.children.iter().any(|g| g.group == "ghost"),
            "a vanished process must not appear at all"
        );
    }

    #[test]
    fn rate_formatting_is_fixed_width() {
        assert_eq!(fmt_rate(12), "   12B");
        assert_eq!(fmt_rate(2048), "    2K");
        assert_eq!(fmt_rate(3 * 1024 * 1024 / 2), "  1.5M");
        assert_eq!(fmt_rate(3 * 1024 * 1024 * 1024 / 2), "  1.5G");
        for v in [0, 999, 10_240, 5 << 20, 3 << 30] {
            assert_eq!(fmt_rate(v).chars().count(), 6, "{v}");
        }
    }

    /// Just under 1 GiB/s (reachable on 10GbE) the one-decimal MiB form
    /// rounds to `1000.0M`, which overflowed the fixed six columns.
    #[test]
    fn rate_formatting_stays_fixed_width_just_below_the_next_unit() {
        assert_eq!(fmt_rate(999 << 20), "999.0M");
        assert_eq!(fmt_rate(1000 << 20), " 1000M");
        assert_eq!(fmt_rate((1 << 30) - 1), " 1024M");
        assert_eq!(fmt_rate(999 << 30), "999.0G");
        assert_eq!(fmt_rate((1u64 << 30) * 99_995 / 100), "999.9G");
        assert_eq!(fmt_rate((1u64 << 30) * 99_995 / 100 + 1), " 1000G");
        assert_eq!(fmt_rate(1000 << 30), " 1000G");
        assert_eq!(fmt_rate((1u64 << 40) - 1), " 1024G");
        assert_eq!(fmt_rate(1u64 << 40), "  1.0T");
        assert_eq!(fmt_rate(u64::MAX), " 16.0E");
        for v in [
            (1u64 << 20) * 99_995 / 100,
            1000 << 20,
            1023 << 20,
            (1 << 30) - 1,
            1000 << 30,
            1023 << 30,
            (1u64 << 30) * 99_995 / 100,
            (1u64 << 40) - 1,
            1u64 << 40,
            1u64 << 50,
            100_000u64 << 30,
            u64::MAX,
        ] {
            assert_eq!(fmt_rate(v).chars().count(), 6, "{v}");
        }
    }

    /// A relative, not-yet-created disk path (for example a relative
    /// `[stats] disk_path`) walks up to the working directory's filesystem
    /// instead of reporting nothing.
    #[cfg(unix)]
    #[test]
    fn disk_space_of_missing_relative_path_uses_working_directory() {
        let missing = std::path::PathBuf::from(format!(
            "thegn-disk-space-missing-{}-{}/nested",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        assert!(!missing.exists());
        assert_eq!(
            disk_space(missing.as_path()).map(|(total, _, _)| total),
            statvfs_space(std::path::Path::new(".")).map(|(total, _, _)| total)
        );
        assert!(disk_space(missing.as_path()).is_some());
    }

    /// Cross-platform contract: whatever backend compiled in, two samples
    /// (CPU rates need a delta) must yield a well-formed snapshot — never a
    /// panic, never an out-of-range value. This is the per-platform regression
    /// gate that runs under `cargo test` on Linux/macOS/Windows alike.
    #[test]
    fn sample_is_well_formed() {
        let mut s = StatsSampler::new(std::env::temp_dir());
        let _ = s.sample(); // best-effort: primes the CPU delta; sample value irrelevant in test
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        let snap = s.sample();

        if let Some(p) = snap.cpu_pct {
            assert!(p <= 100, "cpu {p}");
        }
        for (i, &c) in snap.cpu_cores.iter().enumerate() {
            assert!(c <= 100, "core {i} = {c}");
        }
        if let Some((u, t)) = snap.mem_gib {
            assert!(t >= 0.0 && u <= t + 0.001, "mem {u}/{t}");
        }
        if let (Some(free), Some((_, total))) = (snap.mem_free_gib, snap.mem_gib) {
            assert!(free <= total + 0.001, "free mem {free}/{total}");
        }
        if let Some((u, t)) = snap.swap_gib {
            assert!(t >= 0.0 && u <= t + 0.001, "swap {u}/{t}");
        }
        if let Some(p) = snap.gpu_pct {
            assert!(p <= 100, "gpu {p}");
        }
        if let Some((p, _)) = snap.battery {
            assert!(p <= 100, "battery {p}");
        }
        if let Some(p) = snap.disk_free_pct {
            assert!(p <= 100, "disk {p}");
        }
        if let Some((total, avail)) = snap.disk_bytes {
            assert!(total > 0, "disk total {total}");
            assert!(avail <= total, "disk avail {avail} > total {total}");
        }
        for d in snap.disks.iter() {
            assert!(d.free_pct <= 100, "disk {} free {}", d.name, d.free_pct);
        }
        for (label, c) in &snap.temps {
            assert!(c.is_finite(), "temp {label} = {c}");
        }
        // The sampler always watches its own PID, so the second reading has a
        // valid RSS and a primed (finite, non-negative) CPU delta.
        assert!(snap.self_rss_bytes.unwrap_or(0) > 0, "self rss");
        if let Some(c) = snap.self_cpu_pct {
            assert!(c.is_finite() && c >= 0.0, "self cpu {c}");
        }
    }

    #[test]
    fn daemon_pid_reprimes_without_panicking() {
        let mut s = StatsSampler::new(std::env::temp_dir());
        // Point at our own PID as a stand-in daemon: it exists, so the field
        // populates; toggling it re-primes the CPU delta cleanly.
        s.set_daemon_pid(Some(std::process::id()));
        let _ = s.sample(); // best-effort: primes the CPU delta; sample value irrelevant in test
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        let snap = s.sample();
        assert!(snap.daemon_rss_bytes.unwrap_or(0) > 0, "daemon rss");
        s.set_daemon_pid(None);
        let snap = s.sample();
        assert!(snap.daemon_rss_bytes.is_none(), "cleared daemon pid");
    }
}

#[cfg(test)]
mod platform_ratchet_tests;
#[cfg(test)]
mod ratchet;
