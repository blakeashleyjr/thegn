//! Linux native backend for process sampling.

use std::time::{Duration, Instant};

use sysinfo::Pid;

use crate::collect::ProcSampleRequest as SampleRequest;
use crate::procs::{
    ProcOwner, ProcOwnerSummary, ProcOwnerTotals, ProcSample, ProcSnapshot, ProcSummary,
};
use crate::procs_fs::ProcFs;
use crate::procs_linux::{ProcTable, RealProcFs, clock_ticks_per_second, kept_max_from_rlimit};
use crate::procs_model::ProcState;

const TOP_N: usize = 32;
const MAX_ANCESTRY: usize = 16;

#[derive(Debug)]
pub(crate) enum ProcBackend {
    Sysinfo,
    Native(Box<NativeBackend<RealProcFs>>),
}

impl ProcBackend {
    pub(crate) fn new() -> Self {
        match RealProcFs::new() {
            Ok(fs) => Self::Native(Box::new(NativeBackend::new(fs))),
            Err(_) => Self::Sysinfo,
        }
    }

    pub(crate) fn reset(&mut self, primed: &mut bool) {
        match self {
            Self::Native(native) => reset_with(native, primed),
            Self::Sysinfo => *primed = false,
        }
    }

    pub(crate) fn sample(
        &mut self,
        request: SampleRequest<'_>,
        primed: &mut bool,
    ) -> Option<ProcSnapshot> {
        let Self::Native(native) = self else {
            return None;
        };
        let (snapshot, _successful) = sample_with(
            native,
            request,
            Instant::now(),
            sysinfo::System::uptime().unwrap_or_default(),
            primed,
        );
        Some(snapshot)
    }
}

pub(crate) struct NativeBackend<F: ProcFs> {
    table: ProcTable<F>,
    boot_time: Option<u64>,
    ticks_per_second: Option<u64>,
    page_size: Option<u64>,
    previous_pids: Vec<u32>,
    previous_ids: Vec<(u32, u64)>,
    current_ids: Vec<(u32, u64)>,
    has_previous_ids: bool,
    pass_time: Duration,
    last_sample: Option<Instant>,
    scratch: Vec<(Pid, f32, u64)>,
    scopes: super::slice_scopes::SliceScopes,
}

impl NativeBackend<RealProcFs> {
    fn new(fs: RealProcFs) -> Self {
        Self::with(
            fs,
            kept_max_from_rlimit(),
            read_boot_time(),
            clock_ticks_per_second(),
            page_size(),
        )
        .with_scopes(super::slice_scopes::SliceScopes::system())
    }
}

impl<F: ProcFs> std::fmt::Debug for NativeBackend<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeBackend").finish_non_exhaustive()
    }
}

impl<F: ProcFs> NativeBackend<F> {
    fn with(
        fs: F,
        kept_max: usize,
        boot_time: Option<u64>,
        ticks_per_second: Option<u64>,
        page_size: Option<u64>,
    ) -> Self {
        Self {
            table: ProcTable::with_kept_max(fs, kept_max),
            boot_time,
            ticks_per_second,
            page_size,
            previous_pids: Vec::new(),
            previous_ids: Vec::new(),
            current_ids: Vec::new(),
            has_previous_ids: false,
            pass_time: Duration::ZERO,
            last_sample: None,
            scratch: Vec::new(),
            // Fixtures never read the host's cgroups; the live backend opts in.
            scopes: super::slice_scopes::SliceScopes::disabled(),
        }
    }

    fn with_scopes(mut self, scopes: super::slice_scopes::SliceScopes) -> Self {
        self.scopes = scopes;
        self
    }

    /// Releases all per-process descriptors and clears CPU sampling state.
    /// The `RealProcFs` root directory descriptor remains open with the backend.
    pub(crate) fn reset(&mut self) {
        self.table.reset();
        self.previous_pids.clear();
        self.previous_ids.clear();
        self.current_ids.clear();
        self.has_previous_ids = false;
        self.pass_time = Duration::ZERO;
        self.last_sample = None;
        self.scratch.clear();
        self.scopes.reset();
    }
}

