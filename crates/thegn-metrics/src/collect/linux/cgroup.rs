//! Linux cgroup v2 reader. The physical-disk filter avoids holder-empty
//! double-counting observed on this host (259:0 and 254:0 both have no whole
//! disk holders, while 254:0 duplicates 259:0 and 253:0 is zram).

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use super::procfile;
use crate::collect::env::Env;
use crate::collect::frame::MonitorFrame;
use crate::collect::health::{Absent, Health};
use crate::collect::model::cgroup::{CgroupSample, GroupRow, MAX_GROUPS};
use crate::collect::parse::cgroup;
use crate::collect::schedule::Cadence;
use crate::collect::{CollectError, Collector, CollectorId, TickCtx};

pub trait CgroupFs {
    fn read(&mut self, path: &Path, buf: &mut Vec<u8>) -> io::Result<usize>;

    /// Marks the end of one sampling pass, letting an implementation release
    /// whatever it kept for paths the pass did not read.
    fn end_tick(&mut self) {}
}

/// Upper bound on descriptors one [`RealFs`] keeps open: 64 targets times the
/// 11 files read per target.
const HELD_CAP: usize = MAX_GROUPS * 11;

#[derive(Debug)]
struct HeldFile {
    file: File,
    generation: u64,
}

/// Reads cgroup pseudo-files through descriptors kept open across ticks, so a
/// steady-state read is one `pread` instead of `open`/`read`/`close`. Files
/// that fail to open are not remembered and are retried on the next read, so a
/// file or scope that appears later is picked up. A held descriptor whose read
/// fails (a removed cgroup answers `ENODEV`) is dropped and the path reopened
/// once, so a vanished scope reports the open error and a recreated one is
/// followed. On descriptor exhaustion the held descriptors are released, the
/// failed open is retried without retaining it, and the admission budget is
/// reduced below the released headroom. [`CgroupFs::end_tick`] closes
/// descriptors the pass did not read.
#[derive(Debug, Default)]
pub struct RealFs {
    fallback: bool,
    held: HashMap<PathBuf, HeldFile>,
    generation: u64,
    cap: Option<usize>,
    #[cfg(test)]
    opens: usize,
    #[cfg(test)]
    inject_open_error: Option<i32>,
}

impl RealFs {
    #[cfg(test)]
    pub(super) fn with_cap(cap: usize) -> Self {
        Self {
            cap: Some(cap),
            ..Self::default()
        }
    }

    /// `(opens attempted, descriptors held)`.
    #[cfg(test)]
    pub(super) fn counters(&self) -> (usize, usize) {
        (self.opens, self.held.len())
    }

    /// Held-descriptor budget: an eighth of the soft `RLIMIT_NOFILE`, at most
    /// `HELD_CAP`. Reads beyond it open and close per read as before.
    fn cap(&mut self) -> usize {
        *self
            .cap
            .get_or_insert_with(|| (crate::procs_linux::kept_max_from_rlimit() / 2).min(HELD_CAP))
    }

    /// Drops every held descriptor, e.g. on discovery or descriptor pressure.
    fn clear(&mut self) {
        self.held.clear();
        self.generation = 0;
    }

    /// Releases held descriptors after `EMFILE`/`ENFILE` and shrinks the
    /// admission budget so the cache does not immediately reclaim the released
    /// headroom.
    fn relieve_fd_pressure(&mut self) {
        let released = self.held.len();
        self.held.clear();
        let cap = self.cap();
        self.cap = Some((released / 2).min(cap));
    }

    #[cfg(test)]
    fn open_file(&mut self, path: &Path) -> io::Result<File> {
        if let Some(errno) = self.inject_open_error.take() {
            return Err(io::Error::from_raw_os_error(errno));
        }
        File::open(path)
    }

    #[cfg(not(test))]
    fn open_file(&self, path: &Path) -> io::Result<File> {
        File::open(path)
    }
}

fn fd_exhausted(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EMFILE) | Some(libc::ENFILE)
    )
}

impl CgroupFs for RealFs {
    fn read(&mut self, path: &Path, buf: &mut Vec<u8>) -> io::Result<usize> {
        let size = buf.capacity().max(4096);
        if buf.len() < size {
            buf.resize(size, 0);
        }
        if let Some(held) = self.held.get_mut(path) {
            if let Ok(length) = procfile::fill(&mut held.file, buf, &mut self.fallback) {
                held.generation = self.generation;
                return Ok(length);
            }
            // ENODEV/NotFound (cgroup removed) or any other failure: the
            // descriptor is useless, so reopen by path below.
            self.held.remove(path);
        }
        #[cfg(test)]
        {
            self.opens = self.opens.saturating_add(1);
        }
        let mut file = match self.open_file(path) {
            Ok(file) => file,
            Err(error) if fd_exhausted(&error) => {
                self.relieve_fd_pressure();
                let mut file = self.open_file(path)?;
                let length = procfile::fill(&mut file, buf, &mut self.fallback)?;
                return Ok(length);
            }
            Err(error) => return Err(error),
        };
        let length = procfile::fill(&mut file, buf, &mut self.fallback)?;
        if self.held.len() < self.cap() {
            self.held.insert(
                path.to_path_buf(),
                HeldFile {
                    file,
                    generation: self.generation,
                },
            );
        }
        Ok(length)
    }

