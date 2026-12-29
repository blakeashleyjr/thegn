//! Pool admission matrix (THE-655): measures interactive admission delay in the
//! host's Tokio topology while background work saturates its admission cap.
//!
//! The harness reproduces the shape of the production host, not its code:
//!
//! * one multi-thread Tokio runtime built with the configured async worker,
//!   blocking-thread and keep-alive values (production: `main.rs`, 4 / 8 / 45 s);
//! * a non-blocking background cap (`try_acquire`, refuse at capacity) whose
//!   admitted closures run on that runtime's blocking pool (production:
//!   `sched::spawn_bg`, 8 permits);
//! * direct `spawn_blocking` work outside the cap (production: run.rs git ops);
//! * interactive hydration arrivals submitted with a direct `spawn_blocking`
//!   from an event-loop thread, which receives the result on a channel
//!   (production: `hydrate::spawn_model_hydration` and its sink);
//! * CPU-heavy glyph scans on a separate bounded native pool, awaited by the
//!   blocking closure that submitted them (production: `scan_pool`, cap
//!   `clamp(parallelism / 2, 1, 2)`).
//!
//! Git and disk latency are replaced by fixed blocking sleeps and CPU by fixed
//! iteration counts, so offered workload input and service time are fixed.
//! Submit-to-start includes both pool queueing and pre-start scheduling delay.
//!
//! Each process executes a cold phase, an idle gap, then a warm phase with the
//! same scheduled workload. One CSV row per interactive request goes
//! to `--samples`; one JSON summary line per phase goes to stdout.
//!
//! ```sh
//! cargo run --release -p thegn-host --example pool_admission_matrix -- \
//!     --label cur --workers 4 --blocking 8 --bg 8 --keep-alive-ms 45000 \
//!     --samples /tmp/samples.csv
//! ```
//!
//! Linux-only fields (`/proc` thread count, RSS, CPU and scheduler run delay)
//! read as empty elsewhere.
#![allow(clippy::disallowed_macros)] // a benchmark harness whose output IS stdout data

use std::collections::VecDeque;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
struct Args {
    label: String,
    workers: usize,
    blocking: usize,
    bg: usize,
    keep_alive_ms: u64,
    /// Interactive requests bypass the blocking pool on one dedicated thread.
    lane: bool,
    phase_ms: u64,
    gap_ms: u64,
    rep: u32,
    samples: Option<String>,
    work: Work,
}

/// The fixed workload. Every duration is a blocking sleep standing in for a
/// child-process or disk wait; every `*_iters` is a fixed CPU loop.
#[derive(Clone, Copy, Debug)]
struct Work {
    interactive_every_ms: u64,
    interactive_io_ms: u64,
    interactive_iters: u64,
    burst_every_ms: u64,
    burst_size: usize,
    bg_io_ms: u64,
    scan_jobs: usize,
    scan_iters: u64,
    direct_every_ms: u64,
    direct_io_ms: u64,
}

impl Default for Work {
    fn default() -> Self {
        Self {
            interactive_every_ms: 40,
            interactive_io_ms: 10,
            interactive_iters: 1_500_000,
            burst_every_ms: 200,
            burst_size: 10,
            bg_io_ms: 500,
            scan_jobs: 8,
            scan_iters: 20_000_000,
            direct_every_ms: 50,
            direct_io_ms: 30,
        }
    }
}

fn parse_args() -> Args {
    let mut args = Args {
        label: "cur".into(),
        workers: 4,
        blocking: 8,
        bg: 8,
        keep_alive_ms: 45_000,
        lane: false,
        phase_ms: 3_000,
        gap_ms: 4_000,
        rep: 0,
        samples: None,
        work: Work::default(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        if flag == "--lane" {
            args.lane = true;
            continue;
        }
        let value = it.next().unwrap_or_else(|| usage(&flag));
        let num = || value.parse::<u64>().unwrap_or_else(|_| usage(&flag));
        match flag.as_str() {
            "--label" => args.label = value.clone(),
            "--workers" => args.workers = to_usize(num()),
            "--blocking" => args.blocking = to_usize(num()),
            "--bg" => args.bg = to_usize(num()),
            "--keep-alive-ms" => args.keep_alive_ms = num(),
            "--phase-ms" => args.phase_ms = num(),
            "--gap-ms" => args.gap_ms = num(),
            "--rep" => args.rep = u32::try_from(num()).unwrap_or(u32::MAX),
            "--samples" => args.samples = Some(value.clone()),
            _ => usage(&flag),
        }
    }
    args.workers = args.workers.max(1);
    args.blocking = args.blocking.max(1);
    args.bg = args.bg.max(1);
    if args.label.is_empty()
        || !args
            .label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        usage("--label (expected [A-Za-z0-9_-]+)");
    }
    args
}

