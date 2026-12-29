//! Shared Linux cpufreq policy and power-state reader.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::procfile::ProcFile;
use crate::collect::frame::MonitorFrame;
use crate::collect::health::{Absent, Health};
use crate::collect::model::cpu_policy::{CoreClass, CpuPolicy, CpuSet, FreqSource, PowerPolicy};
use crate::collect::parse::cpufreq::{
    parse_capacity, parse_cpu_list, parse_flag, parse_khz, parse_token, parse_token_list, parse_u32,
};
use crate::collect::policy::cpu_topology::{CoreType, CpuClassInput, classify_core_types};
use crate::collect::schedule::Cadence;
use crate::collect::{CollectError, Collector, CollectorId, TickCtx, env::Env};

const FD_CAP: usize = 256;

trait AttrRead: Send {
    fn read(&mut self) -> io::Result<&[u8]>;
    fn needs_reopen(&self) -> bool {
        false
    }
}
impl AttrRead for ProcFile {
    fn read(&mut self) -> io::Result<&[u8]> {
        self.read_all()
    }
    fn needs_reopen(&self) -> bool {
        ProcFile::needs_reopen(self)
    }
}

struct Attr {
    path: Option<PathBuf>,
    reader: Option<Box<dyn AttrRead>>,
    /// The last open attempt failed with something other than `NotFound`
    /// (typically `EACCES` on a root-only attribute).
    open_failed: bool,
}
impl Attr {
    fn open(path: PathBuf, held: &mut usize, cap: usize) -> Self {
        Self::open_with_missing(path, held, cap, false)
    }
    /// Open a current-frequency attribute while retaining its path if it is
    /// missing, so a later sample can recover when the sysfs file appears.
    fn open_recoverable(path: PathBuf, held: &mut usize, cap: usize) -> Self {
        Self::open_with_missing(path, held, cap, true)
    }
    fn open_with_missing(
        path: PathBuf,
        held: &mut usize,
        cap: usize,
        retain_missing: bool,
    ) -> Self {
        if !path.exists() {
            return Self {
                path: retain_missing.then_some(path),
                reader: None,
                open_failed: false,
            };
        }
        let (path, reader, open_failed) = if *held < cap {
            match ProcFile::open(&path) {
                Ok(file) => {
                    *held += 1;
                    (Some(path), Some(Box::new(file) as Box<dyn AttrRead>), false)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    (retain_missing.then_some(path), None, false)
                }
                Err(_) => (Some(path), None, true),
            }
        } else {
            (Some(path), None, false)
        };
        Self {
            path,
            reader,
            open_failed,
        }
    }
    /// Release this attribute's held descriptor, if any.
    fn release(&mut self, held: &mut usize) {
        if self.reader.take().is_some() {
            *held = (*held).saturating_sub(1);
        }
    }
    fn read_with<R>(
        &mut self,
        held: &mut usize,
        cap: usize,
        reopen: bool,
        parse: impl FnOnce(&[u8]) -> Option<R>,
    ) -> Option<R> {
        if reopen
            && self
                .reader
                .as_ref()
                .is_some_and(|reader| reader.needs_reopen())
        {
            self.reader = None;
            *held = (*held).saturating_sub(1);
        }
        if let Some(reader) = self.reader.as_mut() {
            let bytes = reader.read().ok()?;
            return parse(bytes);
        }
        let path = self.path.as_ref()?;
        let mut file = match ProcFile::open(path) {
            Ok(file) => file,
            Err(error) => {
                self.open_failed = error.kind() != io::ErrorKind::NotFound;
                return None;
            }
        };
        self.open_failed = false;
        if *held < cap {
            self.reader = Some(Box::new(file));
            *held += 1;
            let reader = self.reader.as_mut()?;
            let bytes = reader.read().ok()?;
            return parse(bytes);
        }
        let bytes = file.read_all().ok()?;
        parse(bytes)
    }
}
struct PolicyFiles {
    policy: CpuPolicy,
    cur: Attr,
    /// `scaling_cur_freq` while `cur` is `cpuinfo_avg_freq`.
    cur_fallback: Option<PathBuf>,
    /// An average-frequency path to retry after switching to scaling frequency.
    cur_avg: Option<PathBuf>,
    scaling_min: Attr,
    scaling_max: Attr,
    governor: Attr,
    epp: Attr,
    boost: Attr,
    rank: Attr,
}
struct PowerFiles {
    boost: Option<Attr>,
    no_turbo: Option<Attr>,
    profile: Option<Attr>,
}

