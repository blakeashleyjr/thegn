//! Deterministic PTY-shaped producers aimed at the real terminal writer, with
//! an in-memory sink so timing and failure modes can be inspected safely.

use crate::frame_writer::FrameWriter;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const LOG_BURST_LINES: usize = 32;
const LOG_BURST_RATE: Duration = Duration::from_millis(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProducerKind {
    ContinuousText,
    EscapeHeavy,
    SmallChunks,
    FlooderPlusQuiet,
    OutputThenExit,
}

impl ProducerKind {
    const ALL: [ProducerKind; 5] = [
        Self::ContinuousText,
        Self::EscapeHeavy,
        Self::SmallChunks,
        Self::FlooderPlusQuiet,
        Self::OutputThenExit,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::ContinuousText => "continuous_text",
            Self::EscapeHeavy => "escape_heavy",
            Self::SmallChunks => "small_chunks",
            Self::FlooderPlusQuiet => "flooder_plus_quiet",
            Self::OutputThenExit => "output_then_exit",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SinkMode {
    Fast,
    Throttled { per_write: Duration },
    FailAfter { writes: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LoadFactors {
    log_burst: bool,
    recording: bool,
    hydration: bool,
}

impl LoadFactors {
    const fn none() -> Self {
        Self {
            log_burst: false,
            recording: false,
            hydration: false,
        }
    }

    const fn all() -> Self {
        Self {
            log_burst: true,
            recording: true,
            hydration: true,
        }
    }

    const fn log_burst() -> Self {
        Self {
            log_burst: true,
            ..Self::none()
        }
    }

    const fn recording() -> Self {
        Self {
            recording: true,
            ..Self::none()
        }
    }

    const fn hydration() -> Self {
        Self {
            hydration: true,
            ..Self::none()
        }
    }

    fn labels(self) -> Vec<&'static str> {
        let mut labels = Vec::new();
        if self.log_burst {
            labels.push("log_burst");
        }
        if self.recording {
            labels.push("recording");
        }
        if self.hydration {
            labels.push("hydration");
        }
        labels
    }

    fn label(self) -> String {
        let labels = self.labels();
        if labels.is_empty() {
            "none".to_string()
        } else {
            labels.join("+")
        }
    }

    fn from_labels(labels: impl Iterator<Item = &'static str>) -> Option<Self> {
        let mut factors = Self::none();
        let mut found = false;
        for label in labels {
            match label {
                "log_burst" => factors.log_burst = true,
                "recording" => factors.recording = true,
                "hydration" => factors.hydration = true,
                "none" | "baseline" => {}
                _ => return None,
            }
            found = true;
        }
        found.then_some(factors)
    }

    fn push_unique(cases: &mut Vec<Self>, factors: Self) {
        if !cases.contains(&factors) {
            cases.push(factors);
        }
    }

    fn audit_cases() -> Vec<Self> {
        let default = || {
            vec![
                Self::log_burst(),
                Self::recording(),
                Self::hydration(),
                Self::all(),
            ]
        };
        let Ok(raw) = std::env::var("THEGN_AUDIT_FACTORS") else {
            return default();
        };
        let mut cases = Vec::new();
        for item in raw
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            if item == "alone" {
                for factors in [Self::log_burst(), Self::recording(), Self::hydration()] {
                    Self::push_unique(&mut cases, factors);
                }
            } else if item == "all" {
                Self::push_unique(&mut cases, Self::all());
            } else {
                let labels = item.split('+').map(|label| match label {
                    "log_burst" => "log_burst",
                    "recording" => "recording",
                    "hydration" => "hydration",
                    "none" | "baseline" => "none",
                    _ => "unknown",
                });
                if let Some(factors) = Self::from_labels(labels) {
                    Self::push_unique(&mut cases, factors);
                }
            }
        }
        if cases.is_empty() { default() } else { cases }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
struct FactorCounts {
    log_burst_lines: usize,
    recording_bytes: usize,
    hydration_calls: usize,
}

struct LoadRuntime {
    stop: Arc<AtomicBool>,
    log_lines: Arc<AtomicUsize>,
    log_thread: Option<std::thread::JoinHandle<()>>,
    recording: Option<Arc<Mutex<tempfile::NamedTempFile>>>,
    _tempdir: Option<tempfile::TempDir>,
    recording_bytes: Arc<AtomicUsize>,
}

impl LoadRuntime {
    fn start(factors: LoadFactors) -> Self {
        let tempdir = factors
            .log_burst
            .then_some(tempfile::tempdir().expect("load-factor tempdir"))
            .or_else(|| {
                factors
                    .recording
                    .then_some(tempfile::tempdir().expect("recording tempdir"))
            });
        let stop = Arc::new(AtomicBool::new(false));
        let log_lines = Arc::new(AtomicUsize::new(0));
        let log_thread = if factors.log_burst {
            let path = tempdir
                .as_ref()
                .expect("log burst tempdir")
                .path()
                .join("synthetic.log");
            let stop = Arc::clone(&stop);
            let log_lines = Arc::clone(&log_lines);
            Some(thegn_core::thread_name::spawn_named(
                "thegn-wl-log",
                move || {
                    crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
                    let mut file = std::fs::File::create(path).expect("synthetic log file");
                    for line in 0..LOG_BURST_LINES {
                        writeln!(file, "synthetic log burst line {line:04}")
                            .expect("synthetic log write");
                        log_lines.fetch_add(1, Ordering::SeqCst);
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        std::thread::sleep(LOG_BURST_RATE);
                    }
                },
            ))
        } else {
            None
        };
        let recording = if factors.recording {
            Some(Arc::new(Mutex::new(
                tempfile::NamedTempFile::new_in(
                    tempdir.as_ref().expect("recording tempdir").path(),
                )
                .expect("recording tempfile"),
            )))
        } else {
            None
        };
        Self {
            stop,
            log_lines,
            log_thread,
            recording,
            _tempdir: tempdir,
            recording_bytes: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn recording_sink(&self) -> Option<Arc<Mutex<tempfile::NamedTempFile>>> {
        self.recording.as_ref().map(Arc::clone)
    }

    fn finish(mut self) -> (FactorCounts, usize) {
        let thread = self.log_thread.take();
        let joined = usize::from(thread.is_some());
        if let Some(thread) = thread {
            thread.join().expect("log burst thread");
        }
        (
            FactorCounts {
                log_burst_lines: self.log_lines.load(Ordering::SeqCst),
                recording_bytes: self.recording_bytes.load(Ordering::SeqCst),
                hydration_calls: 0,
            },
            joined,
        )
    }
}

impl Drop for LoadRuntime {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.log_thread.take() {
            thread.join().expect("log burst thread");
        }
    }
}

impl SinkMode {
    fn label(self) -> String {
        match self {
            Self::Fast => "fast".to_string(),
            Self::Throttled { per_write } => format!("throttled_{}ms", per_write.as_millis()),
            Self::FailAfter { writes } => format!("fail_after_{writes}_writes"),
        }
    }
}

#[derive(Clone, Debug)]
struct Chunk {
    producer: u8,
    seq: u32,
    bytes: Vec<u8>,
}

/// Keep the contention worker owned if fixture setup or a model assertion
/// unwinds before the normal join point.
struct JoinOnDrop<T>(Option<std::thread::JoinHandle<T>>);

impl<T> JoinOnDrop<T> {
    fn new(handle: std::thread::JoinHandle<T>) -> Self {
        Self(Some(handle))
    }

    fn join(mut self) -> std::thread::Result<T> {
        self.0.take().expect("worker handle present").join()
    }
}

impl<T> Drop for JoinOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
struct Observation {
    kind: &'static str,
    seed: u64,
    fingerprint: u64,
    mode: String,
    factors: String,
    produced_chunks: usize,
    produced_bytes: usize,
    accepted_chunks: usize,
    refused_chunks: usize,
    sink_writes: usize,
    sink_bytes: usize,
    sampled_peak_queue_messages: usize,
    sampled_peak_queue_bytes: usize,
    ordered: bool,
    admitted_order: Vec<(u8, u32)>,
    quiet_progress: Option<usize>,
    sink_active_worktrees: Vec<String>,
    factor_counts: FactorCounts,
    writer_status: String,
    elapsed_ms: u128,
    joined_producers: usize,
    joined_load_threads: usize,
}

struct XorShift64Star(u64);

impl XorShift64Star {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

fn timestamped_tab_inputs(seed: u64, worktree_names: &[String]) -> Vec<(u64, String)> {
    assert!(
        worktree_names.len() >= 2,
        "switch fixture needs two worktrees"
    );
    let mut schedule = XorShift64Star::new(seed);
    let mut scheduled_at_ms = 0_u64;
    (0..5)
        .map(|operation| {
            let index = if operation == 4 {
                1
            } else {
                (schedule.next() as usize) % worktree_names.len()
            };
            scheduled_at_ms = scheduled_at_ms.saturating_add(schedule.next() % 7 + 1);
            (scheduled_at_ms, format!("tab:{}", worktree_names[index]))
        })
        .collect()
}

fn text_bytes(len: usize, seq: u32, salt: u64) -> Vec<u8> {
    let line = format!("pane output {seq:08} printable text {salt:016x}\r\n");
    line.bytes().cycle().take(len).collect()
}

fn push_chunks(chunks: &mut Vec<Chunk>, producer: u8, size: usize, seq: &mut u32, salt: u64) {
    chunks.push(Chunk {
        producer,
        seq: *seq,
        bytes: text_bytes(size, *seq, salt),
    });
    *seq = seq.saturating_add(1);
}

fn generate(kind: ProducerKind, seed: u64, total_bytes: usize) -> Vec<Vec<Chunk>> {
    let mut rng = XorShift64Star::new(seed);
    match kind {
        ProducerKind::ContinuousText => {
            let mut chunks = Vec::new();
            let mut seq = 0;
            let mut bytes = 0;
            while bytes < total_bytes {
                let size = 4096.min(total_bytes.saturating_sub(bytes).max(1));
                push_chunks(&mut chunks, 0, size, &mut seq, seed);
                bytes += size;
            }
            vec![chunks]
        }
        ProducerKind::EscapeHeavy => {
            const UNITS: [&[u8]; 4] = [b"\x1b[38;2;", b"\x1b[H", b"\x1b[2K", b"text"];
            let mut chunks = Vec::new();
            let mut current = Vec::with_capacity(1024);
            let mut seq = 0;
            let mut generated_bytes = 0;
            while generated_bytes + current.len() < total_bytes {
                let unit_index = (rng.next() as usize) % UNITS.len();
                let mut unit = UNITS[unit_index].to_vec();
                if unit_index == 0 {
                    unit.extend_from_slice(
                        format!(
                            "{};{};{}m",
                            rng.next() % 256,
                            rng.next() % 256,
                            rng.next() % 256
                        )
                        .as_bytes(),
                    );
                }
                if current.len() + unit.len() > 1024 && !current.is_empty() {
                    generated_bytes += current.len();
                    chunks.push(Chunk {
                        producer: 0,
                        seq,
                        bytes: std::mem::take(&mut current),
                    });
                    seq = seq.saturating_add(1);
                    current = Vec::with_capacity(1024);
                }
                current.extend_from_slice(&unit);
            }
            if !current.is_empty() {
                chunks.push(Chunk {
                    producer: 0,
                    seq,
                    bytes: current,
                });
            }
            vec![chunks]
        }
        ProducerKind::SmallChunks => {
            let mut chunks = Vec::new();
            let mut seq = 0;
            let mut bytes = 0;
            while bytes < total_bytes {
                let size = 1 + (rng.next() % 16) as usize;
                push_chunks(&mut chunks, 0, size, &mut seq, seed);
                bytes += size;
            }
            vec![chunks]
        }
        ProducerKind::FlooderPlusQuiet => {
            let mut flooder = Vec::new();
            let mut quiet = Vec::new();
            let mut flood_seq = 0;
            let mut quiet_seq = 0;
            let mut bytes = 0;
            while bytes < total_bytes {
                push_chunks(&mut flooder, 0, 4096, &mut flood_seq, seed);
                bytes += 4096;
                if flood_seq.is_multiple_of(16) {
                    push_chunks(&mut quiet, 1, 64, &mut quiet_seq, seed);
                }
            }
            vec![flooder, quiet]
        }
        ProducerKind::OutputThenExit => {
            let mut chunks = Vec::new();
            let mut seq = 0;
            let mut bytes = 0;
            while bytes < total_bytes {
                let size = 512.min(total_bytes.saturating_sub(bytes).max(1));
                push_chunks(&mut chunks, 0, size, &mut seq, seed);
                bytes += size;
            }
            chunks.push(Chunk {
                producer: 0,
                seq,
                bytes: b"\x1b[0m[exit 0]\r\n".to_vec(),
            });
            vec![chunks]
        }
    }
}

fn fingerprint(chunks: &[Vec<Chunk>]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for chunk in chunks.iter().flatten() {
        for byte in [chunk.producer]
            .into_iter()
            .chain(chunk.seq.to_le_bytes())
            .chain(chunk.bytes.iter().copied())
        {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

fn run_case(
    kind: ProducerKind,
    seed: u64,
    mode: SinkMode,
    total_bytes: usize,
    factors: LoadFactors,
) -> Observation {
    run_case_at(kind, seed, mode, total_bytes, factors, Instant::now(), None)
}

fn run_case_at(
    kind: ProducerKind,
    seed: u64,
    mode: SinkMode,
    total_bytes: usize,
    factors: LoadFactors,
    started: Instant,
    destination: Option<Arc<Mutex<String>>>,
) -> Observation {
    let chunks = generate(kind, seed, total_bytes);
    let fingerprint = fingerprint(&chunks);
    let produced_chunks = chunks.iter().map(Vec::len).sum();
    let produced_bytes = chunks.iter().flatten().map(|chunk| chunk.bytes.len()).sum();
    let load = LoadRuntime::start(factors);
    let recording = load.recording_sink();
    let recording_bytes = Arc::clone(&load.recording_bytes);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink_destinations = Arc::new(Mutex::new(Vec::new()));
    let writes = Arc::new(AtomicUsize::new(0));
    let peak_queue_messages = Arc::new(AtomicUsize::new(0));
    let peak_queue_bytes = Arc::new(AtomicUsize::new(0));
    let sink_seen = Arc::clone(&seen);
    let sink_destination_log = Arc::clone(&sink_destinations);
    let sink_writes = Arc::clone(&writes);
    let sink = move |bytes: &[u8]| {
        let write = sink_writes.fetch_add(1, Ordering::SeqCst) + 1;
        if matches!(mode, SinkMode::FailAfter { writes } if write > writes) {
            return Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe));
        }
        if let Some(destination) = destination.as_ref() {
            sink_destination_log
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(
                    destination
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone(),
                );
        }
        let mut output = sink_seen.lock().unwrap_or_else(|error| error.into_inner());
        output.extend_from_slice(bytes);
        drop(output);
        if let Some(recording) = recording.as_ref() {
            let mut file = recording.lock().unwrap_or_else(|error| error.into_inner());
            file.write_all(bytes).expect("recording sink write");
            recording_bytes.fetch_add(bytes.len(), Ordering::SeqCst);
        }
        if let SinkMode::Throttled { per_write } = mode {
            std::thread::sleep(per_write);
        }
        Ok(())
    };
    let writer = Arc::new(FrameWriter::spawn_with(false, true, |_| {}, sink));
    let admitted = Arc::new(Mutex::new(Vec::<(u8, u32)>::new()));
    let submission = Arc::new(Mutex::new(()));
    let mut producers = Vec::with_capacity(chunks.len());
    for producer_chunks in chunks.iter().cloned() {
        let writer = Arc::clone(&writer);
        let admitted = Arc::clone(&admitted);
        let submission = Arc::clone(&submission);
        let peak_queue_messages = Arc::clone(&peak_queue_messages);
        let peak_queue_bytes = Arc::clone(&peak_queue_bytes);
        producers.push(JoinOnDrop::new(thegn_core::thread_name::spawn_named(
            "thegn-wl-prod",
            move || {
                crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
                let mut accepted = 0;
                let mut refused = 0;
                for chunk in producer_chunks {
                    let _submission = submission.lock().unwrap_or_else(|error| error.into_inner());
                    let mut bytes = chunk.bytes.clone();
                    let mut submitted = false;
                    let retry_deadline = Instant::now() + Duration::from_secs(10);
                    let mut attempts = 0;
                    loop {
                        match writer.try_submit_oob(crate::frame_writer::OobKind::Other, bytes) {
                            Ok(()) => {
                                admitted
                                    .lock()
                                    .unwrap_or_else(|error| error.into_inner())
                                    .push((chunk.producer, chunk.seq));
                                accepted += 1;
                                submitted = true;
                                // The loop exits below, after the occupancy sample.
                                bytes = Vec::new();
                            }
                            Err(returned) => {
                                bytes = returned;
                                if matches!(
                                    writer.take_status(),
                                    crate::frame_writer::WriterStatus::Fatal(_)
                                ) || Instant::now() >= retry_deadline
                                {
                                    break;
                                }
                                if attempts < 8 {
                                    std::thread::yield_now();
                                } else {
                                    std::thread::sleep(Duration::from_micros(50));
                                }
                                attempts += 1;
                            }
                        }
                        let (messages, bytes) = writer.queue_occupancy_for_test();
                        peak_queue_messages.fetch_max(messages, Ordering::Relaxed);
                        peak_queue_bytes.fetch_max(bytes, Ordering::Relaxed);
                        if submitted {
                            break;
                        }
                    }
                    if !submitted {
                        refused += 1;
                    }
                }
                (accepted, refused)
            },
        )));
    }
    let mut accepted_chunks = 0;
    let mut refused_chunks = 0;
    let mut joined_producers = 0;
    for producer in producers {
        let (accepted, refused) = producer.join().expect("producer thread");
        accepted_chunks += accepted;
        refused_chunks += refused;
        joined_producers += 1;
    }
    let admitted = admitted
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let expected = admitted
        .iter()
        .filter_map(|(producer, seq)| {
            chunks
                .get(usize::from(*producer))?
                .iter()
                .find(|chunk| chunk.producer == *producer && chunk.seq == *seq)
                .map(|chunk| chunk.bytes.as_slice())
        })
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    let drain_deadline = Instant::now() + Duration::from_secs(10);
    if matches!(mode, SinkMode::FailAfter { .. }) {
        while !matches!(
            writer.take_status(),
            crate::frame_writer::WriterStatus::Fatal(_)
        ) && Instant::now() < drain_deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
    } else {
        while seen.lock().unwrap_or_else(|error| error.into_inner()).len() < expected.len()
            && Instant::now() < drain_deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let status = format!("{:?}", writer.take_status());
    drop(writer);
    let seen = seen
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let mut last_seq = [None, None];
    let increasing = admitted.iter().all(|(producer, seq)| {
        let previous = &mut last_seq[usize::from(*producer)];
        let result = previous.is_none_or(|value| *seq > value);
        *previous = Some(*seq);
        result
    });
    let ordered = seen.len() <= expected.len()
        && expected.starts_with(&seen)
        && (matches!(mode, SinkMode::FailAfter { .. }) || seen == expected)
        && increasing;
    let quiet_progress = (kind == ProducerKind::FlooderPlusQuiet).then(|| {
        admitted
            .iter()
            .filter(|(producer, _)| *producer == 1)
            .count()
    });
    let (factor_counts, joined_load_threads) = load.finish();
    let admitted_order = admitted;
    Observation {
        kind: kind.label(),
        seed,
        fingerprint,
        mode: mode.label(),
        factors: factors.label(),
        produced_chunks,
        produced_bytes,
        accepted_chunks,
        refused_chunks,
        sink_writes: writes.load(Ordering::SeqCst),
        sink_bytes: seen.len(),
        sampled_peak_queue_messages: peak_queue_messages.load(Ordering::Relaxed),
        sampled_peak_queue_bytes: peak_queue_bytes.load(Ordering::Relaxed),
        ordered,
        admitted_order,
        quiet_progress,
        sink_active_worktrees: sink_destinations
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone(),
        factor_counts,
        writer_status: status,
        elapsed_ms: started.elapsed().as_millis(),
        joined_producers,
        joined_load_threads,
    }
}

fn audit_manifest(seed: u64, total_bytes: usize, cases: &[LoadFactors]) -> serde_json::Value {
    let factor_cases = cases
        .iter()
        .map(|factors| factors.label())
        .collect::<Vec<_>>();
    serde_json::json!({
        "harness": "perf_workloads_pty",
        "slice": "b",
        "seed": seed,
        "total_bytes": total_bytes,
        "os": std::env::consts::OS,
        "crate_version": env!("CARGO_PKG_VERSION"),
        "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "git_rev": std::env::var("THEGN_AUDIT_GIT_REV").unwrap_or_else(|_| "unknown".to_string()),
        "rustc": option_env!("RUSTC_VERSION").unwrap_or("unknown"),
        "build_settings": std::env::var("THEGN_AUDIT_BUILD_SETTINGS")
            .unwrap_or_else(|_| {
                format!(
                    "profile={}",
                    if cfg!(debug_assertions) { "debug" } else { "release" }
                )
            }),
        "cpus": std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1),
        "kernel": match std::fs::read_to_string("/proc/sys/kernel/osrelease") {
            Ok(kernel) if !kernel.trim().is_empty() => kernel.trim().to_string(),
            Ok(_) | Err(_) => "unknown".to_string(),
        },
        "factors": factor_cases,
        "factor_list": ["log_burst", "recording", "hydration"],
        "factor_support": {
            "log_burst": {"supported": true},
            "recording": {"supported": true},
            "hydration": {
                "supported": false,
                "reason": "the existing hydration workload is an ignored test without a callable seam"
            }
        },
        "scope": "synthetic producers into FrameWriter::spawn_with with controlled sink and opt-in load factors; no PTY child, no host loop, no native terminal; elapsed_ms is harness wall time, not a terminal measurement"
    })
}

#[cfg(unix)]
fn private_model_fixture() -> (
    tempfile::TempDir,
    crate::testenv::EnvVarGuard,
    thegn_core::db::Db,
    crate::session::Session,
) {
    use std::path::Path;
    use thegn_core::store::WorkspaceStore;

    let git_path = thegn_core::util::which_path("git").expect("local git executable");
    let tmp = tempfile::tempdir().expect("private interactive fixture dir");
    let root = tmp.path();
    let config = root.join("config");
    let state = root.join("state");
    let runtime = root.join("runtime");
    let bin = root.join("bin");
    std::fs::create_dir_all(config.join("thegn")).expect("private config dir");
    std::fs::create_dir_all(&bin).expect("private fixture PATH");
    let shell_path = thegn_core::util::which_path("sh").expect("local shell executable");
    std::os::unix::fs::symlink(&git_path, bin.join("git")).expect("fixture git symlink");
    std::os::unix::fs::symlink(&shell_path, bin.join("sh")).expect("fixture shell symlink");
    let _env = crate::testenv::EnvVarGuard::set(&[
        (
            "XDG_CONFIG_HOME",
            config.to_str().expect("fixture config path"),
        ),
        (
            "XDG_STATE_HOME",
            state.to_str().expect("fixture state path"),
        ),
        ("THEGN_DIR", runtime.to_str().expect("fixture runtime path")),
        (
            thegn_core::util::THEGN_CONFIG_DIR_ENV,
            config.join("thegn").to_str().expect("fixture config override"),
        ),
        ("PATH", bin.to_str().expect("fixture PATH")),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("THEGN_E2E", "0"),
    ]);
    let mut cfg = thegn_core::config::Config::default();
    cfg.env.clear();
    cfg.placement.enabled = false;
    cfg.lifecycle.enabled = false;
    std::fs::write(
        config.join("thegn/config.toml"),
        toml::to_string(&cfg).expect("serialize private fixture config"),
    )
    .expect("write private fixture config");

    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).expect("private repo dir");
    let git = |cwd: &Path, args: &[&str]| {
        let mut command = std::process::Command::new(&git_path);
        for variable in thegn_core::util::GIT_ENV_VARS {
            command.env_remove(variable);
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "opt-in fixture creates only private local Git worktrees"
        )]
        let output = command
            .current_dir(cwd)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("run private fixture git");
        assert!(
            output.status.success(),
            "private fixture git failed: {:?}",
            output.stderr
        );
    };
    git(&repo, &["init", "-b", "main"]);
    for index in 0..64 {
        std::fs::write(repo.join(format!("file-{index}.txt")), "fixture baseline\n")
            .expect("write private tracked fixture file");
    }
    git(&repo, &["add", "."]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "fixture",
        ],
    );
    let second = root.join("worktree-1");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "fixture-1",
            second.to_str().expect("worktree path"),
        ],
    );
    std::fs::write(repo.join("file-0.txt"), "fixture changed main\n")
        .expect("dirty private main worktree");
    std::fs::write(second.join("file-0.txt"), "fixture changed branch\n")
        .expect("dirty private branch worktree");

    let db = thegn_core::db::Db::open().expect("open private fixture DB");
    db.put_workspace(repo.to_str().expect("repo path"), "fixture", "local")
        .expect("register private workspace");
    let mut session = crate::session::Session {
        id: repo.to_string_lossy().into_owned(),
        ..Default::default()
    };
    for (index, (path, branch)) in [(&repo, "main"), (&second, "fixture-1")]
        .into_iter()
        .enumerate()
    {
        let name = format!("fixture/{index}");
        db.put_worktree(
            &name,
            repo.to_str().expect("repo path"),
            path.to_str().expect("worktree path"),
            branch,
            None,
            None,
        )
        .expect("register private worktree");
        session.worktrees.push(crate::session::WorktreeGroup::new(
            name,
            crate::session::GroupKind::Branch,
            path.to_string_lossy(),
        ));
    }
    (tmp, _env, db, session)
}

#[cfg(unix)]
#[allow(
    clippy::disallowed_macros,
    reason = "opt-in fixture emits measured artifact"
)]
fn run_interactive_contention(case: &'static str) {
    let (bytes, sink_mode) = match case {
        "smoke" => (
            256 * 1024,
            SinkMode::Throttled {
                per_write: Duration::from_millis(1),
            },
        ),
        "stall" => (
            512 * 1024,
            SinkMode::Throttled {
                per_write: Duration::from_millis(3),
            },
        ),
        "cleanup" => (256 * 1024, SinkMode::FailAfter { writes: 8 }),
        _ => unreachable!("declared contention case"),
    };
    let seed = std::env::var("THEGN_AUDIT_SEED")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(644);
    for factors in LoadFactors::audit_cases() {
        run_interactive_contention_case(case, bytes, sink_mode, seed, factors);
    }
}

#[cfg(unix)]
#[allow(
    clippy::disallowed_macros,
    reason = "opt-in fixture emits measured artifact"
)]
fn run_interactive_contention_case(
    case: &'static str,
    bytes: usize,
    sink_mode: SinkMode,
    seed: u64,
    factors: LoadFactors,
) {
    let private_root;
    let (
        observation,
        staged,
        applied,
        stale,
        switch_operations,
        fixture_removed,
        build_model_calls,
        accepted_model_worktree,
        active_sidebar_row,
        active_worktree,
    ) = {
        let (tmp, _env, db, mut session) = private_model_fixture();
        private_root = tmp.path().to_owned();
        let effective_config = crate::hydrate::load_hydration_config();
        assert!(!effective_config.placement.enabled);
        assert!(!effective_config.lifecycle.enabled);
        let sink_destination = Arc::new(Mutex::new(
            session.active_group().expect("fixture active worktree").name.clone(),
        ));
        let mut hydration_gen = 0_u64;
        let mut staged = Vec::new();
        let mut switch_operations = Vec::new();
        let bootstrap_build_model_calls = 1_usize;
        let mut build_model_calls = bootstrap_build_model_calls;
        let mut model = crate::hydrate::build_model(
            &session,
            &db,
            crate::hydrate::HydrateHints::default(),
        );
        let mut sidebar = crate::run::SidebarState::default();
        let mut switch_at = None;
        let mut previous_switch_at = None;
        let input_replay_started = Instant::now();
        let producer_destination = Arc::clone(&sink_destination);
        let producer = JoinOnDrop::new(thegn_core::thread_name::spawn_named(
            "thegn-wl-cont",
            move || {
                run_case_at(
                    ProducerKind::FlooderPlusQuiet,
                    seed,
                    sink_mode,
                    bytes,
                    factors,
                    input_replay_started,
                    Some(producer_destination),
                )
            },
        ));
        let worktree_names = session
            .worktrees
            .iter()
            .map(|group| group.name.clone())
            .collect::<Vec<_>>();
        for (operation, (scheduled_at_ms, key)) in timestamped_tab_inputs(seed, &worktree_names)
            .into_iter()
            .enumerate()
        {
            let scheduled_at = Duration::from_millis(scheduled_at_ms);
            if let Some(delay) = scheduled_at.checked_sub(input_replay_started.elapsed()) {
                std::thread::sleep(delay);
            }
            let input_elapsed_ms = input_replay_started.elapsed().as_millis();
            assert!(
                input_elapsed_ms >= u128::from(scheduled_at_ms),
                "synthetic input must not run before its scheduled offset"
            );
            let input_at = Instant::now();
            assert!(
                crate::run::handle_worktree_tab_key(
                    &mut session,
                    &mut model,
                    &mut sidebar,
                    &key,
                    &mut switch_at,
                ),
                "host tab input should select and refresh a known worktree"
            );
            let handler_latency_us = input_at.elapsed().as_micros();
            let expected_worktree = key
                .strip_prefix("tab:")
                .expect("scheduled tab input")
                .to_string();
            let selected_worktree = session
                .active_group()
                .expect("fixture active worktree")
                .name
                .clone();
            assert_eq!(selected_worktree, expected_worktree);
            *sink_destination
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = selected_worktree.clone();
            assert_eq!(
                model.worktree, selected_worktree,
                "the shared host handler must refresh the requested worktree"
            );
            let switch_stamp = switch_at.expect("each worktree input stamps a switch");
            assert_eq!(switch_stamp.1, crate::perf::SwitchKind::Worktree);
            assert!(previous_switch_at.is_none_or(|previous| switch_stamp.0 > previous));
            previous_switch_at = Some(switch_stamp.0);
            let active_sidebar_row = model
                .sidebar_rows
                .iter()
                .find(|row| row.active)
                .map(|row| row.label.clone());
            assert!(
                active_sidebar_row.is_some(),
                "refreshed sidebar has an active row"
            );
            switch_operations.push(serde_json::json!({
                "sequence": operation + 1,
                "scheduled_at_ms": scheduled_at_ms,
                "input_elapsed_ms": input_elapsed_ms,
                "input": key,
                "scheduled_destination": expected_worktree,
                "selected_worktree": selected_worktree,
                "active_sidebar_row": active_sidebar_row,
                "handler_latency_us": handler_latency_us,
                "switch_marked": true
            }));
            if factors.hydration {
                hydration_gen = hydration_gen.saturating_add(1);
                let next_model = crate::hydrate::build_model(
                    &session,
                    &db,
                    crate::hydrate::HydrateHints::default(),
                );
                build_model_calls += 1;
                assert_eq!(next_model.worktree, expected_worktree);
                staged.push((hydration_gen, next_model));
            }
        }
        let mut applied = Vec::new();
        let mut stale = Vec::new();
        // Deliver the newest result first, then exercise the loop's stale
        // generation guard with older completions arriving out of order.
        let mut visible_model = model.clone();
        let mut completions = staged.into_iter().rev().collect::<Vec<_>>();
        for (generation, next_model) in completions.drain(..) {
            if crate::run::hydration_generation_is_current(generation, hydration_gen) {
                let current_destination = session
                    .active_group()
                    .expect("active destination")
                    .name
                    .clone();
                assert_eq!(next_model.worktree, current_destination);
                visible_model = next_model;
                applied.push(generation);
            } else {
                let visible_before = visible_model.worktree.clone();
                assert_eq!(visible_model.worktree, visible_before);
                stale.push(generation);
            }
        }
        let active_worktree = session.active_group().expect("active destination").name.clone();
        if factors.hydration {
            assert_eq!(visible_model.worktree, active_worktree);
        } else {
            visible_model = model.clone();
        }
        let accepted_model_worktree = visible_model.worktree.clone();
        let active_sidebar_row = visible_model
            .sidebar_rows
            .iter()
            .find(|row| row.active)
            .map(|row| row.label.clone());
        let observation = producer.join().expect("contention producer joins");
        drop(db);
        drop(_env);
        drop(tmp);
        let fixture_removed = !private_root.exists();
        (
            observation,
            hydration_gen,
            applied,
            stale,
            switch_operations,
            fixture_removed,
            build_model_calls,
            accepted_model_worktree,
            active_sidebar_row,
            active_worktree,
        )
    };
    assert!(
        observation.ordered,
        "successful sink output must preserve admitted chunk order"
    );
    assert_eq!(
        observation.accepted_chunks + observation.refused_chunks,
        observation.produced_chunks,
        "every generated chunk must be admitted or explicitly refused"
    );
    match case {
        "smoke" | "stall" => {
            assert_eq!(observation.writer_status, "Ok");
            assert!(
                observation.sink_bytes > 0,
                "the controlled sink must receive output"
            );
            assert!(
                observation.quiet_progress.is_some_and(|count| count > 0),
                "the quiet producer must make progress beside the flooder"
            );
        }
        "cleanup" => assert!(
            observation.writer_status.starts_with("Fatal(") && observation.sink_writes > 8,
            "failing sink must be exercised and reported as fatal: {observation:?}"
        ),
        _ => unreachable!("declared contention case"),
    }
    assert_eq!(observation.joined_producers, 2);
    assert_eq!(
        observation.joined_load_threads,
        usize::from(factors.log_burst)
    );
    assert!(!observation.sink_active_worktrees.is_empty());
    assert!(observation
        .sink_active_worktrees
        .iter()
        .all(|destination| destination == "fixture/0" || destination == "fixture/1"));
    assert!(
        fixture_removed,
        "private Git and DB fixture must be removed after the run"
    );
    if factors.hydration {
        assert_eq!(applied, vec![staged], "only the requested generation may apply");
        assert_eq!(stale, (1..staged).collect::<Vec<_>>());
    } else {
        assert!(applied.is_empty());
        assert!(stale.is_empty());
    }
    let sink_bytes_per_s = (observation.sink_bytes as u128)
        .saturating_mul(1_000)
        .checked_div(observation.elapsed_ms.max(1))
        .unwrap_or_default();
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "harness": "perf_workloads_pty",
            "slice": "c",
            "case": case,
            "seed": seed,
            "git_rev": std::env::var("THEGN_AUDIT_GIT_REV").unwrap_or_else(|_| "unknown".into()),
            "factors": factors.label(),
            "build_environment": {
                "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "crate_version": env!("CARGO_PKG_VERSION"),
                "rustc": option_env!("RUSTC_VERSION").unwrap_or("unknown"),
                "build_settings": std::env::var("THEGN_AUDIT_BUILD_SETTINGS")
                    .unwrap_or_else(|_| "profile=release;features=default".into()),
                "cpus": std::thread::available_parallelism()
                    .map(std::num::NonZeroUsize::get)
                    .unwrap_or(1),
                "kernel": match std::fs::read_to_string("/proc/sys/kernel/osrelease") {
                    Ok(kernel) if !kernel.trim().is_empty() => kernel.trim().to_string(),
                    Ok(_) | Err(_) => "unknown".to_string(),
                },
                "worktrees": 2,
                "fixture_path_isolated": true
            },
            "model": {
                "staged_generations": (1..=staged).collect::<Vec<_>>(),
                "applied_generations": applied,
                "discarded_stale_generations": stale,
                "active_worktree": active_worktree,
                "accepted_model_worktree": accepted_model_worktree,
                "active_sidebar_row": active_sidebar_row,
                "bootstrap_build_model_calls": 1,
                "switch_hydration_build_model_calls": build_model_calls - 1,
                "total_build_model_calls": build_model_calls,
            },
            "input_switches": switch_operations,
            "effective_factors": factors.label(),
            "sink_bytes_per_s": sink_bytes_per_s,
            "pty_sink": observation,
            "cleanup": {"fixture_removed": fixture_removed, "fixture_root_private": true},
            "scope": "private local Git/DB build_model fixture interleaved with deterministic producers through the bounded FrameWriter and its controlled sink; timestamped tab inputs use the shared host worktree-key handler, including the live tab/sidebar model refresh; no live event loop, provider, native PTY, compositor, or physical paint"
        })).expect("serialize interactive contention result")
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn host_tab_key_selects_only_a_known_worktree() {
        let (_tmp, _env, _db, mut session) = private_model_fixture();
        let original = session.active;
        assert!(!crate::run::activate_worktree_tab_key(
            &mut session,
            "tab:missing"
        ));
        assert_eq!(session.active, original);
        assert!(!crate::run::activate_worktree_tab_key(
            &mut session,
            "repo:fixture"
        ));
        assert!(crate::run::activate_worktree_tab_key(
            &mut session,
            "tab:fixture/1"
        ));
        assert_eq!(
            session.active_group().expect("selected group").name,
            "fixture/1"
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_model_fixture_overrides_ambient_config_and_disables_housekeeping() {
        let (tmp, _env, _db, _session) = private_model_fixture();
        let expected = tmp.path().join("config/thegn");
        assert_eq!(thegn_core::util::thegn_config_dir(), expected);
        let config = crate::hydrate::load_hydration_config();
        assert!(!config.placement.enabled);
        assert!(!config.lifecycle.enabled);
    }

    #[cfg(unix)]
    #[test]
    fn host_tab_handler_refreshes_model_and_marks_worktree_switch() {
        let (_tmp, _env, _db, mut session) = private_model_fixture();
        let mut model = crate::hydrate::build_initial_model(&session, None);
        let mut sidebar = crate::run::SidebarState::default();
        let mut switch_at = None;

        assert!(crate::run::handle_worktree_tab_key(
            &mut session,
            &mut model,
            &mut sidebar,
            "tab:fixture/1",
            &mut switch_at,
        ));

        assert_eq!(model.worktree, "fixture/1");
        let first_stamp = switch_at.expect("first input switch stamp").0;
        assert_eq!(
            switch_at.map(|(_, kind)| kind),
            Some(crate::perf::SwitchKind::Worktree)
        );
        assert!(model.sidebar_rows.iter().any(|row| row.active));

        assert!(crate::run::handle_worktree_tab_key(
            &mut session,
            &mut model,
            &mut sidebar,
            "tab:fixture/0",
            &mut switch_at,
        ));
        let second_stamp = switch_at.expect("second input switch stamp").0;
        assert!(second_stamp > first_stamp);
        assert_eq!(model.worktree, "fixture/0");
        assert!(model.sidebar_rows.iter().any(|row| row.active));
    }

    #[test]
    fn same_seed_repeats_timestamped_tab_input_plan() {
        let worktrees = vec!["fixture/0".to_string(), "fixture/1".to_string()];
        let first = timestamped_tab_inputs(644, &worktrees);
        assert_eq!(timestamped_tab_inputs(644, &worktrees), first);
        assert_eq!(first.len(), 5);
        assert!(first.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert_eq!(
            first.last().map(|(_, key)| key.as_str()),
            Some("tab:fixture/1")
        );
    }

    #[test]
    fn same_seed_gives_same_fingerprint_for_every_kind() {
        for kind in ProducerKind::ALL {
            assert_eq!(
                fingerprint(&generate(kind, 7, 8192)),
                fingerprint(&generate(kind, 7, 8192))
            );
        }
    }

    #[test]
    fn different_seed_changes_the_fingerprint_for_random_kinds() {
        for kind in [
            ProducerKind::ContinuousText,
            ProducerKind::EscapeHeavy,
            ProducerKind::SmallChunks,
            ProducerKind::FlooderPlusQuiet,
        ] {
            assert_ne!(
                fingerprint(&generate(kind, 7, 8192)),
                fingerprint(&generate(kind, 8, 8192))
            );
        }
    }

    #[test]
    fn escape_heavy_chunks_never_split_a_sequence() {
        for chunk in &generate(ProducerKind::EscapeHeavy, 11, 8192)[0] {
            let Some(last_escape) = chunk.bytes.iter().rposition(|byte| *byte == 0x1b) else {
                continue;
            };
            assert_eq!(chunk.bytes.get(last_escape + 1), Some(&b'['));
            assert!(chunk.bytes.get(last_escape + 2..).is_some_and(|tail| {
                tail.iter()
                    .take_while(|byte| **byte != 0x1b)
                    .any(|byte| (0x40..=0x7e).contains(byte))
            }));
        }
    }

    #[test]
    fn output_then_exit_ends_with_the_marker() {
        let chunks = generate(ProducerKind::OutputThenExit, 11, 8192);
        assert_eq!(
            chunks[0].last().map(|chunk| chunk.bytes.as_slice()),
            Some(&b"\x1b[0m[exit 0]\r\n"[..])
        );
    }

    #[test]
    fn flooder_plus_quiet_has_two_producers_with_rising_seq() {
        let chunks = generate(ProducerKind::FlooderPlusQuiet, 11, 70_000);
        assert_eq!(chunks.len(), 2);
        for producer in &chunks {
            assert!(producer.windows(2).all(|pair| pair[0].seq < pair[1].seq));
        }
    }

    #[test]
    fn fast_sink_preserves_order_and_accounting() {
        for kind in ProducerKind::ALL {
            let observation = run_case(kind, 11, SinkMode::Fast, 8 * 1024, LoadFactors::none());
            assert!(
                observation.ordered,
                "{} fast stream preserves admitted order",
                kind.label()
            );
            assert_eq!(observation.refused_chunks, 0);
            assert_eq!(observation.sink_bytes, observation.produced_bytes);
            assert_eq!(
                observation.accepted_chunks + observation.refused_chunks,
                observation.produced_chunks
            );
            assert_eq!(
                observation.joined_producers,
                generate(kind, 11, 8 * 1024).len()
            );
        }
    }

    #[test]
    fn throttled_sink_keeps_order_and_accounting() {
        for kind in [ProducerKind::ContinuousText, ProducerKind::FlooderPlusQuiet] {
            let observation = run_case(
                kind,
                11,
                SinkMode::Throttled {
                    per_write: Duration::from_millis(1),
                },
                16 * 1024,
                LoadFactors::none(),
            );
            assert!(
                observation.ordered,
                "{} throttled stream preserves admitted order",
                kind.label()
            );
            assert!(
                observation.elapsed_ms < 5_000,
                "throttled case returns within a generous bound: {}ms",
                observation.elapsed_ms
            );
            assert_eq!(
                observation.accepted_chunks + observation.refused_chunks,
                observation.produced_chunks
            );
            assert_eq!(
                observation.joined_producers,
                generate(kind, 11, 16 * 1024).len()
            );
        }
    }

    #[test]
    fn failing_sink_reports_a_degraded_writer_and_returns() {
        let observation = run_case(
            ProducerKind::ContinuousText,
            11,
            SinkMode::FailAfter { writes: 1 },
            16 * 1024,
            LoadFactors::none(),
        );
        assert!(
            observation.ordered,
            "failed stream remains an admitted-order prefix"
        );
        assert!(observation.sink_writes >= 1);
        assert!(
            observation.elapsed_ms < 5_000,
            "failure case returns within a generous bound: {}ms",
            observation.elapsed_ms
        );
        assert_eq!(observation.joined_producers, 1);
    }

    #[test]
    fn run_case_joins_every_producer() {
        for kind in [ProducerKind::FlooderPlusQuiet, ProducerKind::ContinuousText] {
            let total = 16 * 1024;
            let observation = run_case(kind, 11, SinkMode::Fast, total, LoadFactors::none());
            assert_eq!(
                observation.joined_producers,
                generate(kind, 11, total).len()
            );
        }
    }

    #[test]
    fn flooder_plus_quiet_fast_sink_admits_quiet_output() {
        let observation = run_case(
            ProducerKind::FlooderPlusQuiet,
            11,
            SinkMode::Fast,
            128 * 1024,
            LoadFactors::none(),
        );
        assert!(observation.quiet_progress.is_some_and(|chunks| chunks > 0));
        assert!(
            observation
                .admitted_order
                .iter()
                .any(|(producer, _)| *producer == 1)
        );
    }

    /// Run with `cargo test -p thegn-host --release perf_workloads_pty --
    /// --ignored --nocapture` to emit raw, machine-readable observations.
    #[test]
    #[ignore = "controlled PTY-shaped sink workload; opt-in, machine-dependent"]
    #[allow(
        clippy::disallowed_macros,
        reason = "opt-in fixture emits measured artifact"
    )]
    fn controlled_pty_sink_matrix() {
        let seed = std::env::var("THEGN_AUDIT_SEED")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let total_bytes = std::env::var("THEGN_AUDIT_BYTES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(262144);
        let modes = [
            SinkMode::Fast,
            SinkMode::Throttled {
                per_write: Duration::from_millis(2),
            },
            SinkMode::FailAfter { writes: 3 },
        ];
        let factor_cases = LoadFactors::audit_cases();
        let cases = factor_cases.as_slice();
        let observations = ProducerKind::ALL
            .into_iter()
            .flat_map(|kind| {
                modes.into_iter().flat_map(move |mode| {
                    cases
                        .iter()
                        .copied()
                        .map(move |factors| run_case(kind, seed, mode, total_bytes, factors))
                })
            })
            .collect::<Vec<_>>();
        let artifact = serde_json::json!({
            "manifest": audit_manifest(seed, total_bytes, &factor_cases),
            "observations": observations
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&artifact).expect("serialize workload artifact")
        );
    }

    #[test]
    fn same_seed_same_fingerprint_with_factors_on() {
        let factors = LoadFactors::all();
        let first = run_case(ProducerKind::EscapeHeavy, 7, SinkMode::Fast, 8192, factors);
        let second = run_case(ProducerKind::EscapeHeavy, 7, SinkMode::Fast, 8192, factors);
        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(first.factors, "log_burst+recording+hydration");
    }

    #[test]
    fn factors_join_load_threads() {
        let observation = run_case(
            ProducerKind::FlooderPlusQuiet,
            11,
            SinkMode::Fast,
            128 * 1024,
            LoadFactors::all(),
        );
        assert_eq!(observation.joined_load_threads, 1);
        assert!(observation.quiet_progress.is_some_and(|chunks| chunks > 0));
        assert!(observation.factor_counts.recording_bytes > 0);
        assert!(observation.factor_counts.log_burst_lines > 0);
        let mut samples = Vec::new();
        crate::platform::thread_census::sample_self(&mut samples, 256);
        assert!(
            !samples
                .iter()
                .any(|sample| sample.comm_str() == "thegn-wl-log")
        );
    }

    #[test]
    fn failing_sink_with_factors_still_returns() {
        let observation = run_case(
            ProducerKind::ContinuousText,
            11,
            SinkMode::FailAfter { writes: 1 },
            16 * 1024,
            LoadFactors::all(),
        );
        assert!(observation.elapsed_ms < 5_000);
        assert_eq!(observation.joined_load_threads, 1);
        assert!(observation.factor_counts.recording_bytes > 0);
    }

    #[test]
    fn manifest_contains_slice_b_factor_and_host_keys() {
        let manifest = audit_manifest(11, 8192, &[LoadFactors::log_burst(), LoadFactors::all()]);
        let object = manifest.as_object().expect("manifest object");
        for key in [
            "git_rev",
            "rustc",
            "cpus",
            "kernel",
            "factors",
            "factor_list",
            "factor_support",
            "slice",
        ] {
            assert!(object.contains_key(key), "manifest key {key}");
        }
        assert_eq!(object.get("slice"), Some(&serde_json::json!("b")));
        assert_eq!(
            object
                .get("factor_support")
                .and_then(|support| support.get("hydration"))
                .and_then(|hydration| hydration.get("supported")),
            Some(&serde_json::json!(false))
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "private interactive contention smoke; release profile, machine-dependent, opt-in only"]
    #[allow(
        clippy::disallowed_macros,
        reason = "opt-in fixture emits measured artifact"
    )]
    fn interactive_contention_smoke() {
        run_interactive_contention("smoke");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "private interactive contention stall; release profile, machine-dependent, opt-in only"]
    #[allow(
        clippy::disallowed_macros,
        reason = "opt-in fixture emits measured artifact"
    )]
    fn interactive_contention_stall() {
        run_interactive_contention("stall");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "private interactive contention cleanup; release profile, machine-dependent, opt-in only"]
    #[allow(
        clippy::disallowed_macros,
        reason = "opt-in fixture emits measured artifact"
    )]
    fn interactive_contention_cleanup() {
        run_interactive_contention("cleanup");
    }
}