fn to_usize(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

fn usage(flag: &str) -> ! {
    eprintln!(
        "pool_admission_matrix: bad or missing value for {flag}\n\
         flags: --label S --workers N --blocking N --bg N --keep-alive-ms N \
         [--lane] --phase-ms N --gap-ms N --rep N --samples PATH"
    );
    std::process::exit(2)
}

/// Fixed CPU work; `black_box` keeps the loop from folding away.
fn spin(iters: u64) {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for i in 0..iters {
        h = (h ^ i).wrapping_mul(0x0100_0000_01b3);
    }
    std::hint::black_box(h);
}

fn read_proc(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// Cumulative run-queue delay of the calling thread, in nanoseconds (Linux
/// `schedstat` field 2): time the thread was runnable but not running.
fn thread_run_delay_ns() -> Option<u64> {
    read_proc("/proc/thread-self/schedstat")?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn status_field(name: &str) -> Option<u64> {
    let status = read_proc("/proc/self/status")?;
    status
        .lines()
        .find_map(|line| line.strip_prefix(name))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|v| v.parse().ok())
}

/// Process user + system CPU in milliseconds (`/proc/self/stat`, USER_HZ=100).
fn process_cpu_ms() -> Option<u64> {
    let stat = read_proc("/proc/self/stat")?;
    let after_comm = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some((utime + stime) * 10)
}

/// Minimal stand-in for `scan_pool`: `cap` native workers, FIFO queue.
struct ScanPool {
    queue: Mutex<VecDeque<Box<dyn FnOnce() + Send>>>,
    ready: Condvar,
    stop: AtomicBool,
    #[cfg(test)]
    before_wait: Mutex<Option<mpsc::Sender<()>>>,
}

impl ScanPool {
    fn start(cap: usize) -> (Arc<Self>, Vec<std::thread::JoinHandle<()>>) {
        let pool = Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            stop: AtomicBool::new(false),
            #[cfg(test)]
            before_wait: Mutex::new(None),
        });
        let threads = (0..cap)
            .map(|_| {
                let pool = pool.clone();
                std::thread::spawn(move || {
                    loop {
                        let job = {
                            let mut q = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if let Some(job) = q.pop_front() {
                                    break Some(job);
                                }
                                if pool.stop.load(Ordering::Acquire) {
                                    break None;
                                }
                                #[cfg(test)]
                                if let Some(hook) = pool
                                    .before_wait
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .take()
                                {
                                    hook.send(()).unwrap_or(());
                                }
                                q = pool.ready.wait(q).unwrap_or_else(|e| e.into_inner());
                            }
                        };
                        match job {
                            Some(job) => job(),
                            None => return,
                        }
                    }
                })
            })
            .collect();
        (pool, threads)
    }

    /// Run `n` scans of `iters` and block until all finish.
    fn run_and_wait(&self, n: usize, iters: u64) {
        let (tx, rx) = mpsc::channel();
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            for _ in 0..n {
                let tx = tx.clone();
                q.push_back(Box::new(move || {
                    spin(iters);
                    tx.send(()).unwrap_or(());
                }));
            }
        }
        self.ready.notify_all();
        drop(tx);
        for _ in 0..n {
            if rx.recv().is_err() {
                return;
            }
        }
    }

    fn shutdown(&self) {
        let _queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        self.stop.store(true, Ordering::Release);
        self.ready.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::ScanPool;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn shutdown_waits_for_queue_lock_and_wakes_idle_worker() {
        let (pool, workers) = ScanPool::start(1);
        let queue = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
        let (waiting_tx, waiting_rx) = mpsc::channel();
        *pool.before_wait.lock().unwrap_or_else(|e| e.into_inner()) = Some(waiting_tx);
        drop(queue);
        let reached_boundary = waiting_rx.recv_timeout(Duration::from_secs(1)).is_ok();
        if !reached_boundary {
            pool.shutdown();
            for worker in workers {
                worker.join().expect("scan worker panicked during cleanup");
            }
            panic!("worker did not reach the pre-wait boundary");
        }
        let shutdown_pool = pool.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let shutdown = std::thread::spawn(move || {
            shutdown_pool.shutdown();
            done_tx.send(()).unwrap_or(());
        });
        assert!(done_rx.recv_timeout(Duration::from_secs(1)).is_ok());
        shutdown.join().expect("shutdown thread panicked");
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while !workers[0].is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            workers[0].is_finished(),
            "idle worker did not exit after shutdown"
        );
        for worker in workers {
            worker.join().expect("scan worker panicked");
        }
    }
}