pub struct CpuFreqCollector {
    root: PathBuf,
    policies: Vec<PolicyFiles>,
    power_files: Option<PowerFiles>,
    power: PowerPolicy,
    held: usize,
    cap: usize,
    last_slow: Option<u64>,
}
impl CpuFreqCollector {
    pub fn new(root: PathBuf) -> Self {
        Self::with_cap(root, FD_CAP)
    }
    fn with_cap(root: PathBuf, cap: usize) -> Self {
        Self {
            root,
            policies: Vec::new(),
            power_files: None,
            power: PowerPolicy::default(),
            held: 0,
            cap,
            last_slow: None,
        }
    }
    pub fn held_count(&self) -> usize {
        self.held
    }
    fn sys(&self, path: &str) -> PathBuf {
        self.root.join("sys").join(path)
    }
    fn proc_sys(&self, path: &str) -> PathBuf {
        self.root.join("proc/sys").join(path)
    }
    fn dynamic(&mut self, path: PathBuf) -> Attr {
        Attr::open(path, &mut self.held, self.cap)
    }
    /// Read a static Intel hybrid cpu list (`cpu_core`/`cpu_atom`); missing or
    /// invalid lists are `None`.
    fn intel_list(&self, pmu: &str) -> Option<CpuSet> {
        let bytes = read_static(self.sys(&format!("devices/{pmu}/cpus")))?;
        let mut set = CpuSet::default();
        parse_cpu_list(&bytes, &mut set).then_some(set)
    }
    /// Fill `capacity` and `core_class` for every policy. Each attribute is read
    /// once and closed (no held descriptor). Classification delegates to the
    /// shared `classify_core_types` (the same answer the per-CPU topology
    /// `core_type` gives), fed each policy's first CPU: Intel
    /// `cpu_core`/`cpu_atom` membership wins over `cpu_capacity`; otherwise the
    /// maximum capacity is `Performance`, the minimum `Efficiency`, and anything
    /// between (or a missing/invalid input) is `Unknown`.
    fn classify_core_classes(&self, policies: &mut [(CpuPolicy, PathBuf)]) {
        let core = self.intel_list("cpu_core");
        let atom = self.intel_list("cpu_atom");
        for (policy, _) in policies.iter_mut() {
            let cpu = first_cpu(policy);
            policy.capacity =
                read_static(self.sys(&format!("devices/system/cpu/cpu{cpu}/cpu_capacity")))
                    .as_deref()
                    .and_then(parse_capacity);
        }
        let inputs: Vec<(u16, CpuClassInput)> = policies
            .iter()
            .enumerate()
            .map(|(index, (policy, _))| {
                let cpu = first_cpu(policy);
                (
                    index as u16,
                    CpuClassInput {
                        intel_core: core.is_some_and(|set| set.contains(cpu)),
                        intel_atom: atom.is_some_and(|set| set.contains(cpu)),
                        arm_capacity: policy.capacity.map(u32::from),
                        ..CpuClassInput::default()
                    },
                )
            })
            .collect();
        for ((policy, _), (_, kind)) in policies.iter_mut().zip(classify_core_types(&inputs)) {
            policy.core_class = match kind {
                CoreType::Performance => CoreClass::Performance,
                CoreType::Efficiency => CoreClass::Efficiency,
                CoreType::Uniform => CoreClass::Unknown,
            };
        }
    }
}

pub fn slow_due(last: Option<u64>, tick: u64) -> bool {
    last.is_none_or(|previous| tick.saturating_sub(previous) >= 5)
}