    fn end_tick(&mut self) {
        let generation = self.generation;
        self.held.retain(|_, held| held.generation == generation);
        self.generation = generation.wrapping_add(1);
    }
}

pub fn cgroup2_root(root: &Path) -> Option<PathBuf> {
    root.join("cgroup.controllers")
        .is_file()
        .then(|| root.to_path_buf())
}

#[derive(Debug, Default, Clone)]
pub struct DeviceFilter {
    pub(crate) devices: Vec<(u32, u32)>,
}

impl DeviceFilter {
    pub fn from_sys_block(sys_block: &Path) -> Self {
        let devices = crate::disk_aggregate::physical_disks(sys_block)
            .into_iter()
            .filter_map(|name| std::fs::read(sys_block.join(name).join("dev")).ok())
            .filter_map(|bytes| cgroup::maj_min(&bytes))
            .collect();
        Self { devices }
    }

    pub(crate) fn devices(&self) -> &[(u32, u32)] {
        &self.devices
    }
}

fn read_bytes<F: CgroupFs>(fs: &mut F, path: &Path, buf: &mut Vec<u8>) -> Option<usize> {
    fs.read(path, buf).ok()
}

/// Held cgroup pseudo-files are read from offset zero without reopening them on
/// each sample. `None` entries remember files absent at discovery.
#[derive(Debug)]
pub(super) struct HeldFiles {
    files: Vec<Option<File>>,
    present: Vec<bool>,
    reopen_needed: Vec<bool>,
    scratch: [u8; 4096],
    #[cfg(test)]
    open_attempts: usize,
}

impl Default for HeldFiles {
    fn default() -> Self {
        Self {
            files: Vec::new(),
            present: Vec::new(),
            reopen_needed: Vec::new(),
            scratch: [0_u8; 4096],
            #[cfg(test)]
            open_attempts: 0,
        }
    }
}

impl HeldFiles {
    pub(super) fn discover(&mut self, paths: impl Iterator<Item = PathBuf>) {
        self.files.clear();
        self.present.clear();
        self.reopen_needed.clear();
        for path in paths {
            #[cfg(test)]
            {
                self.open_attempts = self.open_attempts.saturating_add(1);
            }
            let present = path.exists();
            let file = Result::ok(File::open(&path));
            self.files.push(file);
            self.present.push(present);
            self.reopen_needed.push(false);
        }
    }

    pub(super) fn is_present(&self, index: usize) -> bool {
        self.present.get(index).copied().unwrap_or(false)
    }

    pub(super) fn read(&mut self, index: usize, buf: &mut Vec<u8>) -> Option<usize> {
        let file = self.files.get(index)?.as_ref()?;
        buf.clear();
        let mut offset = 0_u64;
        loop {
            match file.read_at(&mut self.scratch, offset) {
                Ok(0) => break,
                Ok(length) => {
                    buf.extend_from_slice(&self.scratch[..length]);
                    offset = offset.saturating_add(length as u64);
                    if length < self.scratch.len() {
                        break;
                    }
                }
                Err(error)
                    if matches!(error.kind(), io::ErrorKind::NotFound)
                        || matches!(error.raw_os_error(), Some(libc::ENODEV)) =>
                {
                    self.reopen_needed[index] = true;
                    return None;
                }
                Err(_) => return None,
            }
        }
        Some(buf.len())
    }

    pub(super) fn take_reopen_needed(&mut self, index: usize) -> bool {
        self.reopen_needed
            .get_mut(index)
            .is_some_and(std::mem::take)
    }

    pub(super) fn needs_reopen(&self) -> bool {
        self.reopen_needed.iter().any(|needed| *needed)
    }

    #[cfg(test)]
    pub(super) fn open_attempts(&self) -> usize {
        self.open_attempts
    }

    pub(super) fn drop_target(&mut self, target: usize) {
        for index in target.saturating_mul(2)..target.saturating_mul(2).saturating_add(2) {
            if let Some(file) = self.files.get_mut(index) {
                *file = None;
            }
        }
    }
}