/// Counters shared by every closure of one phase.
#[derive(Default)]
struct Ledger {
    busy_blocking: AtomicUsize,
    queued_blocking: AtomicUsize,
    bg_admitted: AtomicU64,
    bg_refused: AtomicU64,
    bg_done: AtomicU64,
    io_offered: AtomicU64,
    io_refused: AtomicU64,
    io_done: AtomicU64,
    scan_offered: AtomicU64,
    scan_refused: AtomicU64,
    scan_done: AtomicU64,
    direct_submitted: AtomicU64,
    direct_done: AtomicU64,
    bg_wait_us_total: AtomicU64,
    bg_wait_us_max: AtomicU64,
    direct_wait_us_total: AtomicU64,
    direct_wait_us_max: AtomicU64,
    os_delay_us_total: AtomicU64,
}

struct Busy<'a>(&'a AtomicUsize);
impl<'a> Busy<'a> {
    fn enter(c: &'a AtomicUsize) -> Self {
        c.fetch_add(1, Ordering::SeqCst);
        Self(c)
    }
}
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// One interactive request's timeline.
struct Sample {
    seq: u64,
    arrival_us: u64,
    queue_us: u64,
    exec_us: u64,
    sink_us: u64,
    exec_os_delay_us: Option<u64>,
    busy_at_submit: usize,
    queued_at_submit: usize,
}

struct PhaseResult {
    samples: Vec<Sample>,
    threads_peak: u64,
    threads_started: u64,
    cpu_ms: Option<u64>,
    rss_kib_end: Option<u64>,
    rss_kib_peak: Option<u64>,
    wall_ms: u64,
}

/// Starts of runtime threads (async workers and blocking threads).
static THREAD_STARTS: AtomicU64 = AtomicU64::new(0);

