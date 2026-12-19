//! Plugin stream framing bench (WS10-P2-04). Decision record:
//! `docs/audits/plugin-stream-framing-2026-11.md`.
//!
//! Measures NDJSON `stream.data`-shaped frames (base64 `data`) round-tripped
//! through a child echo process, against a raw-pipe baseline (no JSON, no
//! base64). Children: this binary re-executed with `--echo-child` (Rust), and
//! `examples/plugins/python/bench_echo.py` (Python, stdlib). Self-contained: it
//! does not use plugin API or provider code.
//!
//! Run with `cargo bench -p thegn-svc --bench plugin_framing`. Wall-clock
//! results are advisory (B9). Every child is waited on before its bench ends.

use std::io::{BufRead, BufReader, Write};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use criterion::{BenchmarkId, Criterion, Throughput};

const CHUNK: usize = 32 * 1024;
const SIZES: [usize; 4] = [1, 1024, CHUNK, 1024 * 1024];
const LATENCY_WARMUP: usize = 200;
const LATENCY_ROUNDS: usize = 2000;
const PYTHON_ECHO: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../examples/plugins/python/bench_echo.py"
);

#[derive(Clone, Copy)]
enum Kind {
    Raw,
    Rust,
    Python,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Raw => "raw",
            Kind::Rust => "rust",
            Kind::Python => "python",
        }
    }

    /// Raw is the baseline: payload plus newline, no JSON and no base64.
    fn framed(self) -> bool {
        !matches!(self, Kind::Raw)
    }

    fn command(self) -> Command {
        match self {
            Kind::Raw => Command::new("cat"),
            Kind::Rust => {
                let mut c = Command::new(std::env::current_exe().expect("bench binary path"));
                c.arg("--echo-child");
                c
            }
            Kind::Python => {
                let mut c = Command::new("python3");
                c.arg(PYTHON_ECHO);
                c
            }
        }
    }
}

/// Rust echo child: decode `data`, re-encode it, write the line back.
fn echo_child() {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line.expect("read echo stdin");
        let mut v: serde_json::Value = serde_json::from_str(&line).expect("echo json");
        let raw = B64
            .decode(v["data"].as_str().expect("data field"))
            .expect("base64");
        v["data"] = serde_json::Value::String(B64.encode(&raw));
        serde_json::to_writer(&mut out, &v).expect("write echo");
        out.write_all(b"\n").expect("write echo");
        out.flush().expect("flush echo");
    }
}

struct Peer {
    reaper: ChildReaper,
    w: ChildStdin,
    r: BufReader<ChildStdout>,
}

/// Owns the child across panics so every spawned process is reaped.
struct ChildReaper(Option<Child>);

impl ChildReaper {
    fn terminate(&mut self) {
        if let Some(child) = &mut self.0 {
            // best-effort: release a concurrent writer after the reader detects a bad reply.
            match child.kill() {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {}
                Err(_) => {}
            }
        }
    }

    fn finish(&mut self) {
        if let Some(mut child) = self.0.take() {
            let status = child.wait().expect("reap echo child");
            assert!(status.success(), "echo child exited unsuccessfully: {status}");
        }
    }
}

impl Drop for ChildReaper {
    #[allow(clippy::disallowed_macros)] // failure diagnostics belong on benchmark stderr
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            // best-effort: a failed benchmark path must still terminate and reap its child.
            match child.kill() {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {}
                Err(_) => {}
            }
            // best-effort: kill may report InvalidInput if the child exited between operations.
            match child.wait() {
                Ok(_) => {}
                Err(_) => {}
            }
        }
    }
}

impl Peer {
    fn spawn(kind: Kind) -> Self {
        let mut child = kind
            .command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn echo child");
        let w = child.stdin.take().expect("echo child stdin");
        let stdout = child.stdout.take().expect("echo child stdout");
        let r = BufReader::with_capacity(1 << 20, stdout);
        Self {
            reaper: ChildReaper(Some(child)),
            w,
            r,
        }
    }

    /// Close the pipes first (the child exits on EOF), then reap the child.
    fn finish(self) {
        let Self { reaper, w, r } = self;
        drop(w);
        drop(r);
        let mut reaper = reaper;
        reaper.finish();
    }
}

fn write_frame(w: &mut impl Write, framed: bool, seq: u64, payload: &[u8]) {
    let mut bytes = if framed {
        let frame = serde_json::json!({
            "stream": 3, "seq": seq, "data": B64.encode(payload), "ch": "out"
        });
        serde_json::to_vec(&frame).expect("encode frame")
    } else {
        payload.to_vec()
    };
    bytes.push(b'\n');
    w.write_all(&bytes).expect("write frame");
}

/// Reads one echoed line and returns its decoded payload length.
fn read_frame(r: &mut impl BufRead, framed: bool, line: &mut String) -> usize {
    line.clear();
    let n = r.read_line(line).expect("read echo");
    assert!(n > 0, "echo child closed stdout");
    if framed {
        let v: serde_json::Value = serde_json::from_str(line).expect("echo json");
        B64.decode(v["data"].as_str().expect("data field"))
            .expect("base64")
            .len()
    } else {
        n - 1
    }
}

fn read_chunks(r: &mut impl BufRead, framed: bool, payload: &[u8]) {
    let mut line = String::new();
    for chunk in payload.chunks(CHUNK) {
        let got = read_frame(r, framed, &mut line);
        assert_eq!(got, chunk.len(), "echo length mismatch");
    }
}