fn reset_with<F: ProcFs>(native: &mut NativeBackend<F>, primed: &mut bool) {
    native.reset();
    *primed = false;
}

fn sample_with<F: ProcFs>(
    native: &mut NativeBackend<F>,
    mut request: SampleRequest<'_>,
    now: Instant,
    uptime_secs: u64,
    primed: &mut bool,
) -> (ProcSnapshot, bool) {
    if let Some(previous) = native.last_sample {
        native.pass_time = native
            .pass_time
            .saturating_add(now.saturating_duration_since(previous));
    }
    native.last_sample = Some(now);
    if native
        .table
        .pass(native.pass_time, &native.previous_pids)
        .is_err()
    {
        return (
            ProcSnapshot {
                enabled: true,
                primed: false,
                ..ProcSnapshot::default()
            },
            false,
        );
    }
    request.primed = *primed;
    let mut snapshot = project_native_table(native, request, uptime_secs).0;
    // Same popup-gated pass: one read_dir of thegn.slice plus two small reads
    // per scope.
    if let Some(summary) = snapshot.summary.as_mut() {
        summary.scopes = native.scopes.sample(now);
    }
    *primed = true;
    (snapshot, true)
}

fn project_native_table<F: ProcFs>(
    native: &mut NativeBackend<F>,
    request: SampleRequest<'_>,
    uptime_secs: u64,
) -> (ProcSnapshot, Vec<Pid>) {
    let table = &native.table;
    let live = table.entries().iter().filter(|entry| !entry.ghost).count();
    let mut summary = ProcSummary {
        tasks: live,
        new: None,
        exited: None,
        ..ProcSummary::default()
    };
    native.current_ids.clear();
    native.current_ids.reserve(live);
    let mut owners = ProcOwnerSummary {
        ui: owner_totals(native.page_size),
        daemon: owner_totals(native.page_size),
        panes: owner_totals(native.page_size),
        other: owner_totals(native.page_size),
    };
    let mut cpu_samples = [0_usize; 4];
    // Per-pane split of the `panes` bucket: (pane id, totals, cpu sample count),
    // kept sorted by pane id. Bounded by the pane count.
    let mut per_pane: Vec<(u32, ProcOwnerTotals, usize)> = Vec::new();
    for entry in table.entries().iter().filter(|entry| !entry.ghost) {
        let stat = &entry.stat;
        native.current_ids.push((entry.id.pid, stat.starttime));
        summary.threads = summary.threads.saturating_add(stat.num_threads);
        summary.kernel_threads += usize::from(stat.is_kthread() || stat.ppid == 2);
        match stat.state {
            ProcState::Running => summary.running += 1,
            ProcState::Sleeping => summary.sleeping += 1,
            ProcState::DiskSleep => summary.disk_sleep += 1,
            ProcState::Zombie => summary.zombies += 1,
            ProcState::Stopped | ProcState::TracingStop => summary.stopped += 1,
            ProcState::Idle => summary.idle += 1,
            _ => {}
        }
        let owner = owner_of_table(
            table,
            entry.id.pid,
            request.self_pid,
            request.daemon_pid,
            request.pane_pids,
        );
        let (totals, cpu_sample_count) = match owner {
            ProcOwner::ThegnSelf => (&mut owners.ui, &mut cpu_samples[0]),
            ProcOwner::ThegnDaemon => (&mut owners.daemon, &mut cpu_samples[1]),
            ProcOwner::Pane(_) => (&mut owners.panes, &mut cpu_samples[2]),
            ProcOwner::Other => (&mut owners.other, &mut cpu_samples[3]),
        };
        let cpu = entry.cpu_delta.and_then(|delta| delta.percent);
        let rss = native.page_size.and_then(|page_size| {
            u64::try_from(stat.rss_pages.max(0))
                .ok()
                .and_then(|pages| pages.checked_mul(page_size))
        });
        fold_owner_totals(totals, cpu_sample_count, cpu, rss);
        if let ProcOwner::Pane(pane) = owner {
            let slot = match per_pane.binary_search_by_key(&pane, |row| row.0) {
                Ok(index) => index,
                Err(index) => {
                    per_pane.insert(index, (pane, owner_totals(native.page_size), 0));
                    index
                }
            };
            let (_, pane_totals, pane_samples) = &mut per_pane[slot];
            fold_owner_totals(pane_totals, pane_samples, cpu, rss);
        }
    }
    native.current_ids.sort_unstable();
    if native.has_previous_ids {
        summary.new = Some(
            native
                .current_ids
                .iter()
                .filter(|identity| native.previous_ids.binary_search(identity).is_err())
                .count(),
        );
        summary.exited = Some(
            native
                .previous_ids
                .iter()
                .filter(|identity| native.current_ids.binary_search(identity).is_err())
                .count(),
        );
    }
    std::mem::swap(&mut native.previous_ids, &mut native.current_ids);
    native.has_previous_ids = true;
    if cpu_samples[0] == 0 {
        owners.ui.cpu_pct = None;
    }
    if cpu_samples[1] == 0 {
        owners.daemon.cpu_pct = None;
    }
    if cpu_samples[2] == 0 {
        owners.panes.cpu_pct = None;
    }
    if cpu_samples[3] == 0 {
        owners.other.cpu_pct = None;
    }
    summary.owners = owners;
    summary.pane_totals = per_pane
        .into_iter()
        .map(|(pane, mut totals, samples)| {
            if samples == 0 {
                totals.cpu_pct = None;
            }
            (pane, totals)
        })
        .collect();
    native.scratch.clear();
    native.scratch.reserve(live);
    for entry in table.entries().iter().filter(|entry| !entry.ghost) {
        native.scratch.push((
            Pid::from_u32(entry.id.pid),
            entry
                .cpu_delta
                .and_then(|delta| delta.percent)
                .unwrap_or(0.0) as f32,
            native
                .page_size
                .map(|size| rss_bytes(entry.stat.rss_pages, size))
                .unwrap_or(0),
        ));
    }
    let chosen = choose_top(&mut native.scratch, request.rows.max(TOP_N));
    let procs = chosen
        .iter()
        .filter_map(|pid| {
            let index = table
                .entries()
                .binary_search_by_key(&pid.as_u32(), |entry| entry.id.pid)
                .ok()?;
            let entry = &table.entries()[index];
            if entry.ghost {
                return None;
            }
            let name = entry.stat.comm.to_string_lossy();
            let start_time = native
                .boot_time
                .and_then(|btime| {
                    native.ticks_per_second.and_then(|hz| {
                        crate::procs_parse::start_unix_secs(entry.stat.starttime, hz, btime)
                    })
                })
                .unwrap_or(0);
            let run_secs = native
                .ticks_per_second
                .filter(|hz| *hz > 0)
                .map(|hz| uptime_secs.saturating_sub(entry.stat.starttime / hz))
                .unwrap_or(0);
            Some(ProcSample {
                pid: entry.id.pid,
                ppid: (entry.stat.ppid != 0).then_some(entry.stat.ppid),
                start_time,
                start_ticks: Some(entry.stat.starttime),
                name: name.chars().take(32).collect(),
                cpu_pct: entry
                    .cpu_delta
                    .and_then(|delta| delta.percent)
                    .map(|percent| percent as f32),
                rss_bytes: native
                    .page_size
                    .map(|size| rss_bytes(entry.stat.rss_pages, size))
                    .unwrap_or(0),
                run_secs,
                owner: owner_of_table(
                    table,
                    entry.id.pid,
                    request.self_pid,
                    request.daemon_pid,
                    request.pane_pids,
                ),
            })
        })
        .collect();
    native.previous_pids.clear();
    native
        .previous_pids
        .extend(chosen.iter().map(|pid| pid.as_u32()));
    (
        ProcSnapshot {
            procs,
            total: live,
            primed: request.primed,
            enabled: true,
            summary: Some(summary),
        },
        chosen,
    )
}