impl Collector for CpuFreqCollector {
    fn id(&self) -> CollectorId {
        CollectorId::CpuFreq
    }
    fn cadence(&self) -> Cadence {
        Cadence::Every(1)
    }
    fn discover(&mut self, _env: &Env) -> Health {
        self.close();
        self.policies.clear();
        self.power = PowerPolicy::default();
        self.last_slow = None;
        let base = self.sys("devices/system/cpu/cpufreq");
        let mut dirs = match fs::read_dir(&base) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let name = entry.file_name();
                    let text = name.to_str()?;
                    let number = text.strip_prefix("policy")?.parse::<u16>().ok()?;
                    Some((number, entry.path()))
                })
                .collect::<Vec<_>>(),
            Err(_) => Vec::new(),
        };
        dirs.sort_by_key(|(number, _)| *number);
        let mut first_epp_choices = None;
        let mut policy_dirs = Vec::with_capacity(dirs.len());
        for (number, path) in dirs {
            let mut policy = CpuPolicy {
                policy: number,
                ..CpuPolicy::default()
            };
            if let Some(bytes) = read_static(path.join("related_cpus")) {
                parse_cpu_list(&bytes, &mut policy.cpus);
            }
            policy.hw_min_khz = read_static(path.join("cpuinfo_min_freq"))
                .as_deref()
                .and_then(parse_khz);
            policy.hw_max_khz = read_static(path.join("cpuinfo_max_freq"))
                .as_deref()
                .and_then(parse_khz);
            policy.driver = read_static(path.join("scaling_driver"))
                .as_deref()
                .and_then(parse_token);
            policy.highest_perf = read_static(path.join("amd_pstate_highest_perf"))
                .as_deref()
                .and_then(parse_u32);
            if policy.highest_perf.is_none() {
                let cpu = first_cpu(&policy);
                policy.highest_perf = read_static(self.sys(&format!(
                    "devices/system/cpu/cpu{cpu}/acpi_cppc/highest_perf"
                )))
                .as_deref()
                .and_then(parse_u32);
            }
            if first_epp_choices.is_none() {
                first_epp_choices =
                    read_static(path.join("energy_performance_available_preferences"))
                        .map(|b| parse_token_list(&b));
            }
            policy_dirs.push((policy, path));
        }
        self.classify_core_classes(&mut policy_dirs);
        // Current frequency is sampled every tick, so reserve held descriptors for
        // every policy before allocating the slower attributes.
        let mut policy_attrs = Vec::with_capacity(policy_dirs.len());
        for (policy, path) in policy_dirs {
            let avg = path.join("cpuinfo_avg_freq");
            let scaling_cur = path.join("scaling_cur_freq");
            let (cur_path, mut source, mut cur_fallback) = if avg.exists() {
                (avg, FreqSource::Avg, Some(scaling_cur))
            } else {
                (scaling_cur, FreqSource::Scaling, None)
            };
            let mut cur_avg = None;
            let mut cur = Attr::open_recoverable(cur_path, &mut self.held, self.cap);
            // `cpuinfo_avg_freq` is usually root-only: hold scaling frequency
            // instead of retrying the average every tick. Keep its path so a
            // later slow pass can recover if the open failure was transient.
            if cur.open_failed
                && let Some(scaling_cur) = cur_fallback.take()
            {
                cur_avg = cur.path.take();
                cur = Attr::open_recoverable(scaling_cur, &mut self.held, self.cap);
                source = FreqSource::Scaling;
            }
            policy_attrs.push((policy, path, cur, source, cur_fallback, cur_avg));
        }
        for (policy, path, cur, source, cur_fallback, cur_avg) in policy_attrs {
            let scaling_min = self.dynamic(path.join("scaling_min_freq"));
            let scaling_max = self.dynamic(path.join("scaling_max_freq"));
            let governor = self.dynamic(path.join("scaling_governor"));
            let epp = self.dynamic(path.join("energy_performance_preference"));
            let boost = self.dynamic(path.join("boost"));
            let rank = self.dynamic(path.join("amd_pstate_prefcore_ranking"));
            let mut files = PolicyFiles {
                policy,
                cur,
                cur_fallback,
                cur_avg,
                scaling_min,
                scaling_max,
                governor,
                epp,
                boost,
                rank,
            };
            // Record the preferred source; sampling falls back to scaling frequency if avg fails.
            files.policy.cur_source = Some(source);
            self.policies.push(files);
        }
        let profile_path = self.sys("firmware/acpi/platform_profile");
        let profile_choices = read_static(self.sys("firmware/acpi/platform_profile_choices"))
            .map(|b| parse_token_list(&b))
            .unwrap_or_default();
        let status_static = read_static(self.sys("devices/system/cpu/amd_pstate/status"))
            .as_deref()
            .and_then(parse_token);
        let prefcore_static = read_static(self.sys("devices/system/cpu/amd_pstate/prefcore"))
            .as_deref()
            .and_then(parse_flag);
        let itmt_static = read_static(self.proc_sys("kernel/sched_itmt_enabled"))
            .as_deref()
            .and_then(parse_flag);
        let boost_path = base.join("boost");
        let no_turbo_path = self.sys("devices/system/cpu/intel_pstate/no_turbo");
        let profile = profile_path.exists().then(|| self.dynamic(profile_path));
        let boost = boost_path.exists().then(|| self.dynamic(boost_path));
        let no_turbo =
            (boost.is_none() && no_turbo_path.exists()).then(|| self.dynamic(no_turbo_path));
        self.power = PowerPolicy {
            amd_pstate_status: status_static,
            amd_prefcore: prefcore_static,
            platform_profile_choices: profile_choices,
            epp_choices: first_epp_choices.unwrap_or_default(),
            itmt: itmt_static,
            ..PowerPolicy::default()
        };
        self.power_files = Some(PowerFiles {
            boost,
            no_turbo,
            profile,
        });
        if self.policies.is_empty()
            && self
                .power_files
                .as_ref()
                .is_none_or(|files| files.profile.is_none())
        {
            Health::Absent(Absent::NoHardware)
        } else {
            Health::Ok
        }
    }
    fn sample(&mut self, ctx: &TickCtx, frame: &mut MonitorFrame) -> Result<(), CollectError> {
        // Policy directories can be added after CPU hotplug, and some drivers
        // create their frequency files after the online CPU list stabilizes.
        // Periodic discovery catches both without relying on an online-list
        // change event.
        if ctx.tick != 0 && ctx.tick.is_multiple_of(5) {
            self.discover(&Env::default());
        }
        let slow = slow_due(self.last_slow, ctx.tick);
        if slow {
            self.last_slow = Some(ctx.tick);
        }
        for files in &mut self.policies {
            if slow && let Some(avg_path) = files.cur_avg.as_ref() {
                let avg = Attr::open_recoverable(avg_path.clone(), &mut self.held, self.cap);
                if avg.reader.is_some() {
                    let scaling_path = files.cur.path.take();
                    files.cur.release(&mut self.held);
                    files.cur = avg;
                    files.cur_fallback = scaling_path;
                    files.cur_avg = None;
                }
            }
            let mut cur = files
                .cur
                .read_with(&mut self.held, self.cap, slow, parse_khz);
            if files.cur.open_failed
                && let Some(scaling_cur) = files.cur_fallback.take()
            {
                files.cur_avg = files.cur.path.take();
                files.cur.release(&mut self.held);
                files.cur = Attr::open_recoverable(scaling_cur, &mut self.held, self.cap);
                cur = files
                    .cur
                    .read_with(&mut self.held, self.cap, slow, parse_khz);
            }
            let mut cur_source = cur.map(|_| {
                if files.cur_fallback.is_some() {
                    FreqSource::Avg
                } else {
                    FreqSource::Scaling
                }
            });
            if cur.is_none()
                && files.cur_fallback.is_some()
                && let Some(path) = files.cur_fallback.as_ref()
            {
                cur = ProcFile::open(path)
                    .ok()
                    .and_then(|mut file| file.read_all().ok().and_then(parse_khz));
                if cur.is_some() {
                    cur_source = Some(FreqSource::Scaling);
                }
            }
            files.policy.cur_khz = cur;
            files.policy.cur_source = cur_source;
            if slow {
                files.policy.scaling_min_khz =
                    files
                        .scaling_min
                        .read_with(&mut self.held, self.cap, true, parse_khz);
                files.policy.scaling_max_khz =
                    files
                        .scaling_max
                        .read_with(&mut self.held, self.cap, true, parse_khz);
                files.policy.governor =
                    files
                        .governor
                        .read_with(&mut self.held, self.cap, true, parse_token);
                files.policy.epp = files
                    .epp
                    .read_with(&mut self.held, self.cap, true, parse_token);
                files.policy.boost =
                    files
                        .boost
                        .read_with(&mut self.held, self.cap, true, parse_flag);
                files.policy.prefcore_rank =
                    files
                        .rank
                        .read_with(&mut self.held, self.cap, true, parse_u32);
            }
        }
        if slow && let Some(power) = &mut self.power_files {
            let boost = power
                .boost
                .as_mut()
                .and_then(|attr| attr.read_with(&mut self.held, self.cap, true, parse_flag));
            let no_turbo = power
                .no_turbo
                .as_mut()
                .and_then(|attr| attr.read_with(&mut self.held, self.cap, true, parse_flag));
            self.power.boost = boost.or_else(|| no_turbo.map(|disabled| !disabled));
            self.power.platform_profile = power
                .profile
                .as_mut()
                .and_then(|attr| attr.read_with(&mut self.held, self.cap, true, parse_token));
        }
        let part = &mut frame.parts.cpu_freq;
        part.policies.clear();
        part.policies
            .extend(self.policies.iter().map(|files| files.policy));
        part.power = self.power;
        frame.sampled.insert(CollectorId::CpuFreq);
        Ok(())
    }
    fn close(&mut self) {
        self.policies.clear();
        self.power_files = None;
        self.held = 0;
    }
}