fn run_phase(
    args: &Args,
    rt: &tokio::runtime::Runtime,
    scan: &Arc<ScanPool>,
    lane: Option<&mpsc::Sender<Box<dyn FnOnce() + Send>>>,
) -> (PhaseResult, Arc<Ledger>) {
    let w = args.work;
    let phase_ms = args.phase_ms;
    let ledger = Arc::new(Ledger::default());
    let bg_sem = Arc::new(tokio::sync::Semaphore::new(args.bg));
    let stop = Arc::new(AtomicBool::new(false));
    let handle = rt.handle().clone();
    let cpu0 = process_cpu_ms();
    // Runtime workers are lazily started by Tokio. Count starts cumulatively
    // for the process instead of assigning startup races to one phase.
    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(args.phase_ms);

    // Thread-count sampler (harness-only polling; not part of the model).
    let sampler = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut peak = 0;
            let mut rss_peak = None;
            while !stop.load(Ordering::Relaxed) {
                peak = peak.max(status_field("Threads:").unwrap_or(0));
                if let Some(rss) = status_field("VmRSS:") {
                    rss_peak = Some(rss_peak.map_or(rss, |previous: u64| previous.max(rss)));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            (peak, rss_peak)
        })
    };

    // Refresh bursts: replaceable background work through the cap.
    let bursts = {
        let (handle, ledger, bg_sem, scan) =
            (handle.clone(), ledger.clone(), bg_sem.clone(), scan.clone());
        std::thread::spawn(move || {
            let attempts = phase_ms.div_ceil(w.burst_every_ms);
            for burst in 0..attempts {
                let arrival = t0 + Duration::from_millis(burst * w.burst_every_ms);
                let now = Instant::now();
                if arrival > now {
                    std::thread::sleep(arrival - now);
                }
                for index in 0..w.burst_size {
                    let attempt = burst * w.burst_size as u64 + index as u64;
                    let scan_job = attempt % 5 >= 3;
                    if scan_job {
                        ledger.scan_offered.fetch_add(1, Ordering::Relaxed);
                    } else {
                        ledger.io_offered.fetch_add(1, Ordering::Relaxed);
                    }
                    let Ok(permit) = bg_sem.clone().try_acquire_owned() else {
                        ledger.bg_refused.fetch_add(1, Ordering::Relaxed);
                        if scan_job {
                            ledger.scan_refused.fetch_add(1, Ordering::Relaxed);
                        } else {
                            ledger.io_refused.fetch_add(1, Ordering::Relaxed);
                        }
                        continue;
                    };
                    ledger.bg_admitted.fetch_add(1, Ordering::Relaxed);
                    let (ledger, scan) = (ledger.clone(), scan.clone());
                    let queued = Instant::now();
                    ledger.queued_blocking.fetch_add(1, Ordering::SeqCst);
                    drop(handle.spawn_blocking(move || {
                        let _permit = permit;
                        let _busy = Busy::enter(&ledger.busy_blocking);
                        ledger.queued_blocking.fetch_sub(1, Ordering::SeqCst);
                        let wait = micros(queued.elapsed());
                        ledger.bg_wait_us_total.fetch_add(wait, Ordering::Relaxed);
                        ledger.bg_wait_us_max.fetch_max(wait, Ordering::Relaxed);
                        let d0 = thread_run_delay_ns();
                        if scan_job {
                            scan.run_and_wait(w.scan_jobs, w.scan_iters);
                        } else {
                            std::thread::sleep(Duration::from_millis(w.bg_io_ms));
                        }
                        if let (Some(a), Some(b)) = (d0, thread_run_delay_ns()) {
                            ledger
                                .os_delay_us_total
                                .fetch_add(b.saturating_sub(a) / 1000, Ordering::Relaxed);
                        }
                        ledger.bg_done.fetch_add(1, Ordering::Relaxed);
                        if scan_job {
                            ledger.scan_done.fetch_add(1, Ordering::Relaxed);
                        } else {
                            ledger.io_done.fetch_add(1, Ordering::Relaxed);
                        }
                    }));
                }
            }
        })
    };

    // Other direct blocking work outside the cap.
    let direct = {
        let (handle, ledger) = (handle.clone(), ledger.clone());
        std::thread::spawn(move || {
            let attempts = phase_ms.div_ceil(w.direct_every_ms);
            for attempt in 0..attempts {
                let arrival = t0 + Duration::from_millis(attempt * w.direct_every_ms);
                let now = Instant::now();
                if arrival > now {
                    std::thread::sleep(arrival - now);
                }
                let ledger = ledger.clone();
                ledger.direct_submitted.fetch_add(1, Ordering::Relaxed);
                let queued = Instant::now();
                ledger.queued_blocking.fetch_add(1, Ordering::SeqCst);
                drop(handle.spawn_blocking(move || {
                    let _busy = Busy::enter(&ledger.busy_blocking);
                    ledger.queued_blocking.fetch_sub(1, Ordering::SeqCst);
                    let wait = micros(queued.elapsed());
                    ledger
                        .direct_wait_us_total
                        .fetch_add(wait, Ordering::Relaxed);
                    ledger.direct_wait_us_max.fetch_max(wait, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(w.direct_io_ms));
                    ledger.direct_done.fetch_add(1, Ordering::Relaxed);
                }));
            }
        })
    };

    // Event loop: submit interactive hydration, receive results at the sink.
    let (done_tx, done_rx) =
        mpsc::channel::<(u64, Instant, Instant, Instant, Instant, Option<u64>)>();
    // The sink timestamps each result as it lands, like the event loop's
    // waker-driven drain; submission pacing stays on this thread.
    let sink = std::thread::spawn(move || {
        let mut landed = Vec::new();
        while let Ok(done) = done_rx.recv() {
            landed.push((done, Instant::now()));
        }
        landed
    });
    let mut submitted: Vec<(u64, Instant, Instant, usize, usize)> = Vec::new();
    let mut seq = 0u64;
    let mut next = t0;
    while next < deadline {
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        }
        let arrival = next;
        let submit = Instant::now();
        let busy = ledger.busy_blocking.load(Ordering::SeqCst);
        let queued = ledger.queued_blocking.load(Ordering::SeqCst);
        let tx = done_tx.clone();
        let active = ledger.clone();
        let blocking_job = lane.is_none();
        if blocking_job {
            ledger.queued_blocking.fetch_add(1, Ordering::SeqCst);
        }
        let id = seq;
        let job = move || {
            let start = Instant::now();
            let _busy = blocking_job.then(|| Busy::enter(&active.busy_blocking));
            if blocking_job {
                active.queued_blocking.fetch_sub(1, Ordering::SeqCst);
            }
            let d0 = thread_run_delay_ns();
            spin(w.interactive_iters);
            std::thread::sleep(Duration::from_millis(w.interactive_io_ms));
            let delay = match (d0, thread_run_delay_ns()) {
                (Some(a), Some(b)) => Some(b.saturating_sub(a) / 1000),
                _ => None,
            };
            tx.send((id, arrival, submit, start, Instant::now(), delay))
                .unwrap_or(());
        };
        match lane {
            Some(lane) => {
                lane.send(Box::new(job)).unwrap_or(());
            }
            None => drop(handle.spawn_blocking(job)),
        }
        submitted.push((id, arrival, submit, busy, queued));
        seq += 1;
        // Deterministic jitter in [-25%, +25%] of the interval.
        let jitter = (seq.wrapping_mul(2_654_435_761) % 51) as i64 - 25;
        let step = w.interactive_every_ms as i64 * (100 + jitter) / 100;
        next += Duration::from_millis(u64::try_from(step.max(1)).unwrap_or(1));
    }
    drop(done_tx);
    let mut samples = Vec::with_capacity(submitted.len());
    let landed = sink.join().expect("sink panicked");
    for ((id, arrival, submit, start, end, delay), sink) in landed {
        let busy = submitted
            .iter()
            .find(|(s, _, _, _, _)| *s == id)
            .map_or((0, 0), |(_, _, _, b, q)| (*b, *q));
        samples.push(Sample {
            seq: id,
            arrival_us: micros(submit - arrival),
            queue_us: micros(start - submit),
            exec_us: micros(end - start),
            sink_us: micros(sink - submit),
            exec_os_delay_us: delay,
            busy_at_submit: busy.0,
            queued_at_submit: busy.1,
        });
    }
    bursts.join().expect("burst generator panicked");
    direct.join().expect("direct generator panicked");
    // Let admitted background work drain so completed counts are final.
    while ledger.busy_blocking.load(Ordering::SeqCst) > 0
        || bg_sem.available_permits() < args.bg
        || ledger.direct_done.load(Ordering::Relaxed)
            < ledger.direct_submitted.load(Ordering::Relaxed)
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    stop.store(true, Ordering::Relaxed);
    let (threads_peak, rss_kib_peak) = sampler.join().unwrap_or((0, None));
    samples.sort_by_key(|s| s.seq);
    let result = PhaseResult {
        samples,
        threads_peak,
        threads_started: THREAD_STARTS.load(Ordering::Relaxed),
        cpu_ms: match (cpu0, process_cpu_ms()) {
            (Some(a), Some(b)) => Some(b.saturating_sub(a)),
            _ => None,
        },
        rss_kib_end: status_field("VmRSS:"),
        rss_kib_peak,
        wall_ms: u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX),
    };
    (result, ledger)
}