pub fn read_group<F: CgroupFs>(
    fs: &mut F,
    filter: &DeviceFilter,
    buf: &mut Vec<u8>,
    sample: &mut CgroupSample,
    path: &mut PathBuf,
) {
    *sample = CgroupSample::default();
    macro_rules! read {
        ($file:literal, $parse:expr, $field:ident) => {
            path.push($file);
            if let Some(length) = read_bytes(fs, path, buf) {
                sample.$field = $parse(&buf[..length]);
            }
            path.pop();
        };
    }
    read!("cpu.stat", cgroup::cpu_stat, cpu);
    read!("memory.current", cgroup::single_u64, mem_current);
    read!("memory.peak", cgroup::single_u64, mem_peak);
    read!(
        "memory.stat",
        |bytes| Some(cgroup::mem_stat(bytes)),
        mem_stat
    );
    read!(
        "memory.events",
        |bytes| Some(cgroup::mem_events(bytes)),
        mem_events
    );
    read!("memory.swap.current", cgroup::single_u64, swap_current);
    read!("pids.current", cgroup::single_u64, pids_current);
    read!("cpu.pressure", cgroup::pressure, cpu_pressure);
    read!("memory.pressure", cgroup::pressure, mem_pressure);
    read!("io.pressure", cgroup::pressure, io_pressure);
    path.push("io.stat");
    if let Some(length) = read_bytes(fs, path, buf)
        && !filter.devices.is_empty()
    {
        sample.io = Some(cgroup::io_stat_sum(&buf[..length], filter.devices()));
    }
    path.pop();
}

pub(super) fn read_group_held(
    held: &mut HeldFiles,
    start: usize,
    filter: &DeviceFilter,
    buf: &mut Vec<u8>,
    sample: &mut CgroupSample,
) {
    *sample = CgroupSample::default();
    macro_rules! read {
        ($offset:literal, $parse:expr, $field:ident) => {
            if let Some(length) = held.read(start + $offset, buf) {
                sample.$field = $parse(&buf[..length]);
            }
        };
    }
    read!(0, cgroup::cpu_stat, cpu);
    read!(2, cgroup::single_u64, mem_peak);
    read!(3, |bytes| Some(cgroup::mem_stat(bytes)), mem_stat);
    read!(4, |bytes| Some(cgroup::mem_events(bytes)), mem_events);
    read!(5, cgroup::single_u64, swap_current);
    read!(6, cgroup::single_u64, pids_current);
    read!(7, cgroup::pressure, cpu_pressure);
    read!(8, cgroup::pressure, mem_pressure);
    read!(9, cgroup::pressure, io_pressure);
    if let Some(length) = held.read(start + 10, buf)
        && !filter.devices.is_empty()
    {
        sample.io = Some(cgroup::io_stat_sum(&buf[..length], filter.devices()));
    }
}

#[derive(Debug, Default)]
pub struct CgroupCollector {
    root: Option<PathBuf>,
    targets: Vec<PathBuf>,
    truncated: bool,
    filter: DeviceFilter,
    fs: RealFs,
    buffer: Vec<u8>,
    path_buffer: PathBuf,
    held: HeldFiles,
}

impl CgroupCollector {
    pub fn set_targets(&mut self, targets: &[PathBuf]) {
        self.targets.clear();
        self.truncated = targets.len() > MAX_GROUPS;
        self.targets.extend(
            targets
                .iter()
                .filter(|target| valid_target(target))
                .take(MAX_GROUPS)
                .map(|target| {
                    self.root
                        .as_ref()
                        .map_or_else(|| target.clone(), |root| root.join(target))
                }),
        );
        if let Some(root) = self.root.as_ref() {
            self.targets.retain(|target| target.starts_with(root));
            self.discover_held_targets();
        }
    }

    fn discover_held_targets(&mut self) {
        self.held.discover(
            self.targets
                .iter()
                .flat_map(|target| [target.join("memory.max"), target.join("memory.high")]),
        );
    }
}

fn valid_target(target: &Path) -> bool {
    !target.is_absolute()
        && target
            .components()
            .all(|component| !matches!(component, std::path::Component::ParentDir))
}

impl Collector for CgroupCollector {
    fn id(&self) -> CollectorId {
        CollectorId::Cgroup
    }
    fn cadence(&self) -> Cadence {
        Cadence::Every(1)
    }

    fn discover(&mut self, env: &Env) -> Health {
        self.fs.clear();
        self.held = HeldFiles::default();
        let root = env
            .cgroup_root
            .as_deref()
            .unwrap_or_else(|| Path::new("/sys/fs/cgroup"));
        let Some(root) = cgroup2_root(root) else {
            self.root = None;
            return Health::Absent(Absent::NotOnThisOs);
        };
        self.filter = DeviceFilter::from_sys_block(Path::new("/sys/block"));
        for target in &mut self.targets {
            if !target.is_absolute() {
                *target = root.join(&*target);
            }
        }
        self.targets.retain(|target| target.starts_with(&root));
        self.root = Some(root);
        self.discover_held_targets();
        Health::Ok
    }