/// The cpu a policy's static per-cpu attributes are read from: its first
/// related cpu, or the policy number when `related_cpus` was unreadable.
fn first_cpu(policy: &CpuPolicy) -> u32 {
    policy.cpus.first().unwrap_or(u32::from(policy.policy))
}

fn read_static(path: impl AsRef<Path>) -> Option<Vec<u8>> {
    fs::read(path).ok()
}

#[cfg(test)]
mod tests {
    use super::{AttrRead, CpuFreqCollector, slow_due};
    use crate::collect::model::cpu_policy::CoreClass;
    use crate::collect::{
        Collector,
        env::Env,
        health::{Absent, Health},
    };
    use std::fs;
    use std::io;
    fn policy(root: &std::path::Path, n: u16, cpus: &str, max: &str) {
        let dir = root
            .join("sys/devices/system/cpu/cpufreq")
            .join(format!("policy{n}"));
        fs::create_dir_all(&dir).unwrap();
        for (name, value) in [
            ("related_cpus", cpus),
            ("cpuinfo_min_freq", "400000"),
            ("cpuinfo_max_freq", max),
            ("cpuinfo_avg_freq", "1200000"),
            ("scaling_min_freq", "400000"),
            ("scaling_max_freq", max),
            ("scaling_governor", "schedutil"),
            ("scaling_driver", "amd-pstate-epp"),
            ("energy_performance_preference", "balance_performance"),
            (
                "energy_performance_available_preferences",
                "performance balance_performance powersave",
            ),
            ("boost", "1"),
            ("amd_pstate_prefcore_ranking", "120"),
        ] {
            fs::write(dir.join(name), value).unwrap();
        }
    }
    #[test]
    fn synthetic_policies_are_discovered_and_sampled() {
        let root = crate::collect::linux::private_tempdir();
        for number in 0..24_u16 {
            let high = (0..4).contains(&number) || (12..16).contains(&number);
            policy(
                root.path(),
                number,
                &number.to_string(),
                if high { "5100000" } else { "3300000" },
            );
            if high {
                fs::write(
                    root.path().join(format!(
                        "sys/devices/system/cpu/cpufreq/policy{number}/amd_pstate_prefcore_ranking"
                    )),
                    "200",
                )
                .unwrap();
            }
        }
        let acpi = root.path().join("sys/firmware/acpi");
        fs::create_dir_all(&acpi).unwrap();
        fs::write(acpi.join("platform_profile"), "balanced").unwrap();
        fs::write(
            acpi.join("platform_profile_choices"),
            "low-power balanced performance",
        )
        .unwrap();
        fs::write(
            root.path().join("sys/devices/system/cpu/cpufreq/boost"),
            "1",
        )
        .unwrap();
        let amd = root.path().join("sys/devices/system/cpu/amd_pstate");
        fs::create_dir_all(&amd).unwrap();
        fs::write(amd.join("status"), "active").unwrap();
        fs::write(amd.join("prefcore"), "1").unwrap();
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        assert_eq!(collector.discover(&Env::default()), Health::Ok);
        let mut frame = crate::collect::frame::MonitorFrame::default();
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.policies.len(), 24);
        assert_eq!(frame.parts.cpu_freq.policies[0].policy, 0);
        assert_eq!(frame.parts.cpu_freq.policies[0].hw_max_khz, Some(5_100_000));
        assert_eq!(frame.parts.cpu_freq.policies[0].prefcore_rank, Some(200));
        assert_eq!(frame.parts.cpu_freq.policies[4].hw_max_khz, Some(3_300_000));
        assert_eq!(frame.parts.cpu_freq.policies[4].prefcore_rank, Some(120));
        assert_eq!(frame.parts.cpu_freq.power.boost, Some(true));
        assert_eq!(
            frame
                .parts
                .cpu_freq
                .power
                .platform_profile
                .unwrap()
                .as_str(),
            "balanced"
        );
        assert_eq!(frame.parts.cpu_freq.power.platform_profile_choices.len(), 3);
        assert_eq!(frame.parts.cpu_freq.power.epp_choices.len(), 3);
        assert_eq!(
            frame
                .parts
                .cpu_freq
                .power
                .amd_pstate_status
                .unwrap()
                .as_str(),
            "active"
        );
        assert_eq!(frame.parts.cpu_freq.power.amd_prefcore, Some(true));
        assert!(frame.sampled.contains(crate::collect::CollectorId::CpuFreq));
        assert!(!frame.parts.cpu_freq.any_capped());
        collector.close();
        assert_eq!(collector.held_count(), 0);
    }
    #[test]
    fn no_hardware_is_absent_and_platform_profile_alone_is_supported() {
        let root = crate::collect::linux::private_tempdir();
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        assert_eq!(
            collector.discover(&Env::default()),
            Health::Absent(Absent::NoHardware)
        );
        let mut frame = crate::collect::frame::MonitorFrame::default();
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        assert!(frame.parts.cpu_freq.policies.is_empty());
        fs::create_dir_all(root.path().join("sys/firmware/acpi")).unwrap();
        fs::write(
            root.path().join("sys/firmware/acpi/platform_profile"),
            "balanced",
        )
        .unwrap();
        assert_eq!(collector.discover(&Env::default()), Health::Ok);
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        assert_eq!(
            frame
                .parts
                .cpu_freq
                .power
                .platform_profile
                .unwrap()
                .as_str(),
            "balanced"
        );
    }

    #[test]
    fn intel_hybrid_uses_policy_classes_and_inverts_no_turbo() {
        let root = crate::collect::linux::private_tempdir();
        for number in 0..16_u16 {
            policy(
                root.path(),
                number,
                &number.to_string(),
                if number < 8 { "5400000" } else { "4300000" },
            );
        }
        let base = root.path().join("sys/devices/system/cpu/cpufreq");
        for number in 0..16_u16 {
            fs::write(
                base.join(format!("policy{number}/scaling_driver")),
                "intel_pstate",
            )
            .unwrap();
            fs::remove_file(base.join(format!("policy{number}/amd_pstate_prefcore_ranking")))
                .unwrap();
        }
        let intel = root.path().join("sys/devices/system/cpu/intel_pstate");
        fs::create_dir_all(&intel).unwrap();
        fs::write(intel.join("no_turbo"), "0").unwrap();
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        collector.discover(&Env::default());
        let mut frame = crate::collect::frame::MonitorFrame::default();
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.policies.len(), 16);
        assert_eq!(frame.parts.cpu_freq.policies[0].hw_max_khz, Some(5_400_000));
        assert_eq!(frame.parts.cpu_freq.policies[8].hw_max_khz, Some(4_300_000));
        assert_eq!(
            frame.parts.cpu_freq.policies[0].driver.unwrap().as_str(),
            "intel_pstate"
        );
        assert_eq!(frame.parts.cpu_freq.power.boost, Some(true));
        assert_eq!(frame.parts.cpu_freq.policies[0].prefcore_rank, None);
        assert_eq!(frame.parts.cpu_freq.policies[0].highest_perf, None);
        fs::write(intel.join("no_turbo"), "1").unwrap();
        collector
            .sample(&crate::collect::TickCtx { tick: 5, now_ms: 5 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.power.boost, Some(false));
    }

    fn discovered(root: &std::path::Path) -> crate::collect::frame::MonitorFrame {
        let mut collector = CpuFreqCollector::new(root.to_path_buf());
        collector.discover(&Env::default());
        let mut frame = crate::collect::frame::MonitorFrame::default();
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        frame
    }
    fn itmt_file(root: &std::path::Path, text: &str) {
        let dir = root.join("proc/sys/kernel");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("sched_itmt_enabled"), text).unwrap();
    }

    #[test]
    fn itmt_flag_reads_one_zero_absent_and_garbage() {
        for (text, want) in [
            (Some("1\n"), Some(true)),
            (Some("0\n"), Some(false)),
            (None, None),
            (Some("zzz"), None),
        ] {
            let root = crate::collect::linux::private_tempdir();
            policy(root.path(), 0, "0-3", "3000000");
            if let Some(text) = text {
                itmt_file(root.path(), text);
            }
            let frame = discovered(root.path());
            assert_eq!(frame.parts.cpu_freq.power.itmt, want, "{text:?}");
        }
    }

    #[test]
    fn cppc_highest_perf_is_fallback_behind_amd_file() {
        let root = crate::collect::linux::private_tempdir();
        policy(root.path(), 0, "2-3", "3000000");
        let cppc = root.path().join("sys/devices/system/cpu/cpu2/acpi_cppc");
        fs::create_dir_all(&cppc).unwrap();
        fs::write(cppc.join("highest_perf"), "236\n").unwrap();
        let frame = discovered(root.path());
        assert_eq!(frame.parts.cpu_freq.policies[0].highest_perf, Some(236));
        let dir = root.path().join("sys/devices/system/cpu/cpufreq/policy0");
        fs::write(dir.join("amd_pstate_highest_perf"), "166\n").unwrap();
        let frame = discovered(root.path());
        assert_eq!(frame.parts.cpu_freq.policies[0].highest_perf, Some(166));
    }

    #[test]
    fn scaling_frequency_is_used_when_average_is_unavailable() {
        let root = crate::collect::linux::private_tempdir();
        policy(root.path(), 0, "0-3", "3000000");
        let dir = root.path().join("sys/devices/system/cpu/cpufreq/policy0");
        fs::remove_file(dir.join("cpuinfo_avg_freq")).unwrap();
        fs::write(dir.join("scaling_cur_freq"), "1800000").unwrap();
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        collector.discover(&Env::default());
        let mut frame = crate::collect::frame::MonitorFrame::default();
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.policies[0].cur_khz, Some(1_800_000));
        assert_eq!(
            frame.parts.cpu_freq.policies[0].cur_source,
            Some(crate::collect::model::cpu_policy::FreqSource::Scaling)
        );
        for tick in [1, 2] {
            collector
                .sample(&crate::collect::TickCtx { tick, now_ms: tick }, &mut frame)
                .unwrap();
            assert_eq!(frame.parts.cpu_freq.policies[0].cur_khz, Some(1_800_000));
            assert_eq!(
                frame.parts.cpu_freq.policies[0].cur_source,
                Some(crate::collect::model::cpu_policy::FreqSource::Scaling)
            );
        }
    }

    #[test]
    fn scaling_frequency_fallback_is_used_when_average_read_fails() {
        let root = crate::collect::linux::private_tempdir();
        policy(root.path(), 0, "0-3", "3000000");
        let dir = root.path().join("sys/devices/system/cpu/cpufreq/policy0");
        fs::write(dir.join("scaling_cur_freq"), "1800000").unwrap();
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        collector.discover(&Env::default());
        collector.policies[0].cur.reader = Some(Box::new(BrokenRead { failed: false }));
        let mut frame = crate::collect::frame::MonitorFrame::default();
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.policies[0].cur_khz, Some(1_800_000));
        assert_eq!(
            frame.parts.cpu_freq.policies[0].cur_source,
            Some(crate::collect::model::cpu_policy::FreqSource::Scaling)
        );
    }
    #[test]
    fn unopenable_average_switches_to_a_held_scaling_reader() {
        // A socket exists but cannot be opened, even by root, like a 0400
        // `cpuinfo_avg_freq` for an unprivileged user.
        let root = crate::collect::linux::private_tempdir_in("/tmp");
        policy(root.path(), 0, "0-3", "3000000");
        let dir = root.path().join("sys/devices/system/cpu/cpufreq/policy0");
        fs::remove_file(dir.join("cpuinfo_avg_freq")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(dir.join("cpuinfo_avg_freq")).unwrap();
        fs::write(dir.join("scaling_cur_freq"), "1800000").unwrap();
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        collector.discover(&Env::default());
        let mut frame = crate::collect::frame::MonitorFrame::default();
        for tick in 0..3 {
            collector
                .sample(&crate::collect::TickCtx { tick, now_ms: tick }, &mut frame)
                .unwrap();
            assert_eq!(frame.parts.cpu_freq.policies[0].cur_khz, Some(1_800_000));
            assert_eq!(
                frame.parts.cpu_freq.policies[0].cur_source,
                Some(crate::collect::model::cpu_policy::FreqSource::Scaling)
            );
        }
        let files = &collector.policies[0];
        assert!(files.cur.reader.is_some(), "scaling_cur_freq must be held");
        assert!(files.cur_fallback.is_none());
        fs::write(dir.join("scaling_cur_freq"), "2400000").unwrap();
        collector
            .sample(&crate::collect::TickCtx { tick: 3, now_ms: 3 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.policies[0].cur_khz, Some(2_400_000));

        drop(_socket);
        fs::remove_file(dir.join("cpuinfo_avg_freq")).unwrap();
        fs::write(dir.join("cpuinfo_avg_freq"), "2100000").unwrap();
        collector
            .sample(&crate::collect::TickCtx { tick: 5, now_ms: 5 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.policies[0].cur_khz, Some(2_100_000));
        assert_eq!(
            frame.parts.cpu_freq.policies[0].cur_source,
            Some(crate::collect::model::cpu_policy::FreqSource::Avg)
        );
    }

    #[test]
    fn missing_scaling_fallback_recovers_after_average_open_failure() {
        let root = crate::collect::linux::private_tempdir_in("/tmp");
        policy(root.path(), 0, "0-3", "3000000");
        let dir = root.path().join("sys/devices/system/cpu/cpufreq/policy0");
        fs::remove_file(dir.join("cpuinfo_avg_freq")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(dir.join("cpuinfo_avg_freq")).unwrap();
        assert!(!dir.join("scaling_cur_freq").exists());

        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        collector.discover(&Env::default());
        let mut frame = crate::collect::frame::MonitorFrame::default();
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.policies[0].cur_khz, None);

        fs::write(dir.join("scaling_cur_freq"), "1700000").unwrap();
        collector
            .sample(&crate::collect::TickCtx { tick: 1, now_ms: 1 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.policies[0].cur_khz, Some(1_700_000));
        assert_eq!(
            frame.parts.cpu_freq.policies[0].cur_source,
            Some(crate::collect::model::cpu_policy::FreqSource::Scaling)
        );
    }
    #[test]
    fn slow_pass_is_due_first_then_each_five_ticks() {
        assert!(slow_due(None, 12));
        assert!(!slow_due(Some(0), 4));
        assert!(slow_due(Some(0), 5));
    }

    #[test]
    fn cpu_onlined_after_discovery_joins_the_mean() {
        let root = crate::collect::linux::private_tempdir();
        policy(root.path(), 0, "0-1", "3000000");
        let online = root.path().join("sys/devices/system/cpu/online");
        fs::create_dir_all(online.parent().unwrap()).unwrap();
        fs::write(&online, "0-1").unwrap();
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        assert_eq!(collector.discover(&Env::default()), Health::Ok);
        let mut frame = crate::collect::frame::MonitorFrame::default();
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.mean_cur_mhz(), Some(1200));

        policy(root.path(), 1, "2-3", "3000000");
        fs::write(&online, "0-3").unwrap();
        fs::write(
            root.path()
                .join("sys/devices/system/cpu/cpufreq/policy1/cpuinfo_avg_freq"),
            "2400000",
        )
        .unwrap();
        collector
            .sample(&crate::collect::TickCtx { tick: 5, now_ms: 5 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.policies.len(), 2);
        assert_eq!(frame.parts.cpu_freq.mean_cur_mhz(), Some(1800));
    }

    #[test]
    fn incomplete_scan_retries_when_frequency_file_appears_for_same_online_set() {
        let root = crate::collect::linux::private_tempdir();
        let dir = root.path().join("sys/devices/system/cpu/cpufreq/policy0");
        let online = root.path().join("sys/devices/system/cpu/online");
        fs::create_dir_all(online.parent().unwrap()).unwrap();
        fs::write(&online, "0-3").unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("related_cpus"), "0-3").unwrap();
        fs::write(dir.join("scaling_cur_freq"), "1600000").unwrap();
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        assert_eq!(collector.discover(&Env::default()), Health::Ok);
        let mut frame = crate::collect::frame::MonitorFrame::default();
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.policies[0].cur_khz, Some(1_600_000));

        fs::write(dir.join("cpuinfo_avg_freq"), "2200000").unwrap();
        collector
            .sample(&crate::collect::TickCtx { tick: 5, now_ms: 5 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.policies[0].cur_khz, Some(2_200_000));
    }

    #[test]
    fn held_files_reread_and_slow_fields_wait_for_the_slow_pass() {
        let root = crate::collect::linux::private_tempdir();
        policy(root.path(), 0, "0-3", "5000000");
        let dir = root.path().join("sys/devices/system/cpu/cpufreq/policy0");
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        assert_eq!(collector.discover(&Env::default()), Health::Ok);
        let mut frame = crate::collect::frame::MonitorFrame::default();
        let sample = |collector: &mut CpuFreqCollector,
                      frame: &mut crate::collect::frame::MonitorFrame,
                      tick| {
            collector
                .sample(&crate::collect::TickCtx { tick, now_ms: tick }, frame)
                .unwrap();
        };
        sample(&mut collector, &mut frame, 0);
        assert_eq!(frame.parts.cpu_freq.policies[0].cur_khz, Some(1_200_000));
        fs::write(dir.join("cpuinfo_avg_freq"), "2200000").unwrap();
        fs::write(dir.join("scaling_governor"), "performance").unwrap();
        sample(&mut collector, &mut frame, 1);
        assert_eq!(frame.parts.cpu_freq.policies[0].cur_khz, Some(2_200_000));
        assert_eq!(
            frame.parts.cpu_freq.policies[0].governor.unwrap().as_str(),
            "schedutil"
        );
        sample(&mut collector, &mut frame, 5);
        assert_eq!(
            frame.parts.cpu_freq.policies[0].governor.unwrap().as_str(),
            "performance"
        );
    }

    #[test]
    fn arm_cluster_policies_keep_related_cpu_ranges_and_detect_caps() {
        let root = crate::collect::linux::private_tempdir();
        policy(root.path(), 0, "0-3", "3000000");
        policy(root.path(), 4, "4-7", "3000000");
        let second = root.path().join("sys/devices/system/cpu/cpufreq/policy4");
        fs::write(second.join("scaling_max_freq"), "2000000").unwrap();
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        collector.discover(&Env::default());
        let mut frame = crate::collect::frame::MonitorFrame::default();
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        assert_eq!(frame.parts.cpu_freq.policies[0].cpus.len(), 4);
        assert!(frame.parts.cpu_freq.policies[0].cpus.contains(3));
        assert_eq!(frame.parts.cpu_freq.policies[1].cpus.first(), Some(4));
        assert!(frame.parts.cpu_freq.any_capped());
    }

    fn capacity(root: &std::path::Path, cpu: u32, value: &str) {
        let dir = root.join(format!("sys/devices/system/cpu/cpu{cpu}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cpu_capacity"), value).unwrap();
    }
    fn sampled(collector: &mut CpuFreqCollector) -> crate::collect::frame::MonitorFrame {
        let mut frame = crate::collect::frame::MonitorFrame::default();
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        frame
    }
    fn classes(frame: &crate::collect::frame::MonitorFrame) -> Vec<CoreClass> {
        frame
            .parts
            .cpu_freq
            .policies
            .iter()
            .map(|policy| policy.core_class)
            .collect()
    }

    #[test]
    fn intel_hybrid_cpu_lists_classify_core_and_atom_policies() {
        let root = crate::collect::linux::private_tempdir();
        for number in 0..16_u16 {
            policy(root.path(), number, &number.to_string(), "5000000");
            // Inverted capacities prove the Intel lists win over cpu_capacity.
            capacity(
                root.path(),
                u32::from(number),
                if number < 8 { "512\n" } else { "1024" },
            );
        }
        let devices = root.path().join("sys/devices");
        fs::create_dir_all(devices.join("cpu_core")).unwrap();
        fs::create_dir_all(devices.join("cpu_atom")).unwrap();
        fs::write(devices.join("cpu_core/cpus"), "0-7\n").unwrap();
        fs::write(devices.join("cpu_atom/cpus"), "8-15").unwrap();
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        assert_eq!(collector.discover(&Env::default()), Health::Ok);
        let frame = sampled(&mut collector);
        let classes = classes(&frame);
        assert!(classes[..8].iter().all(|c| *c == CoreClass::Performance));
        assert!(classes[8..].iter().all(|c| *c == CoreClass::Efficiency));
        assert_eq!(frame.parts.cpu_freq.core_class_counts(), (8, 8));
        assert_eq!(frame.parts.cpu_freq.policies[0].capacity, Some(512));
    }

    #[test]
    fn big_little_capacities_classify_using_each_policy_first_cpu() {
        let root = crate::collect::linux::private_tempdir();
        policy(root.path(), 0, "0-3", "2000000");
        policy(root.path(), 4, "4-7", "3000000");
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        collector.discover(&Env::default());
        let held_without_capacity = collector.held_count();
        // Only the first cpu of each policy counts: cpus 1-3 claim big capacity.
        capacity(root.path(), 0, "512\n");
        for cpu in 1..4 {
            capacity(root.path(), cpu, "1024\n");
        }
        for cpu in 4..8 {
            capacity(root.path(), cpu, "1024");
        }
        assert_eq!(collector.discover(&Env::default()), Health::Ok);
        assert_eq!(collector.held_count(), held_without_capacity);
        let frame = sampled(&mut collector);
        assert_eq!(
            classes(&frame),
            [CoreClass::Efficiency, CoreClass::Performance]
        );
        assert_eq!(frame.parts.cpu_freq.policies[0].capacity, Some(512));
        assert_eq!(frame.parts.cpu_freq.policies[1].capacity, Some(1024));
        assert_eq!(frame.parts.cpu_freq.core_class_counts(), (1, 1));
    }

    #[test]
    fn homogeneous_capacities_stay_unknown() {
        let root = crate::collect::linux::private_tempdir();
        for number in 0..4_u16 {
            policy(root.path(), number, &number.to_string(), "3000000");
            capacity(
                root.path(),
                u32::from(number),
                if number % 2 == 0 { "1024\n" } else { "1024" },
            );
        }
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        collector.discover(&Env::default());
        let frame = sampled(&mut collector);
        assert!(classes(&frame).iter().all(|c| *c == CoreClass::Unknown));
        assert!(
            frame
                .parts
                .cpu_freq
                .policies
                .iter()
                .all(|policy| policy.capacity == Some(1024))
        );
        assert_eq!(frame.parts.cpu_freq.core_class_counts(), (0, 0));
    }

    #[test]
    fn missing_capacity_and_cpu_lists_stay_unknown() {
        let root = crate::collect::linux::private_tempdir();
        policy(root.path(), 0, "0-3", "3000000");
        policy(root.path(), 4, "4-7", "2000000");
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        assert_eq!(collector.discover(&Env::default()), Health::Ok);
        let frame = sampled(&mut collector);
        assert_eq!(classes(&frame), [CoreClass::Unknown, CoreClass::Unknown]);
        assert!(
            frame
                .parts
                .cpu_freq
                .policies
                .iter()
                .all(|policy| policy.capacity.is_none())
        );
    }

    #[test]
    fn garbage_capacity_leaves_only_that_policy_unknown() {
        let root = crate::collect::linux::private_tempdir();
        for number in 0..7_u16 {
            policy(root.path(), number, &number.to_string(), "3000000");
        }
        capacity(root.path(), 0, "1024\n");
        capacity(root.path(), 1, "512");
        capacity(root.path(), 2, "abc");
        capacity(root.path(), 3, "");
        capacity(root.path(), 4, "-5\n");
        capacity(root.path(), 5, "99999999999");
        // A directory where the file should be makes the read itself fail.
        fs::create_dir_all(root.path().join("sys/devices/system/cpu/cpu6/cpu_capacity")).unwrap();
        // An invalid Intel list is ignored rather than trusted.
        fs::create_dir_all(root.path().join("sys/devices/cpu_core")).unwrap();
        fs::write(root.path().join("sys/devices/cpu_core/cpus"), "3-1\n").unwrap();
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        assert_eq!(collector.discover(&Env::default()), Health::Ok);
        let mut frame = crate::collect::frame::MonitorFrame::default();
        assert!(
            collector
                .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
                .is_ok()
        );
        assert_eq!(
            classes(&frame),
            [
                CoreClass::Performance,
                CoreClass::Efficiency,
                CoreClass::Unknown,
                CoreClass::Unknown,
                CoreClass::Unknown,
                CoreClass::Unknown,
                CoreClass::Unknown,
            ]
        );
        for policy in &frame.parts.cpu_freq.policies[2..] {
            assert_eq!(policy.capacity, None);
            assert_eq!(policy.cur_khz, Some(1_200_000));
        }
    }

    #[derive(Debug)]
    struct BrokenRead {
        failed: bool,
    }
    impl AttrRead for BrokenRead {
        fn read(&mut self) -> io::Result<&[u8]> {
            self.failed = true;
            Err(io::Error::from_raw_os_error(libc::ENODEV))
        }
        fn needs_reopen(&self) -> bool {
            self.failed
        }
    }

    #[derive(Debug)]
    struct StaticRead(&'static [u8]);
    impl AttrRead for StaticRead {
        fn read(&mut self) -> io::Result<&[u8]> {
            Ok(self.0)
        }
    }

    #[test]
    fn attr_read_with_parses_directly_and_keeps_the_descriptor_budget() {
        let parse_khz = crate::collect::parse::cpufreq::parse_khz;
        let input: &'static [u8] = b"2400000\n";
        let mut attr = super::Attr {
            path: None,
            reader: Some(Box::new(StaticRead(input))),
            open_failed: false,
        };
        let mut held = 1;
        let mut parse_calls = 0;
        let value = attr.read_with(&mut held, 1, false, |bytes| {
            parse_calls += 1;
            assert_eq!(
                bytes.as_ptr(),
                input.as_ptr(),
                "read_with must pass the reader slice through without copying it"
            );
            parse_khz(bytes)
        });
        assert_eq!(value, Some(2_400_000));
        assert_eq!(parse_calls, 1);
        assert_eq!(held, 1);

        let root = crate::collect::linux::private_tempdir();
        let path = root.path().join("scaling_cur_freq");
        fs::write(&path, "1800000\n").unwrap();
        let mut unheld = super::Attr::open(path, &mut held, 1);
        assert_eq!(
            unheld.read_with(&mut held, 1, false, parse_khz),
            Some(1_800_000)
        );
        assert_eq!(held, 1);
    }

    #[test]
    fn enodev_degrades_only_the_failed_attribute() {
        let root = crate::collect::linux::private_tempdir();
        policy(root.path(), 0, "0", "5000000");
        let mut collector = CpuFreqCollector::new(root.path().to_path_buf());
        collector.discover(&Env::default());
        collector.policies[0].epp.reader = Some(Box::new(BrokenRead { failed: false }));
        let mut frame = crate::collect::frame::MonitorFrame::default();
        assert!(
            collector
                .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
                .is_ok()
        );
        let policy = &frame.parts.cpu_freq.policies[0];
        assert_eq!(policy.epp, None);
        assert_eq!(policy.cur_khz, Some(1_200_000));
        assert_eq!(policy.governor.unwrap().as_str(), "schedutil");
        collector
            .sample(&crate::collect::TickCtx { tick: 5, now_ms: 5 }, &mut frame)
            .unwrap();
        assert_eq!(
            frame.parts.cpu_freq.policies[0].epp.unwrap().as_str(),
            "balance_performance"
        );
    }

    #[test]
    fn dynamic_fd_cap_is_respected() {
        let root = crate::collect::linux::private_tempdir();
        for number in 0..3_u16 {
            policy(root.path(), number, &number.to_string(), "5000000");
        }
        fs::write(
            root.path().join("sys/devices/system/cpu/cpufreq/boost"),
            "1",
        )
        .unwrap();
        let mut collector = CpuFreqCollector::with_cap(root.path().to_path_buf(), 8);
        collector.discover(&Env::default());
        assert_eq!(collector.held_count(), 8);
        let mut frame = crate::collect::frame::MonitorFrame::default();
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        assert_eq!(collector.held_count(), 8);
        assert_eq!(
            frame.parts.cpu_freq.policies[2].governor.unwrap().as_str(),
            "schedutil"
        );
        collector
            .sample(&crate::collect::TickCtx { tick: 5, now_ms: 5 }, &mut frame)
            .unwrap();
        assert_eq!(collector.held_count(), 8);
        assert_eq!(
            frame.parts.cpu_freq.policies[2].governor.unwrap().as_str(),
            "schedutil"
        );
    }

    #[test]
    fn frequency_descriptors_are_reserved_for_every_policy() {
        let root = crate::collect::linux::private_tempdir();
        for number in 0..3_u16 {
            policy(root.path(), number, &number.to_string(), "5000000");
        }
        let mut collector = CpuFreqCollector::with_cap(root.path().to_path_buf(), 4);
        collector.discover(&Env::default());
        let mut frame = crate::collect::frame::MonitorFrame::default();
        collector
            .sample(&crate::collect::TickCtx { tick: 0, now_ms: 0 }, &mut frame)
            .unwrap();
        assert!(
            frame
                .parts
                .cpu_freq
                .policies
                .iter()
                .all(|policy| policy.cur_khz.is_some())
        );
        assert_eq!(
            frame.parts.cpu_freq.policies[2].governor.unwrap().as_str(),
            "schedutil"
        );
    }
}