fn pct(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((p / 100.0) * (sorted.len() as f64)).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

fn dist(mut v: Vec<u64>) -> String {
    v.sort_unstable();
    format!(
        "{{\"n\":{},\"p50\":{},\"p95\":{},\"p99\":{},\"max\":{}}}",
        v.len(),
        pct(&v, 50.0),
        pct(&v, 95.0),
        pct(&v, 99.0),
        v.last().copied().unwrap_or(0)
    )
}

fn opt(v: Option<u64>) -> String {
    v.map_or_else(|| "null".into(), |v| v.to_string())
}

fn main() -> std::io::Result<()> {
    let args = parse_args();
    let parallelism = std::thread::available_parallelism().map_or(1, |n| n.get());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(args.workers)
        .max_blocking_threads(args.blocking)
        .thread_keep_alive(Duration::from_millis(args.keep_alive_ms))
        .thread_name("thegn-rt")
        .on_thread_start(|| {
            THREAD_STARTS.fetch_add(1, Ordering::Relaxed);
        })
        .build()?;
    let (scan, scan_threads) = ScanPool::start((parallelism / 2).clamp(1, 2));
    let lane = args.lane.then(|| {
        let (tx, rx) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        let thread = std::thread::spawn(move || {
            while let Ok(job) = rx.recv() {
                job();
            }
        });
        (tx, thread)
    });

    let mut csv = match &args.samples {
        Some(path) => {
            let exists = std::path::Path::new(path).exists();
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            if !exists {
                writeln!(
                    f,
                    "label,cpus,rep,phase,seq,arrival_to_submit_us,submit_to_start_us,exec_us,sink_us,exec_os_delay_us,active_at_submit,queued_at_submit"
                )?;
            }
            Some(f)
        }
        None => None,
    };

    for phase in ["cold", "warm"] {
        if phase == "warm" {
            std::thread::sleep(Duration::from_millis(args.gap_ms));
        }
        let (r, l) = run_phase(&args, &rt, &scan, lane.as_ref().map(|(tx, _)| tx));
        if let Some(f) = csv.as_mut() {
            for s in &r.samples {
                writeln!(
                    f,
                    "{},{},{},{},{},{},{},{},{},{},{},{}",
                    args.label,
                    parallelism,
                    args.rep,
                    phase,
                    s.seq,
                    s.arrival_us,
                    s.queue_us,
                    s.exec_us,
                    s.sink_us,
                    opt(s.exec_os_delay_us),
                    s.busy_at_submit,
                    s.queued_at_submit
                )?;
            }
        }
        let saturated = r
            .samples
            .iter()
            .filter(|s| s.busy_at_submit + s.queued_at_submit >= args.blocking)
            .count();
        let bg_done = l.bg_done.load(Ordering::Relaxed);
        let direct_done = l.direct_done.load(Ordering::Relaxed);
        println!(
            "{{\"label\":\"{}\",\"cpus\":{},\"rep\":{},\"phase\":\"{}\",\"workers\":{},\"blocking\":{},\"bg\":{},\
             \"keep_alive_ms\":{},\"lane\":{},\"queue_us\":{},\"exec_us\":{},\"sink_us\":{},\
             \"exec_os_delay_us\":{},\"saturated_at_submit\":{},\"bg_admitted\":{},\"bg_refused\":{},\
             \"bg_done\":{},\"bg_wait_us_mean\":{},\"bg_wait_us_max\":{},\"direct_done\":{},\
             \"direct_wait_us_mean\":{},\"direct_wait_us_max\":{},\"bg_os_delay_us_total\":{},\
             \"threads_peak\":{},\"threads_started_cumulative\":{},\"cpu_ms\":{},\"rss_kib_end\":{},\
             \"rss_kib_phase_peak\":{},\"rss_kib_hwm_cumulative\":{},\"io_offered\":{},\"io_refused\":{},\
             \"io_done\":{},\"scan_offered\":{},\"scan_refused\":{},\"scan_done\":{},\
             \"direct_offered\":{},\"queued_at_submit\":{},\"arrival_to_submit_us\":{},\"wall_ms\":{}}}",
            args.label,
            parallelism,
            args.rep,
            phase,
            args.workers,
            args.blocking,
            args.bg,
            args.keep_alive_ms,
            args.lane,
            dist(r.samples.iter().map(|s| s.queue_us).collect()),
            dist(r.samples.iter().map(|s| s.exec_us).collect()),
            dist(r.samples.iter().map(|s| s.sink_us).collect()),
            dist(
                r.samples
                    .iter()
                    .filter_map(|s| s.exec_os_delay_us)
                    .collect()
            ),
            saturated,
            l.bg_admitted.load(Ordering::Relaxed),
            l.bg_refused.load(Ordering::Relaxed),
            bg_done,
            l.bg_wait_us_total
                .load(Ordering::Relaxed)
                .checked_div(bg_done)
                .unwrap_or(0),
            l.bg_wait_us_max.load(Ordering::Relaxed),
            direct_done,
            l.direct_wait_us_total
                .load(Ordering::Relaxed)
                .checked_div(direct_done)
                .unwrap_or(0),
            l.direct_wait_us_max.load(Ordering::Relaxed),
            l.os_delay_us_total.load(Ordering::Relaxed),
            r.threads_peak,
            r.threads_started,
            opt(r.cpu_ms),
            opt(r.rss_kib_end),
            opt(r.rss_kib_peak),
            opt(status_field("VmHWM:")),
            l.io_offered.load(Ordering::Relaxed),
            l.io_refused.load(Ordering::Relaxed),
            l.io_done.load(Ordering::Relaxed),
            l.scan_offered.load(Ordering::Relaxed),
            l.scan_refused.load(Ordering::Relaxed),
            l.scan_done.load(Ordering::Relaxed),
            l.direct_submitted.load(Ordering::Relaxed),
            dist(
                r.samples
                    .iter()
                    .map(|s| s.queued_at_submit as u64)
                    .collect()
            ),
            dist(r.samples.iter().map(|s| s.arrival_us).collect()),
            r.wall_ms,
        );
    }

    scan.shutdown();
    for t in scan_threads {
        t.join().expect("scan worker panicked");
    }
    if let Some((tx, thread)) = lane {
        drop(tx);
        thread.join().expect("interactive lane panicked");
    }
    rt.shutdown_background();
    Ok(())
}