    fn sample(&mut self, _ctx: &TickCtx, frame: &mut MonitorFrame) -> Result<(), CollectError> {
        let Some(root) = self.root.as_ref() else {
            return Err(CollectError::Gone);
        };
        frame.parts.cgroup.groups.clear();
        frame.parts.cgroup.truncated = self.truncated;
        for (index, target) in self.targets.iter().enumerate() {
            let mut sample = CgroupSample::default();
            self.path_buffer.clear();
            if target.is_absolute() {
                self.path_buffer.push(target);
            } else {
                self.path_buffer.push(root);
                self.path_buffer.push(target);
            }
            read_group(
                &mut self.fs,
                &self.filter,
                &mut self.buffer,
                &mut sample,
                &mut self.path_buffer,
            );
            for (offset, field) in [(0, &mut sample.mem_max), (1, &mut sample.mem_high)] {
                let held_index = index.saturating_mul(2).saturating_add(offset);
                if let Some(length) = self.held.read(held_index, &mut self.buffer) {
                    *field = cgroup::memory_limit(&self.buffer[..length]);
                }
            }
            let max_gone = self.held.take_reopen_needed(index.saturating_mul(2));
            let high_gone = self
                .held
                .take_reopen_needed(index.saturating_mul(2).saturating_add(1));
            if max_gone || high_gone {
                sample.mem_max = None;
                sample.mem_high = None;
                self.held.drop_target(index);
            }
            frame.parts.cgroup.groups.push(GroupRow {
                target: index as u16,
                sample,
            });
        }
        self.fs.end_tick();
        frame.sampled.insert(CollectorId::Cgroup);
        Ok(())
    }

    fn close(&mut self) {
        self.root = None;
        self.targets.clear();
        self.filter.devices.clear();
        self.buffer.clear();
        self.path_buffer.clear();
        self.held = HeldFiles::default();
        self.fs = RealFs::default();
    }
}

#[cfg(test)]
mod tests {
    use super::{CgroupCollector, CgroupFs, DeviceFilter, HeldFiles, cgroup2_root, read_group};
    use crate::collect::frame::MonitorFrame;
    use crate::collect::health::{Absent, Health};
    use crate::collect::model::cgroup::{CgroupSample, MAX_GROUPS};
    use crate::collect::{Collector, CollectorId, TickCtx, env::Env};
    use std::io;
    use std::path::{Path, PathBuf};

    #[derive(Default)]
    struct CountingFs(usize);
    impl CgroupFs for CountingFs {
        fn read(&mut self, path: &Path, buf: &mut Vec<u8>) -> io::Result<usize> {
            self.0 += 1;
            let bytes = std::fs::read(path)?;
            buf.clear();
            buf.extend_from_slice(&bytes);
            Ok(bytes.len())
        }
    }

    #[test]
    fn reader_is_bounded_and_missing_files_stay_absent() {
        let temp = tempfile::tempdir().unwrap();
        let group = temp.path().join("group");
        std::fs::create_dir(&group).unwrap();
        std::fs::write(group.join("memory.current"), b"123\n").unwrap();
        let mut fs = CountingFs::default();
        let mut buf = Vec::new();
        let mut sample = CgroupSample::default();
        let mut path = group.clone();
        read_group(
            &mut fs,
            &DeviceFilter::default(),
            &mut buf,
            &mut sample,
            &mut path,
        );
        assert!(fs.0 <= 12);
        assert_eq!(sample.mem_current, Some(123));
        assert_eq!(sample.cpu, None);
    }

    #[test]
    fn real_fs_reuses_report_buffer_across_reads() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("memory.current");
        std::fs::write(&path, b"123\n").unwrap();
        let mut fs = super::RealFs::default();
        let mut buf = Vec::new();
        for _ in 0..3 {
            let length = fs.read(&path, &mut buf).unwrap();
            assert_eq!(length, 4);
            assert_eq!(&buf[..length], b"123\n");
            assert!(buf.len() >= 4096);
        }

        let report = vec![b'x'; 5000];
        let report_path = temp.path().join("memory.stat");
        std::fs::write(&report_path, &report).unwrap();
        let limit_path = temp.path().join("memory.max");
        std::fs::write(&limit_path, b"8192\n").unwrap();
        let mut held = HeldFiles::default();
        held.discover([limit_path].into_iter());