/// Resident bytes for a `/proc/<pid>/stat` RSS page count. A negative or
/// corrupt count clamps to zero and an overflowing product saturates, so a bad
/// stat line can never panic (debug) or wrap (release).
fn rss_bytes(rss_pages: i64, page_size: u64) -> u64 {
    u64::try_from(rss_pages.max(0))
        .unwrap_or(0)
        .saturating_mul(page_size)
}

/// Fold one process into an owner bucket. CPU counts only when a delta
/// exists; one unreadable RSS makes the bucket's RSS unknown.
fn fold_owner_totals(
    totals: &mut ProcOwnerTotals,
    cpu_sample_count: &mut usize,
    cpu: Option<f64>,
    rss: Option<u64>,
) {
    totals.count += 1;
    if let Some(cpu) = cpu {
        totals.cpu_pct = totals.cpu_pct.map(|total| total + cpu);
        *cpu_sample_count += 1;
    }
    if let Some(rss) = rss {
        if let Some(total) = &mut totals.rss_bytes {
            *total = total.saturating_add(rss);
        }
    } else {
        totals.rss_bytes = None;
    }
}

fn owner_totals(page_size: Option<u64>) -> ProcOwnerTotals {
    ProcOwnerTotals {
        count: 0,
        cpu_pct: Some(0.0),
        rss_bytes: page_size.map(|_| 0),
    }
}

