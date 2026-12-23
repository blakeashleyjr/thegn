//! Linux `/proc/softirqs` and `/proc/interrupts` collector.
use super::procfile::ProcFile;
use crate::collect::{
    CollectError, Collector, CollectorId, TickCtx, delta,
    env::Env,
    frame::MonitorFrame,
    health::{Absent, Health},
    model::cpu_irq::{CoreIrqSample, NumericIrqTop, SoftirqTop},
    parse::{
        MAX_CPUS,
        interrupts::{self, InterruptsTable},
        softirqs::{self, SoftirqTable},
    },
    schedule::Cadence,
};
use std::{
    io,
    path::{Path, PathBuf},
};

pub struct CpuIrqCollector {
    soft_path: PathBuf,
    irq_path: PathBuf,
    soft_file: Option<ProcFile>,
    irq_file: Option<ProcFile>,
    soft: Box<SoftirqTable>,
    previous_soft: Box<SoftirqTable>,
    irq: InterruptsTable,
    previous_irq: InterruptsTable,
    previous_ms: Option<u64>,
    primed: bool,
    #[cfg(test)]
    reads: usize,
    #[cfg(test)]
    opens: usize,
}
impl CpuIrqCollector {
    pub fn new() -> Self {
        Self::at("/proc/softirqs", "/proc/interrupts")
    }
    pub fn at(soft_path: impl AsRef<Path>, irq_path: impl AsRef<Path>) -> Self {
        Self {
            soft_path: soft_path.as_ref().to_path_buf(),
            irq_path: irq_path.as_ref().to_path_buf(),
            soft_file: None,
            irq_file: None,
            soft: Box::default(),
            previous_soft: Box::default(),
            irq: InterruptsTable::with_capacity(),
            previous_irq: InterruptsTable::with_capacity(),
            previous_ms: None,
            primed: false,
            #[cfg(test)]
            reads: 0,
            #[cfg(test)]
            opens: 0,
        }
    }
    fn read(&mut self) -> Result<(), CollectError> {
        let soft_file = self.soft_file.as_mut().ok_or(CollectError::Gone)?;
        let soft = &mut *self.soft;
        #[cfg(test)]
        {
            self.reads += 1;
        }
        match soft_file
            .read_all()
            .map(|bytes| softirqs::parse(bytes, soft))
        {
            Ok(true) => (),
            Ok(false) => return Err(CollectError::Parse("/proc/softirqs")),
            Err(error) => {
                return Err(if soft_file.needs_reopen() {
                    CollectError::Gone
                } else {
                    error.into()
                });
            }
        }
        let irq_file = self.irq_file.as_mut().ok_or(CollectError::Gone)?;
        let irq = &mut self.irq;
        #[cfg(test)]
        {
            self.reads += 1;
        }
        match irq_file
            .read_all()
            .map(|bytes| interrupts::parse(bytes, irq))
        {
            Ok(true) => Ok(()),
            Ok(false) => Err(CollectError::Parse("/proc/interrupts")),
            Err(error) => Err(if irq_file.needs_reopen() {
                CollectError::Gone
            } else {
                error.into()
            }),
        }
    }
}
impl Default for CpuIrqCollector {
    fn default() -> Self {
        Self::new()
    }
}
impl Collector for CpuIrqCollector {
    fn id(&self) -> CollectorId {
        CollectorId::CpuIrq
    }
    fn cadence(&self) -> Cadence {
        Cadence::Every(5)
    }
    fn discover(&mut self, _env: &Env) -> Health {
        self.close();
        #[cfg(test)]
        {
            self.opens += 1;
        }
        let soft = match ProcFile::open(&self.soft_path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Health::Absent(Absent::NotOnThisOs);
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Health::Absent(Absent::NoPermission);
            }
            Err(_) => return Health::Warming.after_error(0),
        };
        #[cfg(test)]
        {
            self.opens += 1;
        }
        let irq = match ProcFile::open(&self.irq_path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Health::Absent(Absent::NotOnThisOs);
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Health::Absent(Absent::NoPermission);
            }
            Err(_) => return Health::Warming.after_error(0),
        };
        self.soft_file = Some(soft);
        self.irq_file = Some(irq);
        match self.read() {
            Ok(()) => {
                self.primed = false;
                Health::Warming
            }
            Err(_) => {
                self.close();
                Health::Warming.after_error(0)
            }
        }
    }
    fn sample(&mut self, ctx: &TickCtx, frame: &mut MonitorFrame) -> Result<(), CollectError> {
        self.read()?;
        let previous_ms = self.previous_ms;
        let part = &mut frame.parts.cpu_irq;
        part.cores.clear();
        part.numeric_top.clear();
        part.softirq_top = [SoftirqTop::default(); 3];
        part.thr_per_s = None;
        part.mce_per_s = None;
        part.dfr_per_s = None;
        let mut soft_order: [usize; 10] = std::array::from_fn(|row| row);
        let mut soft_totals = [None; 10];
        let soft_old_columns =
            columns_by_cpu(&self.previous_soft.cpu_ids[..self.previous_soft.cpu_count]);
        let irq_current_columns =
            columns_by_cpu(&self.irq.cpu_ids[..self.irq.cpu_count]);
        let irq_old_columns =
            columns_by_cpu(&self.previous_irq.cpu_ids[..self.previous_irq.cpu_count]);
        if self.primed {
            for (row, total) in soft_totals.iter_mut().enumerate() {
                *total = soft_total_rate(
                    &self.soft,
                    &self.previous_soft,
                    row,
                    &soft_old_columns,
                    previous_ms,
                    ctx.now_ms,
                );
            }
            soft_order.sort_by(|left, right| {
                soft_totals[*right]
                    .partial_cmp(&soft_totals[*left])
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            for (slot, &row) in soft_order[..part.softirq_top.len()].iter().enumerate() {
                part.softirq_top[slot] = SoftirqTop {
                    name_hash: interrupts::name_hash(softirqs::TYPES[row]),
                    total_per_s: soft_totals[row],
                };
            }
        }
        for (current_col, &cpu_id) in self.soft.cpu_ids[..self.soft.cpu_count]
            .iter()
            .enumerate()
        {
            let mut core = CoreIrqSample {
                id: cpu_id,
                ..CoreIrqSample::default()
            };
            if self.primed {
                for (slot, &row) in soft_order[..core.softirq_per_s.len()].iter().enumerate() {
                    core.softirq_per_s[slot] = soft_cell_rate(
                        &self.soft,
                        &self.previous_soft,
                        row,
                        current_col,
                        &soft_old_columns,
                        previous_ms,
                        ctx.now_ms,
                    );
                }
                let irq_current_col = column_of(&irq_current_columns, cpu_id);
                let irq_old_col = column_of(&irq_old_columns, cpu_id);
                core.res_per_s = named_cell_rate(
                    &self.irq,
                    &self.previous_irq,
                    b"RES",
                    irq_current_col,
                    irq_old_col,
                    previous_ms,
                    ctx.now_ms,
                );
                core.cal_per_s = named_cell_rate(
                    &self.irq,
                    &self.previous_irq,
                    b"CAL",
                    irq_current_col,
                    irq_old_col,
                    previous_ms,
                    ctx.now_ms,
                );
                core.tlb_per_s = named_cell_rate(
                    &self.irq,
                    &self.previous_irq,
                    b"TLB",
                    irq_current_col,
                    irq_old_col,
                    previous_ms,
                    ctx.now_ms,
                );
                core.loc_per_s = named_cell_rate(
                    &self.irq,
                    &self.previous_irq,
                    b"LOC",
                    irq_current_col,
                    irq_old_col,
                    previous_ms,
                    ctx.now_ms,
                );
            }
            part.cores.push(core);
        }
        if self.primed {
            part.thr_per_s = named_total_rate(
                &self.irq,
                &self.previous_irq,
                b"THR",
                &irq_old_columns,
                previous_ms,
                ctx.now_ms,
            );
            part.mce_per_s = named_total_rate(
                &self.irq,
                &self.previous_irq,
                b"MCE",
                &irq_old_columns,
                previous_ms,
                ctx.now_ms,
            );
            part.dfr_per_s = named_total_rate(
                &self.irq,
                &self.previous_irq,
                b"DFR",
                &irq_old_columns,
                previous_ms,
                ctx.now_ms,
            );
            for row in &self.irq.numeric {
                let Some(previous) = self
                    .previous_irq
                    .numeric
                    .iter()
                    .find(|old| old.irq == row.irq)
                else {
                    continue;
                };
                if let Some(per_s) = irq_row_total_rate(
                    &self.irq,
                    &self.previous_irq,
                    row,
                    previous,
                    &irq_old_columns,
                    previous_ms,
                    ctx.now_ms,
                ) {
                    insert_top(
                        &mut part.numeric_top,
                        NumericIrqTop {
                            irq: row.irq,
                            per_s: Some(per_s),
                        },
                    );
                }
            }
        }
        std::mem::swap(&mut self.soft, &mut self.previous_soft);
        std::mem::swap(&mut self.irq, &mut self.previous_irq);
        self.previous_ms = Some(ctx.now_ms);
        self.primed = true;
        frame.sampled.insert(CollectorId::CpuIrq);
        Ok(())
    }
    fn close(&mut self) {
        self.soft_file = None;
        self.irq_file = None;
        self.previous_ms = None;
        self.primed = false;
        *self.previous_soft = SoftirqTable::default();
    }
}
/// Counter delta. Kernels that keep these counters in 32 bits wrap them at
/// `u32::MAX`; that wrap is honoured only when both readings fit in `u32` and
/// the previous one was near the top. Wider counters going backwards are a
/// reset, never a wrap.
fn counter_delta(current: u64, previous: u64) -> Option<u64> {
    if current >= previous {
        return Some(current - previous);
    }
    let (Ok(current), Ok(previous)) = (u32::try_from(current), u32::try_from(previous)) else {
        return None;
    };
    (previous > 0xC000_0000).then(|| u64::from(current.wrapping_sub(previous)))
}

fn rate_from_delta(delta: u64, previous_ms: Option<u64>, now_ms: u64) -> Option<f64> {
    delta::rate(delta, 0, previous_ms, now_ms)
}

#[cfg(test)]
thread_local! {
    static CPU_COLUMN_BUILD_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CPU_COLUMN_LOOKUP_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_cpu_column_work() {
    CPU_COLUMN_BUILD_WORK.with(|work| work.set(0));
    CPU_COLUMN_LOOKUP_WORK.with(|work| work.set(0));
}

#[cfg(test)]
fn cpu_column_work() -> (usize, usize) {
    (
        CPU_COLUMN_BUILD_WORK.with(|work| work.get()),
        CPU_COLUMN_LOOKUP_WORK.with(|work| work.get()),
    )
}

fn columns_by_cpu(ids: &[u16]) -> [Option<u16>; MAX_CPUS] {
    #[cfg(test)]
    CPU_COLUMN_BUILD_WORK.with(|work| work.set(work.get().saturating_add(ids.len())));
    let mut columns = [None; MAX_CPUS];
    for (col, &id) in ids.iter().enumerate() {
        if let Some(slot) = columns.get_mut(usize::from(id))
            && let Ok(col) = u16::try_from(col)
        {
            *slot = Some(col);
        }
    }
    columns
}

fn column_of(columns: &[Option<u16>; MAX_CPUS], id: u16) -> Option<usize> {
    #[cfg(test)]
    CPU_COLUMN_LOOKUP_WORK.with(|work| work.set(work.get().saturating_add(1)));
    columns
        .get(usize::from(id))
        .copied()
        .flatten()
        .map(usize::from)
}

fn soft_cell_rate(
    current: &SoftirqTable,
    old: &SoftirqTable,
    row: usize,
    current_col: usize,
    old_columns: &[Option<u16>; MAX_CPUS],
    then: Option<u64>,
    now: u64,
) -> Option<f64> {
    let id = current.cpu_ids[current_col];
    let old_col = column_of(old_columns, id)?;
    rate_from_delta(
        counter_delta(current.counts[row][current_col], old.counts[row][old_col])?,
        then,
        now,
    )
}

fn soft_total_rate(
    current: &SoftirqTable,
    old: &SoftirqTable,
    row: usize,
    old_columns: &[Option<u16>; MAX_CPUS],
    then: Option<u64>,
    now: u64,
) -> Option<f64> {
    if current.truncated || old.truncated {
        return None;
    }
    let mut delta = 0_u64;
    for (col, &id) in current.cpu_ids[..current.cpu_count].iter().enumerate() {
        let old_col = column_of(old_columns, id)?;
        delta = delta.checked_add(counter_delta(
            current.counts[row][col],
            old.counts[row][old_col],
        )?)?;
    }
    rate_from_delta(delta, then, now)
}
fn named_cell_rate(
    current: &InterruptsTable,
    previous: &InterruptsTable,
    name: &[u8],
    current_col: Option<usize>,
    old_col: Option<usize>,
    previous_ms: Option<u64>,
    now_ms: u64,
) -> Option<f64> {
    let current_col = current_col?;
    let old_col = old_col?;
    let hash = interrupts::name_hash(name);
    let current_row = current.named.iter().find(|row| row.hash == hash)?;
    let old_row = previous.named.iter().find(|row| row.hash == hash)?;
    rate_from_delta(
        counter_delta(
            *current_row.counts.get(current_col)?,
            *old_row.counts.get(old_col)?,
        )?,
        previous_ms,
        now_ms,
    )
}
fn named_total_rate(
    current: &InterruptsTable,
    previous: &InterruptsTable,
    name: &[u8],
    old_columns: &[Option<u16>; MAX_CPUS],
    previous_ms: Option<u64>,
    now_ms: u64,
) -> Option<f64> {
    if current.truncated || previous.truncated {
        return None;
    }
    let hash = interrupts::name_hash(name);
    let current_row = current.named.iter().find(|row| row.hash == hash)?;
    let old_row = previous.named.iter().find(|row| row.hash == hash)?;
    irq_named_total_rate(
        current,
        previous,
        current_row,
        old_row,
        old_columns,
        previous_ms,
        now_ms,
    )
}

fn irq_named_total_rate(
    current: &InterruptsTable,
    previous: &InterruptsTable,
    row: &interrupts::NamedRow,
    old: &interrupts::NamedRow,
    old_columns: &[Option<u16>; MAX_CPUS],
    then: Option<u64>,
    now: u64,
) -> Option<f64> {
    irq_columns_total_rate(
        current,
        previous,
        &row.counts,
        &old.counts,
        old_columns,
        then,
        now,
    )
}

fn irq_row_total_rate(
    current: &InterruptsTable,
    previous: &InterruptsTable,
    row: &interrupts::IrqRow,
    old: &interrupts::IrqRow,
    old_columns: &[Option<u16>; MAX_CPUS],
    then: Option<u64>,
    now: u64,
) -> Option<f64> {
    irq_columns_total_rate(
        current,
        previous,
        &row.counts,
        &old.counts,
        old_columns,
        then,
        now,
    )
}

fn irq_columns_total_rate(
    current: &InterruptsTable,
    previous: &InterruptsTable,
    counts: &[u64],
    old_counts: &[u64],
    old_columns: &[Option<u16>; MAX_CPUS],
    then: Option<u64>,
    now: u64,
) -> Option<f64> {
    if current.truncated || previous.truncated {
        return None;
    }
    let mut delta = 0_u64;
    for (col, &id) in current.cpu_ids[..current.cpu_count].iter().enumerate() {
        let old_col = column_of(old_columns, id)?;
        delta = delta.checked_add(counter_delta(*counts.get(col)?, *old_counts.get(old_col)?)?)?;
    }
    rate_from_delta(delta, then, now)
}
fn insert_top(top: &mut Vec<NumericIrqTop>, value: NumericIrqTop) {
    let index = top
        .iter()
        .position(|item| item.per_s.unwrap_or(0.0) < value.per_s.unwrap_or(0.0))
        .unwrap_or(top.len());
    if index < 5 {
        top.insert(index, value);
        if top.len() > 5 {
            top.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CpuIrqCollector;
    use crate::collect::parse::interrupts;
    use crate::collect::{Collector, TickCtx, env::Env, frame::MonitorFrame, health::Health};
    use std::{fs, os::unix::fs::FileExt};
    #[test]
    fn held_files_prime_then_publish_rates_and_backwards_cells_are_none() {
        let dir = crate::collect::linux::private_tempdir();
        let soft = dir.path().join("softirqs");
        let irq = dir.path().join("interrupts");
        fs::write(&soft, b" CPU0 CPU1\nTIMER: 10 20\nNET_RX: 20 40\n").unwrap();
        fs::write(&irq, b" CPU0 CPU1\nRES: 10 20\nCAL: 10 20\nTLB: 10 20\nLOC: 10 20\nTHR: 1 2\nMCE: 1 2\nDFR: 1 2\n7: 10 20 device\n").unwrap();
        let mut collector = CpuIrqCollector::at(&soft, &irq);
        assert_eq!(collector.discover(&Env::default()), Health::Warming);
        assert_eq!(collector.opens, 2);
        assert_eq!(collector.reads, 2);
        let mut frame = MonitorFrame::default();
        collector
            .sample(
                &TickCtx {
                    tick: 1,
                    now_ms: 1000,
                },
                &mut frame,
            )
            .unwrap();
        assert_eq!(collector.reads, 4);
        assert_eq!(collector.opens, 2);
        assert_eq!(frame.parts.cpu_irq.cores[0].res_per_s, None);
        let write = |path: &std::path::Path, bytes: &[u8]| {
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_len(0).unwrap();
            file.write_all_at(bytes, 0).unwrap();
        };
        write(&soft, b" CPU0 CPU1\nTIMER: 20 30\nNET_RX: 25 45\n");
        write(&irq, b" CPU0 CPU1\nRES: 20 30\nCAL: 20 30\nTLB: 20 30\nLOC: 20 30\nTHR: 3 4\nMCE: 3 4\nDFR: 3 4\n7: 20 30 device\n");
        collector
            .sample(
                &TickCtx {
                    tick: 2,
                    now_ms: 6001,
                },
                &mut frame,
            )
            .unwrap();
        assert_eq!(collector.reads, 6);
        assert_eq!(collector.opens, 2);
        assert_eq!(
            frame.parts.cpu_irq.cores[0].res_per_s,
            Some(1.9996000799840032)
        );
        assert_eq!(
            frame.parts.cpu_irq.cores[0].softirq_per_s[0],
            Some(1.9996000799840032)
        );
        assert_eq!(frame.parts.cpu_irq.thr_per_s, Some(0.7998400319936013));
        assert_eq!(
            frame.parts.cpu_irq.numeric_top[0].per_s,
            Some(3.9992001599680064)
        );
        write(&soft, b" CPU0 CPU1\nTIMER: 5 50\nNET_RX: 30 50\n");
        write(&irq, b" CPU0 CPU1\nRES: 30 40\nCAL: 30 40\nTLB: 30 40\nLOC: 30 40\nTHR: 4 5\nMCE: 4 5\nDFR: 4 5\n7: 30 40 device\n");
        collector
            .sample(
                &TickCtx {
                    tick: 3,
                    now_ms: 11002,
                },
                &mut frame,
            )
            .unwrap();
        let timer_slot = frame
            .parts
            .cpu_irq
            .softirq_top
            .iter()
            .position(|top| top.name_hash == interrupts::name_hash(b"TIMER"));
        if let Some(slot) = timer_slot {
            assert_eq!(frame.parts.cpu_irq.softirq_top[slot].total_per_s, None);
            assert_eq!(frame.parts.cpu_irq.cores[0].softirq_per_s[slot], None);
        }

        let mut previous = crate::collect::parse::softirqs::SoftirqTable::default();
        let mut current = crate::collect::parse::softirqs::SoftirqTable::default();
        assert!(crate::collect::parse::softirqs::parse(
            b" CPU0 CPU1\nTIMER: 20 30\n",
            &mut previous,
        ));
        assert!(crate::collect::parse::softirqs::parse(
            b" CPU0 CPU1\nTIMER: 5 50\n",
            &mut current,
        ));
        let old_columns = super::columns_by_cpu(&previous.cpu_ids[..previous.cpu_count]);
        assert_eq!(
            super::soft_cell_rate(
                &current,
                &previous,
                1,
                0,
                &old_columns,
                Some(6001),
                11002,
            ),
            None
        );
    }

    #[test]
    fn softirq_tables_swap_buffers_instead_of_copying_previous_sample() {
        let dir = tempfile::tempdir().unwrap();
        let soft = dir.path().join("softirqs");
        let irq = dir.path().join("interrupts");
        fs::write(&soft, b" CPU0\nTIMER: 1\n").unwrap();
        fs::write(&irq, b" CPU0\nRES: 1\n").unwrap();
        let mut collector = CpuIrqCollector::at(&soft, &irq);
        assert_eq!(collector.discover(&Env::default()), Health::Warming);
        let first_soft = collector.soft.counts.as_ptr();
        let first_previous = collector.previous_soft.counts.as_ptr();
        assert_ne!(first_soft, first_previous);
        let mut frame = MonitorFrame::default();
        collector
            .sample(
                &TickCtx {
                    tick: 1,
                    now_ms: 1000,
                },
                &mut frame,
            )
            .unwrap();
        assert_eq!(collector.soft.counts.as_ptr(), first_previous);
        assert_eq!(collector.previous_soft.counts.as_ptr(), first_soft);
        fs::write(&soft, b" CPU0\nTIMER: 2\n").unwrap();
        collector
            .sample(
                &TickCtx {
                    tick: 2,
                    now_ms: 2000,
                },
                &mut frame,
            )
            .unwrap();
        assert_eq!(
            collector.soft.counts.as_ptr(),
            first_soft,
            "softirq sample must reuse and swap the existing buffers instead of copying"
        );
        assert_eq!(collector.previous_soft.counts.as_ptr(), first_previous);
    }

    #[test]
    fn cpu_column_work_is_independent_of_irq_rows() {
        let cpus = crate::collect::parse::MAX_CPUS;
        let capture = |rows: usize, value: u64| {
            let mut soft = String::new();
            let mut irq = String::new();
            for cpu in 0..cpus {
                soft.push_str(&format!(" CPU{cpu}"));
                irq.push_str(&format!(" CPU{cpu}"));
            }
            soft.push_str("\nTIMER:");
            irq.push('\n');
            for _ in 0..cpus {
                soft.push_str(&format!(" {value}"));
            }
            soft.push('\n');
            for name in ["RES", "CAL", "TLB", "LOC", "THR", "MCE", "DFR"] {
                irq.push_str(name);
                irq.push(':');
                for _ in 0..cpus {
                    irq.push_str(&format!(" {value}"));
                }
                irq.push('\n');
            }
            for row in 0..rows {
                irq.push_str(&format!("{}:", 100 + row));
                for _ in 0..cpus {
                    irq.push_str(&format!(" {value}"));
                }
                irq.push('\n');
            }
            (soft, irq)
        };
        let write = |path: &std::path::Path, text: &str| {
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_len(0).unwrap();
            file.write_all_at(text.as_bytes(), 0).unwrap();
        };
        let measure = |rows: usize| {
            let dir = tempfile::tempdir().unwrap();
            let soft = dir.path().join("softirqs");
            let irq = dir.path().join("interrupts");
            let (soft_first, irq_first) = capture(rows, 1);
            fs::write(&soft, soft_first).unwrap();
            fs::write(&irq, irq_first).unwrap();
            let mut collector = CpuIrqCollector::at(&soft, &irq);
            assert_eq!(collector.discover(&Env::default()), Health::Warming);
            let mut frame = MonitorFrame::default();
            collector
                .sample(
                    &TickCtx {
                        tick: 1,
                        now_ms: 1000,
                    },
                    &mut frame,
                )
                .unwrap();
            let (soft_next, irq_next) = capture(rows, 2);
            write(&soft, &soft_next);
            write(&irq, &irq_next);
            super::reset_cpu_column_work();
            collector
                .sample(
                    &TickCtx {
                        tick: 2,
                        now_ms: 2000,
                    },
                    &mut frame,
                )
                .unwrap();
            super::cpu_column_work()
        };
        let (small_build, small_lookups) = measure(1);
        let (large_build, large_lookups) = measure(64);
        assert_eq!(small_build, 3 * cpus, "maps are built once per sample");
        assert_eq!(
            large_build, 3 * cpus,
            "map building must not depend on the number of IRQ rows"
        );
        assert_eq!(
            large_lookups - small_lookups,
            (64 - 1) * cpus,
            "each extra IRQ row costs one constant-time CPU-column lookup per CPU"
        );
    }

    #[test]
    fn truncated_cpu_columns_keep_cell_rates_but_omit_incomplete_totals() {
        let dir = crate::collect::linux::private_tempdir();
        let soft = dir.path().join("softirqs");
        let irq = dir.path().join("interrupts");
        let capture = |last: u32| {
            let mut soft_text = String::new();
            let mut irq_text = String::new();
            for cpu in 0..=crate::collect::parse::MAX_CPUS {
                soft_text.push_str(&format!(" CPU{cpu}"));
                irq_text.push_str(&format!(" CPU{cpu}"));
            }
            soft_text.push_str("\nTIMER:");
            irq_text.push_str("\nRES:");
            for cpu in 0..=crate::collect::parse::MAX_CPUS {
                let value = if cpu == crate::collect::parse::MAX_CPUS {
                    last
                } else {
                    0
                };
                soft_text.push_str(&format!(" {value}"));
                irq_text.push_str(&format!(" {value}"));
            }
            soft_text.push('\n');
            irq_text.push_str("\nTHR:");
            for cpu in 0..=crate::collect::parse::MAX_CPUS {
                let value = if cpu == crate::collect::parse::MAX_CPUS {
                    last
                } else {
                    0
                };
                irq_text.push_str(&format!(" {value}"));
            }
            irq_text.push_str("\n7:");
            for cpu in 0..=crate::collect::parse::MAX_CPUS {
                let value = if cpu == crate::collect::parse::MAX_CPUS {
                    last
                } else {
                    0
                };
                irq_text.push_str(&format!(" {value}"));
            }
            irq_text.push_str(" device\n");
            (soft_text, irq_text)
        };
        let (soft_first, irq_first) = capture(0);
        fs::write(&soft, soft_first.as_bytes()).unwrap();
        fs::write(&irq, irq_first.as_bytes()).unwrap();

        let mut collector = CpuIrqCollector::at(&soft, &irq);
        assert_eq!(collector.discover(&Env::default()), Health::Warming);
        let mut frame = MonitorFrame::default();
        collector
            .sample(
                &TickCtx {
                    tick: 1,
                    now_ms: 1000,
                },
                &mut frame,
            )
            .unwrap();

        let (soft_next, irq_next) = capture(1);
        let write = |path: &std::path::Path, text: &str| {
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_len(0).unwrap();
            file.write_at(text.as_bytes(), 0).unwrap();
        };
        write(&soft, &soft_next);
        write(&irq, &irq_next);
        collector
            .sample(
                &TickCtx {
                    tick: 2,
                    now_ms: 2000,
                },
                &mut frame,
            )
            .unwrap();

        let timer_slot = frame
            .parts
            .cpu_irq
            .softirq_top
            .iter()
            .position(|top| top.name_hash == interrupts::name_hash(b"TIMER"))
            .unwrap();
        assert_eq!(
            frame.parts.cpu_irq.softirq_top[timer_slot].total_per_s,
            None
        );
        assert_eq!(
            frame.parts.cpu_irq.cores[0].softirq_per_s[timer_slot],
            Some(0.0)
        );
        assert_eq!(frame.parts.cpu_irq.cores[0].res_per_s, Some(0.0));
        assert_eq!(frame.parts.cpu_irq.thr_per_s, None);
        assert!(frame.parts.cpu_irq.numeric_top.is_empty());
    }

    #[test]
    fn sparse_high_cpu_id_keeps_cell_rates_but_omits_incomplete_totals() {
        let dir = tempfile::tempdir().unwrap();
        let soft = dir.path().join("softirqs");
        let irq = dir.path().join("interrupts");
        fs::write(&soft, b" CPU0 CPU512\nTIMER: 10 100\n").unwrap();
        fs::write(
            &irq,
            b" CPU0 CPU512\nRES: 10 100\nCAL: 10 100\nTLB: 10 100\nLOC: 10 100\nTHR: 10 100\n7: 10 100 device\n",
        )
        .unwrap();
        let mut collector = CpuIrqCollector::at(&soft, &irq);
        assert_eq!(collector.discover(&Env::default()), Health::Warming);
        let mut frame = MonitorFrame::default();
        collector
            .sample(
                &TickCtx {
                    tick: 1,
                    now_ms: 1000,
                },
                &mut frame,
            )
            .unwrap();
        let write = |path: &std::path::Path, bytes: &[u8]| {
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_len(0).unwrap();
            file.write_at(bytes, 0).unwrap();
        };
        write(&soft, b" CPU0 CPU512\nTIMER: 10 200\n");
        write(
            &irq,
            b" CPU0 CPU512\nRES: 10 200\nCAL: 10 200\nTLB: 10 200\nLOC: 10 200\nTHR: 10 200\n7: 10 200 device\n",
        );
        collector
            .sample(
                &TickCtx {
                    tick: 2,
                    now_ms: 2000,
                },
                &mut frame,
            )
            .unwrap();

        assert_eq!(frame.parts.cpu_irq.cores.len(), 1);
        assert_eq!(frame.parts.cpu_irq.cores[0].id, 0);
        assert_eq!(frame.parts.cpu_irq.cores[0].res_per_s, Some(0.0));
        let timer_slot = frame
            .parts
            .cpu_irq
            .softirq_top
            .iter()
            .position(|top| top.name_hash == interrupts::name_hash(b"TIMER"))
            .unwrap();
        assert_eq!(
            frame.parts.cpu_irq.cores[0].softirq_per_s[timer_slot],
            Some(0.0)
        );
        assert_eq!(
            frame.parts.cpu_irq.softirq_top[timer_slot].total_per_s,
            None
        );
        assert_eq!(frame.parts.cpu_irq.thr_per_s, None);
        assert!(frame.parts.cpu_irq.numeric_top.is_empty());
    }

    #[test]
    fn ranks_all_softirq_types_for_top_three_and_core_rates() {
        let dir = crate::collect::linux::private_tempdir();
        let soft = dir.path().join("softirqs");
        let irq = dir.path().join("interrupts");
        fs::write(&soft, b" CPU0 CPU1\nHI: 0 0\nTIMER: 0 0\nNET_TX: 0 0\nNET_RX: 0 0\nBLOCK: 0 0\nIRQ_POLL: 0 0\nTASKLET: 0 0\nSCHED: 0 0\nHRTIMER: 0 0\nRCU: 0 0\n").unwrap();
        fs::write(
            &irq,
            b" CPU0 CPU1\nRES: 0 0\nCAL: 0 0\nTLB: 0 0\nLOC: 0 0\n",
        )
        .unwrap();

        let mut collector = CpuIrqCollector::at(&soft, &irq);
        assert_eq!(collector.discover(&Env::default()), Health::Warming);
        let mut frame = MonitorFrame::default();
        collector
            .sample(
                &TickCtx {
                    tick: 1,
                    now_ms: 1000,
                },
                &mut frame,
            )
            .unwrap();

        let write = |path: &std::path::Path, bytes: &[u8]| {
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_len(0).unwrap();
            file.write_at(bytes, 0).unwrap();
        };
        write(&soft, b" CPU0 CPU1\nHI: 1 0\nTIMER: 2 0\nNET_TX: 3 0\nNET_RX: 4 0\nBLOCK: 5 0\nIRQ_POLL: 6 0\nTASKLET: 7 0\nSCHED: 8 0\nHRTIMER: 9 0\nRCU: 100 0\n");
        collector
            .sample(
                &TickCtx {
                    tick: 2,
                    now_ms: 2000,
                },
                &mut frame,
            )
            .unwrap();

        assert_eq!(
            frame.parts.cpu_irq.softirq_top[0].name_hash,
            interrupts::name_hash(b"RCU")
        );
        assert_eq!(frame.parts.cpu_irq.softirq_top[0].total_per_s, Some(100.0));
        assert_eq!(frame.parts.cpu_irq.cores[0].softirq_per_s[0], Some(100.0));
        assert_eq!(frame.parts.cpu_irq.cores[1].softirq_per_s[0], Some(0.0));
    }

    #[test]
    fn maps_interrupt_columns_to_real_cpu_ids_after_hotplug_gap() {
        let dir = crate::collect::linux::private_tempdir();
        let soft = dir.path().join("softirqs");
        let irq = dir.path().join("interrupts");
        fs::write(&soft, b" CPU0 CPU1 CPU2\nTIMER: 1 2 3\n").unwrap();
        fs::write(
            &irq,
            b" CPU0 CPU2\nRES: 10 100\nCAL: 1 1\nTLB: 1 1\nLOC: 1 1\n",
        )
        .unwrap();
        let mut collector = CpuIrqCollector::at(&soft, &irq);
        assert_eq!(collector.discover(&Env::default()), Health::Warming);
        let mut frame = MonitorFrame::default();
        collector
            .sample(
                &TickCtx {
                    tick: 1,
                    now_ms: 1000,
                },
                &mut frame,
            )
            .unwrap();
        let write = |path: &std::path::Path, bytes: &[u8]| {
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_len(0).unwrap();
            file.write_at(bytes, 0).unwrap();
        };
        write(&soft, b" CPU0 CPU1 CPU2\nTIMER: 2 3 4\n");
        write(
            &irq,
            b" CPU0 CPU2\nRES: 11 102\nCAL: 2 2\nTLB: 2 2\nLOC: 2 2\n",
        );
        collector
            .sample(
                &TickCtx {
                    tick: 2,
                    now_ms: 2000,
                },
                &mut frame,
            )
            .unwrap();
        assert_eq!(
            frame
                .parts
                .cpu_irq
                .cores
                .iter()
                .map(|core| core.id)
                .collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(frame.parts.cpu_irq.cores[1].res_per_s, None);
        assert_eq!(frame.parts.cpu_irq.cores[2].res_per_s, Some(2.0));
    }

    #[test]
    fn wrapped_u32_cells_produce_a_rate() {
        assert_eq!(super::counter_delta(16, u64::from(u32::MAX - 15)), Some(32));
    }

    #[test]
    fn counters_above_u32_produce_rates_and_never_fake_a_wrap() {
        let big = 1_u64 << 32;
        assert_eq!(super::counter_delta(big + 10, big - 10), Some(20));
        assert_eq!(super::counter_delta(big + 10, big + 20), None);
        assert_eq!(super::counter_delta(5, big + 20), None);

        let dir = crate::collect::linux::private_tempdir();
        let soft = dir.path().join("softirqs");
        let irq = dir.path().join("interrupts");
        fs::write(&soft, b" CPU0 CPU1\nTIMER: 4294967296 20\n").unwrap();
        fs::write(
            &irq,
            b" CPU0 CPU1\nRES: 4294967296 20\n7: 4294967296 20 device\n",
        )
        .unwrap();
        let mut collector = CpuIrqCollector::at(&soft, &irq);
        assert_eq!(collector.discover(&Env::default()), Health::Warming);
        let mut frame = MonitorFrame::default();
        collector
            .sample(
                &TickCtx {
                    tick: 1,
                    now_ms: 1000,
                },
                &mut frame,
            )
            .unwrap();
        let write = |path: &std::path::Path, bytes: &[u8]| {
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_len(0).unwrap();
            file.write_at(bytes, 0).unwrap();
        };
        write(&soft, b" CPU0 CPU1\nTIMER: 4294967306 20\n");
        write(
            &irq,
            b" CPU0 CPU1\nRES: 4294967306 20\n7: 4294967306 20 device\n",
        );
        collector
            .sample(
                &TickCtx {
                    tick: 2,
                    now_ms: 6000,
                },
                &mut frame,
            )
            .unwrap();
        assert_eq!(frame.parts.cpu_irq.cores[0].res_per_s, Some(2.0));
        assert_eq!(frame.parts.cpu_irq.cores[0].softirq_per_s[0], Some(2.0));
        assert_eq!(frame.parts.cpu_irq.numeric_top.len(), 1);
        assert_eq!(frame.parts.cpu_irq.numeric_top[0].per_s, Some(2.0));
    }
}