/// One burst writes and drains concurrently, including raw 32 KiB payloads.
fn round_trip(p: &mut Peer, framed: bool, payload: &[u8]) {
    let Peer { w, r, reaper, .. } = p;
    if payload.len() < CHUNK {
        for (seq, chunk) in payload.chunks(CHUNK).enumerate() {
            write_frame(w, framed, seq as u64, chunk);
        }
        read_chunks(r, framed, payload);
        return;
    }
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .name("plugin-framing-writer".into())
            .spawn_scoped(s, move || {
                for (seq, chunk) in payload.chunks(CHUNK).enumerate() {
                    write_frame(w, framed, seq as u64, chunk);
                }
            })
            .expect("spawn scoped benchmark writer");
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| read_chunks(r, framed, payload))) {
            reaper.terminate();
            resume_unwind(panic);
        }
    });
}

fn python_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn bench_framing(c: &mut Criterion, kinds: &[Kind]) {
    let mut group = c.benchmark_group("plugin_framing");
    for &kind in kinds {
        for size in SIZES {
            let payload = vec![b'a'; size];
            group.throughput(Throughput::BytesDecimal(size as u64));
            group.bench_with_input(
                BenchmarkId::new(kind.name(), size),
                &payload,
                |b, payload| {
                    let mut peer = Peer::spawn(kind);
                    b.iter(|| round_trip(&mut peer, kind.framed(), payload));
                    peer.finish();
                },
            );
        }
    }
    group.finish();

    // Separate group prevents the previous payload throughput from labeling cold start.
    let mut cold = c.benchmark_group("plugin_framing_cold_start");
    for &kind in kinds {
        cold.bench_function(kind.name(), |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    let t = Instant::now();
                    let mut peer = Peer::spawn(kind);
                    round_trip(&mut peer, kind.framed(), b"x");
                    total += t.elapsed();
                    peer.finish();
                }
                total
            })
        });
    }
    cold.finish();
}

/// Nearest-rank percentile over sorted samples.
fn pct(sorted: &[u128], p: f64) -> u128 {
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

#[allow(clippy::disallowed_macros)] // benchmark measurements are emitted for the decision record
fn latency_report(kind: Kind) {
    for size in SIZES {
        let payload = vec![b'k'; size];
        let mut peer = Peer::spawn(kind);
        let mut lat = Vec::with_capacity(LATENCY_ROUNDS);
        for i in 0..(LATENCY_WARMUP + LATENCY_ROUNDS) {
            let t = Instant::now();
            round_trip(&mut peer, kind.framed(), &payload);
            if i >= LATENCY_WARMUP {
                lat.push(t.elapsed().as_micros());
            }
        }
        peer.finish();
        lat.sort_unstable();
        println!(
            "LATENCY label={} size={} p50_us={} p99_us={}",
            kind.name(),
            size,
            pct(&lat, 50.0),
            pct(&lat, 99.0)
        );
    }
}

/// Measure sustained pipelined round trips, matching the spike's decision metric.
#[allow(clippy::disallowed_macros)] // benchmark measurements are emitted for the decision record
fn pipeline_report(kind: Kind) {
    for size in SIZES {
        let payload = vec![b'a'; size.min(CHUNK)];
        let frames_per_burst = size.div_ceil(CHUNK);
        let bursts = if size == CHUNK { 2000 } else { (2000 / frames_per_burst).max(1) };
        let mut peer = Peer::spawn(kind);
        let Peer { w, r, .. } = &mut peer;
        let start = Instant::now();
        std::thread::scope(|s| {
            std::thread::Builder::new()
                .name("plugin-framing-pipeline-writer".into())
                .spawn_scoped(s, move || {
                    for burst in 0..bursts {
                        for frame in 0..frames_per_burst {
                            let seq = (burst * frames_per_burst + frame) as u64;
                            write_frame(w, kind.framed(), seq, &payload);
                        }
                    }
                })
                .expect("spawn scoped pipeline writer");
            let mut line = String::new();
            for _ in 0..(bursts * frames_per_burst) {
                read_frame(r, kind.framed(), &mut line);
            }
        });
        let elapsed = start.elapsed().as_secs_f64();
        let mbps = (size * bursts) as f64 / elapsed / 1_000_000.0;
        peer.finish();
        println!("PIPELINE label={} size={} mbps={mbps:.2}", kind.name(), size);
    }
}

/// Sample individual cold starts and report their median in milliseconds.
#[allow(clippy::disallowed_macros)] // benchmark measurements are emitted for the decision record
fn cold_start_report(kind: Kind) {
    let mut samples = Vec::with_capacity(20);
    for _ in 0..20 {
        let start = Instant::now();
        let mut peer = Peer::spawn(kind);
        round_trip(&mut peer, kind.framed(), b"x");
        samples.push(start.elapsed().as_micros());
        peer.finish();
    }
    samples.sort_unstable();
    println!("COLD label={} p50_us={}", kind.name(), pct(&samples, 50.0));
}

#[allow(clippy::disallowed_macros)] // benchmark status and measurements are user-facing output
fn main() {
    if std::env::args().nth(1).as_deref() == Some("--echo-child") {
        echo_child();
        return;
    }
    let mut kinds = vec![Kind::Raw, Kind::Rust];
    if python_available() {
        kinds.push(Kind::Python);
    } else {
        eprintln!("plugin_framing: python3 not found; skipping the Python child");
    }
    let mut c = Criterion::default().configure_from_args();
    bench_framing(&mut c, &kinds);
    for &kind in &kinds {
        latency_report(kind);
        pipeline_report(kind);
        cold_start_report(kind);
    }
    c.final_summary();
}