fn owner_of_table<F: ProcFs>(
    table: &ProcTable<F>,
    pid: u32,
    self_pid: u32,
    daemon_pid: Option<u32>,
    pane_pids: &[(u32, u32)],
) -> ProcOwner {
    let mut current = pid;
    for _ in 0..MAX_ANCESTRY {
        if current == self_pid {
            return ProcOwner::ThegnSelf;
        }
        if Some(current) == daemon_pid {
            return ProcOwner::ThegnDaemon;
        }
        if let Some((_, pane)) = pane_pids.iter().find(|(pane_pid, _)| *pane_pid == current) {
            return ProcOwner::Pane(*pane);
        }
        let parent = table
            .entries()
            .binary_search_by_key(&current, |entry| entry.id.pid)
            .ok()
            .and_then(|index| {
                let entry = &table.entries()[index];
                (!entry.ghost).then_some(entry.stat.ppid)
            });
        match parent {
            Some(parent) if parent != current => current = parent,
            _ => break,
        }
    }
    ProcOwner::Other
}

fn read_boot_time() -> Option<u64> {
    let contents = match std::fs::read("/proc/stat") {
        Ok(contents) => contents,
        Err(_) => return None,
    };
    contents.split(|byte| *byte == b'\n').find_map(|line| {
        let mut fields = line.split(|byte| byte.is_ascii_whitespace());
        (fields.next() == Some(b"btime".as_slice()))
            .then(|| fields.find(|field| !field.is_empty()))
            .flatten()
            .and_then(|field| std::str::from_utf8(field).ok()?.parse().ok())
    })
}

fn page_size() -> Option<u64> {
    // SAFETY: sysconf takes a valid name constant and has no memory-safety preconditions; a
    // negative result is rejected by the caller.
    let value = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    u64::try_from(value).ok().filter(|value| *value > 0)
}

fn choose_top(scratch: &mut [(Pid, f32, u64)], keep: usize) -> Vec<Pid> {
    let n = keep.min(scratch.len());
    let mut chosen = Vec::with_capacity(n * 2);
    if n > 0 {
        scratch.select_nth_unstable_by(n - 1, |a, b| {
            b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0))
        });
        chosen.extend(scratch[..n].iter().map(|(pid, _, _)| *pid));
        scratch.select_nth_unstable_by(n - 1, |a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        chosen.extend(scratch[..n].iter().map(|(pid, _, _)| *pid));
    }
    crate::procs::dedup_pids(chosen)
}

#[cfg(test)]
#[path = "proc_backend_tests.rs"]
mod tests;