        let mut buf = Vec::with_capacity(8192);
        let capacity = buf.capacity();
        let length = fs.read(&report_path, &mut buf).unwrap();
        assert_eq!(length, report.len());
        assert_eq!(&buf[..length], report.as_slice());
        assert_eq!(buf.capacity(), capacity);
        assert!(buf.len() >= 8192);

        let held_length = held.read(0, &mut buf).unwrap();
        assert_eq!(&buf[..held_length], b"8192\n");

        let length = fs.read(&report_path, &mut buf).unwrap();
        assert_eq!(length, report.len());
        assert_eq!(&buf[..length], report.as_slice());
        assert_eq!(buf.capacity(), capacity);
        assert!(buf.len() >= 8192);
    }

    const GROUP_FILES: [&str; 11] = [
        "cpu.stat",
        "memory.current",
        "memory.peak",
        "memory.stat",
        "memory.events",
        "memory.swap.current",
        "pids.current",
        "cpu.pressure",
        "memory.pressure",
        "io.pressure",
        "io.stat",
    ];

    fn write_group(group: &Path, current: &[u8]) {
        std::fs::create_dir_all(group).unwrap();
        for name in GROUP_FILES {
            std::fs::write(group.join(name), b"1\n").unwrap();
        }
        std::fs::write(group.join("memory.current"), current).unwrap();
    }

    #[test]
    fn real_fs_opens_each_group_file_once_across_ticks() {
        let temp = tempfile::tempdir().unwrap();
        let group = temp.path().join("group");
        write_group(&group, b"123\n");
        let mut fs = super::RealFs::with_cap(64);
        let mut buf = Vec::new();
        let mut sample = CgroupSample::default();
        for tick in 0..20_u64 {
            std::fs::write(group.join("memory.current"), format!("{tick}\n")).unwrap();
            let mut path = group.clone();
            read_group(
                &mut fs,
                &DeviceFilter::default(),
                &mut buf,
                &mut sample,
                &mut path,
            );
            fs.end_tick();
            assert_eq!(sample.mem_current, Some(tick));
            assert_eq!(sample.pids_current, Some(1));
        }
        assert_eq!(fs.opens, GROUP_FILES.len());
        assert_eq!(fs.held.len(), GROUP_FILES.len());
    }

    #[test]
    fn real_fs_retries_absent_files_and_drops_unread_or_over_cap_descriptors() {
        let temp = tempfile::tempdir().unwrap();
        let late = temp.path().join("memory.peak");
        let mut fs = super::RealFs::with_cap(2);
        let mut buf = Vec::new();
        assert!(fs.read(&late, &mut buf).is_err());
        fs.end_tick();
        assert!(fs.held.is_empty());
        std::fs::write(&late, b"7\n").unwrap();
        let length = fs.read(&late, &mut buf).unwrap();
        assert_eq!(&buf[..length], b"7\n");

        let second = temp.path().join("second");
        let third = temp.path().join("third");
        std::fs::write(&second, b"2\n").unwrap();
        std::fs::write(&third, b"3\n").unwrap();
        fs.read(&second, &mut buf).unwrap();
        let length = fs.read(&third, &mut buf).unwrap();
        assert_eq!(&buf[..length], b"3\n");
        assert_eq!(fs.held.len(), 2);
        assert!(!fs.held.contains_key(&third));
        fs.end_tick();
        assert_eq!(fs.held.len(), 2);

        fs.read(&late, &mut buf).unwrap();
        fs.end_tick();
        assert_eq!(fs.held.len(), 1);
        assert!(fs.held.contains_key(&late));
    }

    #[test]
    fn real_fs_releases_held_descriptors_on_fd_exhaustion_without_reclaiming_headroom() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let third = temp.path().join("third");
        let fourth = temp.path().join("fourth");
        for (path, contents) in [
            (&first, b"1\n" as &[u8]),
            (&second, b"2\n"),
            (&third, b"3\n"),
            (&fourth, b"4\n"),
        ] {
            std::fs::write(path, contents).unwrap();
        }
        let mut fs = super::RealFs::with_cap(4);
        let mut buf = Vec::new();
        fs.read(&first, &mut buf).unwrap();
        fs.read(&second, &mut buf).unwrap();
        assert_eq!(fs.held.len(), 2);

        // The next open hits EMFILE: held descriptors are released and the
        // retried open succeeds without being retained.
        fs.inject_open_error = Some(libc::EMFILE);
        let length = fs.read(&third, &mut buf).unwrap();
        assert_eq!(&buf[..length], b"3\n");
        assert!(fs.held.is_empty());

        // Admission drops to half of the released descriptor count (2 -> 1),
        // so the freed headroom is not immediately reclaimed.
        for (path, expected) in [
            (&first, b"1\n" as &[u8]),
            (&second, b"2\n"),
            (&fourth, b"4\n"),
        ] {
            let length = fs.read(path, &mut buf).unwrap();
            assert_eq!(&buf[..length], expected);
        }
        assert_eq!(fs.held.len(), 1);
        assert!(fs.held.contains_key(&first));
        fs.end_tick();
        assert_eq!(fs.held.len(), 1);
    }

    /// A directory descriptor fails every read, standing in for the `ENODEV`
    /// a held file of a removed cgroup returns.
    fn hold_dead_descriptor(fs: &mut super::RealFs, path: &Path, dir: &Path) {
        fs.held.insert(
            path.to_path_buf(),
            super::HeldFile {
                file: std::fs::File::open(dir).unwrap(),
                generation: fs.generation,
            },
        );
    }

    #[test]
    fn real_fs_failed_held_read_reopens_by_path_and_vanished_scope_reports_error() {
        let temp = tempfile::tempdir().unwrap();
        let recreated = temp.path().join("cpu.stat");
        std::fs::write(&recreated, b"usage_usec 5\n").unwrap();
        let mut fs = super::RealFs::with_cap(8);
        let mut buf = Vec::new();
        hold_dead_descriptor(&mut fs, &recreated, temp.path());
        let length = fs.read(&recreated, &mut buf).unwrap();
        assert_eq!(&buf[..length], b"usage_usec 5\n");
        assert_eq!(fs.opens, 1);
        let length = fs.read(&recreated, &mut buf).unwrap();
        assert_eq!(&buf[..length], b"usage_usec 5\n");
        assert_eq!(fs.opens, 1);

        let vanished = temp.path().join("gone.scope").join("cpu.stat");
        hold_dead_descriptor(&mut fs, &vanished, temp.path());
        let error = fs.read(&vanished, &mut buf).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!fs.held.contains_key(&vanished));
    }

    #[test]
    fn collector_holds_target_files_and_releases_them_with_the_target() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("cgroup.controllers"), b"cpu memory").unwrap();
        write_group(&temp.path().join("first"), b"10\n");
        write_group(&temp.path().join("second"), b"20\n");
        let mut collector = CgroupCollector {
            root: Some(temp.path().to_path_buf()),
            fs: super::RealFs::with_cap(64),
            ..CgroupCollector::default()
        };
        collector.set_targets(&[PathBuf::from("first"), PathBuf::from("second")]);
        let mut frame = MonitorFrame::default();
        for _ in 0..10 {
            collector.sample(&TickCtx::default(), &mut frame).unwrap();
        }
        assert_eq!(frame.parts.cgroup.groups[0].sample.mem_current, Some(10));
        assert_eq!(frame.parts.cgroup.groups[1].sample.mem_current, Some(20));
        assert_eq!(collector.fs.opens, 2 * GROUP_FILES.len());

        collector.set_targets(&[PathBuf::from("second")]);
        collector.sample(&TickCtx::default(), &mut frame).unwrap();
        assert_eq!(collector.fs.opens, 2 * GROUP_FILES.len());
        assert_eq!(collector.fs.held.len(), GROUP_FILES.len());
        assert!(
            collector
                .fs
                .held
                .keys()
                .all(|path| path.starts_with(temp.path().join("second")))
        );
        collector.close();
        assert!(collector.fs.held.is_empty());
    }

    #[test]
    fn discovery_of_absent_root_releases_sampled_descriptors() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("cgroup.controllers"), b"cpu memory").unwrap();
        write_group(&temp.path().join("group"), b"10\n");
        let mut collector = CgroupCollector::default();
        collector.set_targets(&[PathBuf::from("group")]);
        let env = Env {
            cgroup_root: Some(temp.path().to_path_buf()),
            ..Env::default()
        };
        assert_eq!(collector.discover(&env), Health::Ok);
        let mut frame = MonitorFrame::default();
        collector.sample(&TickCtx::default(), &mut frame).unwrap();
        assert_eq!(collector.fs.held.len(), GROUP_FILES.len());

        std::fs::remove_file(temp.path().join("cgroup.controllers")).unwrap();
        assert_eq!(
            collector.discover(&env),
            Health::Absent(Absent::NotOnThisOs)
        );
        assert!(collector.fs.held.is_empty());
    }

    #[test]
    fn held_memory_limit_files_parse_values_and_do_not_reopen_steady_state() {
        use crate::collect::model::cgroup::Limit;

        let temp = tempfile::tempdir().unwrap();
        let group = temp.path().join("group");
        std::fs::create_dir(&group).unwrap();
        let max = group.join("memory.max");
        let high = group.join("memory.high");
        std::fs::write(&max, b"8192\n").unwrap();
        std::fs::write(&high, b"max\n").unwrap();
        let mut held = HeldFiles::default();
        held.discover([max.clone(), high.clone(), group.join("missing")].into_iter());
        let mut buf = Vec::new();
        let first_len = held.read(0, &mut buf).unwrap();
        assert_eq!(
            crate::collect::parse::cgroup::memory_limit(&buf[..first_len]),
            Some(Limit::Value(8192))
        );
        let high_len = held.read(1, &mut buf).unwrap();
        assert_eq!(
            crate::collect::parse::cgroup::memory_limit(&buf[..high_len]),
            Some(Limit::Max)
        );
        assert!(held.read(2, &mut buf).is_none());
        for _ in 0..20 {
            let length = held.read(0, &mut buf).unwrap();
            assert_eq!(
                crate::collect::parse::cgroup::memory_limit(&buf[..length]),
                Some(Limit::Value(8192))
            );
        }
        std::fs::rename(&max, group.join("memory.max.old")).unwrap();
        assert_eq!(held.read(0, &mut buf), Some(5));
    }

    #[test]
    fn held_files_reuse_scratch_without_leaking_previous_contents() {
        let temp = tempfile::tempdir().unwrap();
        let long = temp.path().join("long");
        let short = temp.path().join("short");
        let long_contents = vec![b'A'; 5000];
        std::fs::write(&long, &long_contents).unwrap();
        std::fs::write(&short, b"max\n").unwrap();
        let mut held = HeldFiles::default();
        held.discover([long, short].into_iter());
        let mut buf = Vec::new();

        let long_len = held.read(0, &mut buf).unwrap();
        assert_eq!(long_len, long_contents.len());
        assert_eq!(buf, long_contents);

        let short_len = held.read(1, &mut buf).unwrap();
        assert_eq!(short_len, 4);
        assert_eq!(buf, b"max\n".to_vec());
        assert!(
            held.scratch[short_len..].iter().all(|&byte| byte == b'A'),
            "scratch storage was zeroed or overwritten beyond the bytes read"
        );
    }

    #[test]
    fn physical_device_filter_counts_the_single_real_disk_once() {
        let temp = tempfile::tempdir().unwrap();
        for (name, dev, physical) in [
            ("nvme0n1", "259:0", true),
            ("dm-0", "254:0", false),
            ("zram0", "253:0", false),
        ] {
            let dir = temp.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("dev"), format!("{dev}\n")).unwrap();
            if physical {
                std::fs::create_dir(dir.join("device")).unwrap();
            }
        }
        let filter = DeviceFilter::from_sys_block(temp.path());
        let text = b"253:0 rbytes=100 wbytes=100\n259:0 rbytes=10 wbytes=20\n254:0 rbytes=10 wbytes=20\n259:0 rbytes=90\n";
        assert_eq!(
            crate::collect::parse::cgroup::io_stat_sum(text, filter.devices()).rbytes,
            10
        );
    }

    #[test]
    fn cgroup_root_targets_frame_and_absence_work() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(cgroup2_root(temp.path()), None);
        std::fs::write(temp.path().join("cgroup.controllers"), b"cpu memory").unwrap();
        assert_eq!(cgroup2_root(temp.path()), Some(temp.path().to_path_buf()));
        let group = temp.path().join("group");
        std::fs::create_dir(&group).unwrap();
        let mut collector = CgroupCollector {
            root: Some(temp.path().to_path_buf()),
            filter: DeviceFilter::default(),
            ..CgroupCollector::default()
        };
        collector.set_targets(&vec![PathBuf::from("group"); MAX_GROUPS + 1]);
        assert!(collector.truncated);
        let mut frame = MonitorFrame::default();
        collector.sample(&TickCtx::default(), &mut frame).unwrap();
        assert!(frame.sampled.contains(CollectorId::Cgroup));
        assert_eq!(frame.parts.cgroup.groups.len(), MAX_GROUPS);
        assert_eq!(
            collector.discover(&Env {
                cgroup_root: Some(temp.path().to_path_buf()),
                ..Env::default()
            }),
            Health::Ok
        );
        assert_eq!(
            collector.discover(&Env {
                cgroup_root: Some(temp.path().join("missing")),
                ..Env::default()
            }),
            Health::Absent(Absent::NotOnThisOs)
        );
    }

    #[test]
    fn targets_cannot_escape_root_and_empty_device_filter_is_unknown() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("cgroup.controllers"), b"cpu").unwrap();
        let mut collector = CgroupCollector {
            root: Some(temp.path().to_path_buf()),
            ..CgroupCollector::default()
        };
        collector.set_targets(&[
            PathBuf::from("group"),
            PathBuf::from("../outside"),
            PathBuf::from("/etc"),
        ]);
        assert_eq!(collector.targets, vec![temp.path().join("group")]);

        let group = temp.path().join("group");
        std::fs::create_dir(&group).unwrap();
        std::fs::write(group.join("io.stat"), b"259:0 rbytes=10\n").unwrap();
        let mut fs = CountingFs::default();
        let mut buf = Vec::new();
        let mut sample = CgroupSample::default();
        let mut path = group.clone();
        read_group(
            &mut fs,
            &DeviceFilter::default(),
            &mut buf,
            &mut sample,
            &mut path,
        );
        assert_eq!(sample.io, None);
    }

    #[test]
    fn targets_added_after_discovery_receive_held_memory_limit_files() {
        use crate::collect::model::cgroup::Limit;

        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("cgroup.controllers"), b"memory").unwrap();
        let group = temp.path().join("group");
        std::fs::create_dir(&group).unwrap();
        std::fs::write(group.join("memory.max"), b"8192\n").unwrap();
        std::fs::write(group.join("memory.high"), b"max\n").unwrap();
        let mut collector = CgroupCollector::default();
        assert_eq!(
            collector.discover(&Env {
                cgroup_root: Some(temp.path().to_path_buf()),
                ..Env::default()
            }),
            Health::Ok
        );
        collector.set_targets(&[PathBuf::from("group")]);
        let mut frame = MonitorFrame::default();
        collector.sample(&TickCtx::default(), &mut frame).unwrap();
        assert_eq!(frame.parts.cgroup.groups.len(), 1);
        assert_eq!(
            frame.parts.cgroup.groups[0].sample.mem_max,
            Some(Limit::Value(8192))
        );
        assert_eq!(
            frame.parts.cgroup.groups[0].sample.mem_high,
            Some(Limit::Max)
        );
    }

    #[test]
    fn one_gone_target_degrades_its_limits_without_failing_other_targets() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("cgroup.controllers"), b"memory").unwrap();
        for (name, max, high) in [
            ("first", b"8192\n" as &[u8], b"4096\n" as &[u8]),
            ("second", b"max\n" as &[u8], b"max\n" as &[u8]),
        ] {
            let group = temp.path().join(name);
            std::fs::create_dir(&group).unwrap();
            std::fs::write(group.join("memory.max"), max).unwrap();
            std::fs::write(group.join("memory.high"), high).unwrap();
        }
        let mut collector = CgroupCollector::default();
        collector.set_targets(&[PathBuf::from("first"), PathBuf::from("second")]);
        assert_eq!(
            collector.discover(&Env {
                cgroup_root: Some(temp.path().to_path_buf()),
                ..Env::default()
            }),
            Health::Ok
        );
        collector.held.reopen_needed[0] = true;
        let mut frame = MonitorFrame::default();
        collector.sample(&TickCtx::default(), &mut frame).unwrap();
        assert_eq!(frame.parts.cgroup.groups.len(), 2);
        assert_eq!(frame.parts.cgroup.groups[0].sample.mem_max, None);
        assert_eq!(frame.parts.cgroup.groups[0].sample.mem_high, None);
        assert_eq!(
            frame.parts.cgroup.groups[1].sample.mem_max,
            Some(crate::collect::model::cgroup::Limit::Max)
        );
        assert_eq!(
            frame.parts.cgroup.groups[1].sample.mem_high,
            Some(crate::collect::model::cgroup::Limit::Max)
        );
    }

    #[test]
    fn reads_cgroup_pressure_and_degrades_missing_or_malformed_files() {
        let temp = tempfile::tempdir().unwrap();
        let group = temp.path().join("group");
        std::fs::create_dir(&group).unwrap();
        std::fs::write(
            group.join("cpu.pressure"),
            b"some avg10=1.50 avg60=0.00 avg300=0.00 total=1234\nfull avg10=0.25 avg60=0.00 avg300=0.00 total=99\n",
        )
        .unwrap();
        std::fs::write(group.join("io.pressure"), b"garbage\n").unwrap();
        let mut fs = CountingFs::default();
        let mut buf = Vec::new();
        let mut sample = CgroupSample::default();
        let mut path = group;
        read_group(
            &mut fs,
            &DeviceFilter::default(),
            &mut buf,
            &mut sample,
            &mut path,
        );
        assert_eq!(
            sample.cpu_pressure,
            Some(crate::collect::model::cgroup::Pressure {
                some_avg10: Some(1.5),
                some_total_us: Some(1234),
                full_avg10: Some(0.25),
                full_total_us: Some(99),
            })
        );
        assert_eq!(sample.mem_pressure, None);
        assert_eq!(sample.io_pressure, None);
        assert_eq!(fs.0, 11);
    }
}
