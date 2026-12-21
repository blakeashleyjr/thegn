//! SCRATCH spike for THE-2117 (WS09-P0-04): benchmark a minimal wire-v2-shaped
//! mux over one `ssh localhost` exec to pick the default credit window and to
//! measure optimistic OPEN. Deleted after the numbers were recorded.
//!
//! The bench binary doubles as the throwaway agent: `mux_spike --agent` speaks
//! the frame layout on stdin/stdout. Run with
//! `cargo bench -p thegn-svc --bench mux_spike` (needs key login to localhost).
#![allow(clippy::disallowed_macros)] // scratch bench: results go to stdout/stderr

use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const HELLO: u8 = 0;
const OPEN: u8 = 1;
const OPEN_OK: u8 = 2;
const DATA: u8 = 4;
const CLOSE: u8 = 5;
const WINDOW: u8 = 6;
const PREAMBLE: &[u8] = b"\x00tgMUX\x02\n";

const KIND_ECHO: u8 = 0;
const KIND_FLOOD: u8 = 1;
const KIND_UNARY_NULL: u8 = 2;
const KIND_UNARY_SPAWN: u8 = 3;
const KIND_STATS: u8 = 9;

const FLOOD_CHUNK: usize = 16 * 1024;
const ECHO_PAYLOAD: usize = 64;
const FLOOD_CHAN: u32 = u32::MAX;

type Frame = (u8, u32, Vec<u8>);

fn write_frame(w: &mut impl Write, tag: u8, chan: u32, payload: &[u8]) -> std::io::Result<()> {
    let mut hdr = [0u8; 9];
    hdr[0] = tag;
    hdr[1..5].copy_from_slice(&chan.to_be_bytes());
    hdr[5..9].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&hdr)?;
    w.write_all(payload)
}

fn read_frame(r: &mut impl Read) -> std::io::Result<Frame> {
    let mut hdr = [0u8; 9];
    r.read_exact(&mut hdr)?;
    let chan = u32::from_be_bytes(hdr[1..5].try_into().unwrap());
    let len = u32::from_be_bytes(hdr[5..9].try_into().unwrap()) as usize;
    assert!(len <= 1 << 20, "frame too large");
    let mut p = vec![0u8; len];
    r.read_exact(&mut p)?;
    Ok((hdr[0], chan, p))
}

fn u32_of(p: &[u8]) -> u32 {
    u32::from_be_bytes(p[0..4].try_into().unwrap())
}

/// Send-side credit for one direction of one channel.
struct Credit {
    avail: Mutex<(u64, bool)>, // (bytes, closed)
    cv: Condvar,
}

impl Credit {
    fn new(n: u64) -> Arc<Self> {
        Arc::new(Self {
            avail: Mutex::new((n, false)),
            cv: Condvar::new(),
        })
    }
    fn grant(&self, n: u64) {
        self.avail.lock().unwrap().0 += n;
        self.cv.notify_all();
    }
    fn close(&self) {
        self.avail.lock().unwrap().1 = true;
        self.cv.notify_all();
    }
    /// Take up to `want` bytes, blocking while credit is 0. None once closed.
    fn take(&self, want: u64) -> Option<u64> {
        let mut g = self.avail.lock().unwrap();
        loop {
            if g.1 {
                return None;
            }
            if g.0 > 0 {
                let n = g.0.min(want);
                g.0 -= n;
                return Some(n);
            }
            g = self.cv.wait(g).unwrap();
        }
    }
}

// ---------------------------------------------------------------- agent side

fn agent_main() {
    let stdin = std::io::stdin();
    let mut r = BufReader::with_capacity(1 << 16, stdin.lock());
    let mut pre = [0u8; 8];
    r.read_exact(&mut pre).expect("preamble");
    assert_eq!(&pre, PREAMBLE);
    let (hello_tag, _, _) = read_frame(&mut r).expect("hello");
    assert_eq!(hello_tag, HELLO);

    // One writer thread owns stdout; every producer queues whole frames (FIFO).
    let (wtx, wrx) = channel::<Frame>();
    let writer = thread::spawn(move || {
        let mut out = BufWriter::with_capacity(1 << 16, std::io::stdout().lock());
        out.write_all(PREAMBLE).unwrap();
        write_frame(&mut out, HELLO, 0, &[]).unwrap();
        out.flush().unwrap();
        while let Ok((t, c, p)) = wrx.recv() {
            if write_frame(&mut out, t, c, &p).is_err() {
                break;
            }
            // Coalesce whatever is already queued, then flush.
            while let Ok((t, c, p)) = wrx.try_recv() {
                if write_frame(&mut out, t, c, &p).is_err() {
                    return;
                }
            }
            if out.flush().is_err() {
                break;
            }
        }
    });

    let mut credits: HashMap<u32, Arc<Credit>> = HashMap::new();
    let mut unary: HashMap<u32, Sender<Vec<u8>>> = HashMap::new();
    let mut workers = Vec::new();
    let mut kinds: HashMap<u32, (u8, u32)> = HashMap::new();
    let mut consumed: HashMap<u32, u64> = HashMap::new();

    while let Ok((tag, chan, p)) = read_frame(&mut r) {
        match tag {
            OPEN => {
                let kind = p[0];
                let window = u32_of(&p[1..5]);
                kinds.insert(chan, (kind, window));
                let credit = Credit::new(u64::from(window));
                credits.insert(chan, credit.clone());
                let wtx = wtx.clone();
                match kind {
                    KIND_ECHO => wtx.send((OPEN_OK, chan, vec![])).unwrap(),
                    KIND_FLOOD => {
                        wtx.send((OPEN_OK, chan, vec![])).unwrap();
                        workers.push(thread::spawn(move || {
                            let chunk: Vec<u8> = b"y\n".repeat(FLOOD_CHUNK / 2);
                            while let Some(n) = credit.take(FLOOD_CHUNK as u64) {
                                if wtx
                                    .send((DATA, chan, chunk[..n as usize].to_vec()))
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }));
                    }
                    KIND_UNARY_NULL | KIND_UNARY_SPAWN => {
                        // Buffered until the channel is "ready" (B40(f)): the
                        // mpsc is the buffer; DATA may arrive before OPEN_OK.
                        let (tx, rx) = channel::<Vec<u8>>();
                        unary.insert(chan, tx);
                        workers.push(thread::spawn(move || unary_worker(kind, chan, rx, wtx)));
                    }
                    KIND_STATS => {
                        let st = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
                        let hwm = st
                            .lines()
                            .find(|l| l.starts_with("VmHWM"))
                            .unwrap_or("")
                            .to_owned();
                        wtx.send((OPEN_OK, chan, vec![])).unwrap();
                        wtx.send((DATA, chan, hwm.into_bytes())).unwrap();
                    }
                    _ => panic!("kind"),
                }
            }
            DATA => {
                let (kind, window) = kinds[&chan];
                match kind {
                    KIND_ECHO => {
                        let c = credits[&chan].clone();
                        let n = p.len() as u64;
                        let _ = c.take(n); // best-effort: echo payloads are tiny
                        wtx.send((DATA, chan, p)).unwrap();
                    }
                    _ => {
                        if let Some(tx) = unary.get(&chan) {
                            let _ = tx.send(p); // best-effort: worker may be done
                        }
                    }
                }
                // Grant client->agent credit back at half window.
                let e = consumed.entry(chan).or_default();
                *e += 1;
                if *e * 2 >= u64::from(window) {
                    wtx.send((WINDOW, chan, (*e as u32).to_be_bytes().to_vec()))
                        .unwrap();
                    *e = 0;
                }
            }
            WINDOW => {
                if let Some(c) = credits.get(&chan) {
                    c.grant(u64::from(u32_of(&p)));
                }
            }
            CLOSE => {
                if let Some(c) = credits.remove(&chan) {
                    c.close();
                }
                unary.remove(&chan);
                kinds.remove(&chan);
                wtx.send((CLOSE, chan, vec![])).unwrap();
            }
            _ => {}
        }
    }
    for c in credits.values() {
        c.close();
    }
    drop(unary);
    for w in workers {
        let _ = w.join(); // best-effort: shutdown
    }
    drop(wtx);
    let _ = writer.join(); // best-effort: shutdown
}

fn unary_worker(kind: u8, chan: u32, rx: Receiver<Vec<u8>>, wtx: Sender<Frame>) {
    if kind == KIND_UNARY_SPAWN {
        // Stand-in for the real channel setup cost (a git read spawns git).
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn cat");
        let _ = wtx.send((OPEN_OK, chan, vec![])); // best-effort: client may be gone
        let req = rx.recv().unwrap_or_default();
        let mut sin = child.stdin.take().unwrap();
        sin.write_all(&req).unwrap();
        drop(sin);
        let mut out = Vec::new();
        child.stdout.take().unwrap().read_to_end(&mut out).unwrap();
        let _ = child.wait(); // best-effort: reap; no zombies
        let _ = wtx.send((DATA, chan, out)); // best-effort
    } else {
        let _ = wtx.send((OPEN_OK, chan, vec![])); // best-effort
        let req = rx.recv().unwrap_or_default();
        let _ = wtx.send((DATA, chan, req)); // best-effort
    }
    let _ = wtx.send((CLOSE, chan, vec![])); // best-effort
}

// --------------------------------------------------------------- client side

fn ssh_base() -> Command {
    let mut c = Command::new("ssh");
    c.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=accept-new",
    ]);
    c
}

struct Mux {
    child: Child,
    w: Arc<Mutex<BufWriter<ChildStdin>>>,
    routes: Arc<Mutex<HashMap<u32, Sender<Frame>>>>,
    flood_bytes: Arc<AtomicU64>,
    window: u32,
    reader: Option<thread::JoinHandle<()>>,
    next_chan: u32,
}

impl Mux {
    fn connect(window: u32) -> Self {
        let exe = std::env::current_exe().unwrap();
        let mut child = ssh_base()
            .args([
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
                "localhost",
            ])
            .arg(format!("{} --agent", exe.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("ssh");
        let mut w = BufWriter::new(child.stdin.take().unwrap());
        w.write_all(PREAMBLE).unwrap();
        write_frame(&mut w, HELLO, 0, &[]).unwrap();
        w.flush().unwrap();
        let w = Arc::new(Mutex::new(w));
        let mut r = BufReader::with_capacity(1 << 16, child.stdout.take().unwrap());
        let mut pre = [0u8; 8];
        r.read_exact(&mut pre).unwrap();
        assert_eq!(&pre, PREAMBLE);
        assert_eq!(read_frame(&mut r).unwrap().0, HELLO);
        let routes: Arc<Mutex<HashMap<u32, Sender<Frame>>>> = Arc::default();
        let flood_bytes = Arc::new(AtomicU64::new(0));
        let reader = {
            let (routes, w, fb) = (routes.clone(), Arc::downgrade(&w), flood_bytes.clone());
            thread::spawn(move || {
                // chan -> bytes consumed since last WINDOW, for flood channels.
                let mut pending: HashMap<u32, u64> = HashMap::new();
                while let Ok((tag, chan, p)) = read_frame(&mut r) {
                    if tag == DATA && chan == FLOOD_CHAN {
                        // Flood channel: consume instantly, return credit at half window.
                        fb.fetch_add(p.len() as u64, Ordering::Relaxed);
                        let e = pending.entry(chan).or_default();
                        *e += p.len() as u64;
                        if *e * 2 >= u64::from(window) {
                            let Some(w) = w.upgrade() else { break };
                            let mut g = w.lock().unwrap();
                            let _ = write_frame(&mut *g, WINDOW, chan, &(*e as u32).to_be_bytes())
                                .and_then(|()| g.flush()); // best-effort
                            *e = 0;
                        }
                        continue;
                    }
                    if tag == WINDOW {
                        continue; // client->agent credit is never exhausted by these workloads
                    }
                    let tx = routes.lock().unwrap().get(&chan).cloned();
                    if let Some(tx) = tx {
                        let _ = tx.send((tag, chan, p)); // best-effort
                    }
                }
            })
        };
        Self {
            child,
            w,
            routes,
            flood_bytes,
            window,
            reader: Some(reader),
            next_chan: 1,
        }
    }

    fn send(&self, frames: &[(u8, u32, &[u8])]) {
        let mut g = self.w.lock().unwrap();
        for (t, c, p) in frames {
            write_frame(&mut *g, *t, *c, p).unwrap();
        }
        g.flush().unwrap();
    }

    fn open_payload(&self, kind: u8) -> Vec<u8> {
        let mut v = vec![kind];
        v.extend_from_slice(&self.window.to_be_bytes());
        v
    }

    fn route(&mut self, chan: u32) -> Receiver<Frame> {
        let (tx, rx) = channel();
        self.routes.lock().unwrap().insert(chan, tx);
        rx
    }

    fn alloc(&mut self) -> u32 {
        self.next_chan += 1;
        self.next_chan
    }

    fn shutdown(mut self) {
        // Closing stdin ends the agent's read loop; it then exits and ssh exits.
        drop(self.w);
        let _ = self.reader.take().unwrap().join(); // best-effort
        let _ = self.child.wait(); // reap ssh
    }
}

fn pct(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let i = ((v.len() as f64 - 1.0) * p).round() as usize;
    v[i]
}

/// An echo endpoint: send 64 bytes, block until the 64 bytes come back.
trait Echo: Send {
    fn rtt(&mut self) -> Duration;
}

struct MuxEcho {
    w: Arc<Mutex<BufWriter<ChildStdin>>>,
    chan: u32,
    rx: Receiver<Frame>,
}

impl Echo for MuxEcho {
    fn rtt(&mut self) -> Duration {
        let buf = [b'e'; ECHO_PAYLOAD];
        let t0 = Instant::now();
        {
            let mut g = self.w.lock().unwrap();
            write_frame(&mut *g, DATA, self.chan, &buf).unwrap();
            g.flush().unwrap();
        }
        let mut got = 0;
        while got < ECHO_PAYLOAD {
            let (t, _, p) = self.rx.recv().unwrap();
            if t == DATA {
                got += p.len();
            }
        }
        t0.elapsed()
    }
}

struct SshEcho {
    child: Child,
    sin: ChildStdin,
    sout: std::process::ChildStdout,
}

impl Echo for SshEcho {
    fn rtt(&mut self) -> Duration {
        let buf = [b'e'; ECHO_PAYLOAD - 1];
        let t0 = Instant::now();
        self.sin.write_all(&buf).unwrap();
        self.sin.write_all(b"\n").unwrap();
        self.sin.flush().unwrap();
        let mut got = [0u8; ECHO_PAYLOAD];
        self.sout.read_exact(&mut got).unwrap();
        t0.elapsed()
    }
}

const SAMPLES_PER_CHAN: usize = 400;
const GAP: Duration = Duration::from_millis(5);

/// Run the 7 echo endpoints concurrently, `SAMPLES_PER_CHAN` each, with a
/// jittered ~5 ms think gap (interactive typing is sparse, not back-to-back).
fn echo_phase(eps: Vec<Box<dyn Echo>>) -> (Vec<Box<dyn Echo>>, Vec<f64>) {
    let hs: Vec<_> = eps
        .into_iter()
        .enumerate()
        .map(|(i, mut ep)| {
            thread::spawn(move || {
                let mut s = Vec::with_capacity(SAMPLES_PER_CHAN);
                let mut x: u64 = 0x9e37_79b9 ^ (i as u64 * 7919);
                for _ in 0..SAMPLES_PER_CHAN {
                    s.push(ep.rtt().as_secs_f64() * 1e6);
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    thread::sleep(GAP + Duration::from_micros(x % 2000));
                }
                (ep, s)
            })
        })
        .collect();
    let mut eps = Vec::new();
    let mut all = Vec::new();
    for h in hs {
        let (ep, s) = h.join().unwrap();
        eps.push(ep);
        all.extend(s);
    }
    (eps, all)
}

struct Row {
    label: String,
    idle_p50: f64,
    idle_p99: f64,
    flood_p50: f64,
    flood_p99: f64,
    mbps: f64,
}

fn print_row(r: &Row) {
    println!(
        "{:<22} idle p50 {:>7.0}us p99 {:>7.0}us | flood p50 {:>7.0}us p99 {:>7.0}us | ratio {:>5.2} | flood {:>7.1} MB/s",
        r.label,
        r.idle_p50,
        r.idle_p99,
        r.flood_p50,
        r.flood_p99,
        r.flood_p99 / r.idle_p99,
        r.mbps
    );
}

fn run_mux(window: u32) -> Row {
    let mut mux = Mux::connect(window);
    let mut eps: Vec<Box<dyn Echo>> = Vec::new();
    for _ in 0..7 {
        let chan = mux.alloc();
        let rx = mux.route(chan);
        mux.send(&[(OPEN, chan, &mux.open_payload(KIND_ECHO))]);
        assert_eq!(rx.recv().unwrap().0, OPEN_OK);
        eps.push(Box::new(MuxEcho {
            w: mux.w.clone(),
            chan,
            rx,
        }));
    }
    let (eps, mut idle) = echo_phase(eps);
    let flood_chan = FLOOD_CHAN;
    let rx = mux.route(flood_chan);
    mux.send(&[(OPEN, flood_chan, &mux.open_payload(KIND_FLOOD))]);
    assert_eq!(rx.recv().unwrap().0, OPEN_OK);
    thread::sleep(Duration::from_millis(200)); // reach steady state
    let b0 = mux.flood_bytes.load(Ordering::Relaxed);
    let t0 = Instant::now();
    let (eps, mut flood) = echo_phase(eps);
    let mbps =
        (mux.flood_bytes.load(Ordering::Relaxed) - b0) as f64 / t0.elapsed().as_secs_f64() / 1e6;
    mux.send(&[(CLOSE, flood_chan, &[])]);
    for (i, _) in eps.iter().enumerate() {
        mux.send(&[(CLOSE, 2 + i as u32, &[])]);
    }
    drop(eps);
    let sc = mux.alloc();
    let srx = mux.route(sc);
    mux.send(&[(OPEN, sc, &mux.open_payload(KIND_STATS))]);
    assert_eq!(srx.recv().unwrap().0, OPEN_OK);
    let hwm = String::from_utf8(srx.recv().unwrap().2).unwrap();
    println!("  agent after window {} KiB run: {hwm}", window / 1024);
    mux.shutdown();
    Row {
        label: format!("mux window {} KiB", window / 1024),
        idle_p50: pct(&mut idle, 0.5),
        idle_p99: pct(&mut idle, 0.99),
        flood_p50: pct(&mut flood, 0.5),
        flood_p99: pct(&mut flood, 0.99),
        mbps,
    }
}

fn run_controlmaster(dir: &std::path::Path) -> Row {
    let ctl = dir.join("cm.sock");
    let ctl_s = ctl.display().to_string();
    let mut master = ssh_base()
        .args([
            "-M",
            "-N",
            "-o",
            &format!("ControlPath={ctl_s}"),
            "localhost",
        ])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    while !ctl.exists() {
        thread::sleep(Duration::from_millis(20));
    }
    let slave = |cmd: &str| {
        ssh_base()
            .args(["-S", &ctl_s, "localhost", cmd])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut eps: Vec<Box<dyn Echo>> = Vec::new();
    for _ in 0..7 {
        let mut c = slave("stdbuf -o0 cat");
        let (sin, sout) = (c.stdin.take().unwrap(), c.stdout.take().unwrap());
        let mut e = SshEcho {
            child: c,
            sin,
            sout,
        };
        e.rtt(); // warm
        eps.push(Box::new(e));
    }
    let (eps, mut idle) = echo_phase(eps);
    let mut yes = slave("yes");
    let mut yout = yes.stdout.take().unwrap();
    let ybytes = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let yt = {
        let (yb, stop) = (ybytes.clone(), stop.clone());
        thread::spawn(move || {
            let mut b = vec![0u8; 1 << 16];
            while !stop.load(Ordering::Relaxed) {
                match yout.read(&mut b) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        yb.fetch_add(n as u64, Ordering::Relaxed);
                    }
                }
            }
        })
    };
    thread::sleep(Duration::from_millis(200));
    let b0 = ybytes.load(Ordering::Relaxed);
    let t0 = Instant::now();
    let (eps, mut flood) = echo_phase(eps);
    let mbps = (ybytes.load(Ordering::Relaxed) - b0) as f64 / t0.elapsed().as_secs_f64() / 1e6;
    stop.store(true, Ordering::Relaxed);
    let _ = yes.kill(); // best-effort: local ssh client for `yes`
    let _ = yt.join(); // best-effort
    let _ = yes.wait(); // reap
    drop(eps); // closes stdin of each `cat` session (SshEcho drop below)
    let _ = Command::new("ssh")
        .args(["-S", &ctl_s, "-O", "exit", "localhost"])
        .stderr(Stdio::null())
        .status();
    let _ = master.wait(); // reap master
    Row {
        label: "ControlMaster 8 ssh".into(),
        idle_p50: pct(&mut idle, 0.5),
        idle_p99: pct(&mut idle, 0.99),
        flood_p50: pct(&mut flood, 0.5),
        flood_p99: pct(&mut flood, 0.99),
        mbps,
    }
}

impl Drop for SshEcho {
    fn drop(&mut self) {
        let _ = self.child.kill(); // best-effort: local ssh client process
        let _ = self.child.wait(); // reap
    }
}

const UNARY_N: usize = 300;

fn run_unary(window: u32) {
    let mut mux = Mux::connect(window);
    for (kind, kname) in [
        (KIND_UNARY_NULL, "null handler"),
        (KIND_UNARY_SPAWN, "spawn cat"),
    ] {
        for optimistic in [false, true] {
            let mut s = Vec::with_capacity(UNARY_N);
            for _ in 0..UNARY_N {
                let chan = mux.alloc();
                let rx = mux.route(chan);
                let req = vec![b'q'; 128];
                let open = mux.open_payload(kind);
                let t0 = Instant::now();
                if optimistic {
                    mux.send(&[(OPEN, chan, &open), (DATA, chan, &req)]);
                    assert_eq!(rx.recv().unwrap().0, OPEN_OK);
                } else {
                    mux.send(&[(OPEN, chan, &open)]);
                    assert_eq!(rx.recv().unwrap().0, OPEN_OK);
                    mux.send(&[(DATA, chan, &req)]);
                }
                let (t, _, p) = rx.recv().unwrap();
                assert_eq!((t, p.len()), (DATA, 128));
                assert_eq!(rx.recv().unwrap().0, CLOSE);
                s.push(t0.elapsed().as_secs_f64() * 1e6);
                mux.routes.lock().unwrap().remove(&chan);
                thread::sleep(Duration::from_millis(2));
            }
            println!(
                "unary {kname:<13} optimistic={optimistic:<5} p50 {:>7.0}us p99 {:>7.0}us",
                pct(&mut s, 0.5),
                pct(&mut s, 0.99)
            );
        }
    }
    mux.shutdown();
}

fn run_unary_controlmaster(dir: &std::path::Path) {
    let ctl = dir.join("cmu.sock");
    let ctl_s = ctl.display().to_string();
    let mut master = ssh_base()
        .args([
            "-M",
            "-N",
            "-o",
            &format!("ControlPath={ctl_s}"),
            "localhost",
        ])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    while !ctl.exists() {
        thread::sleep(Duration::from_millis(20));
    }
    let mut s = Vec::new();
    for _ in 0..100 {
        let t0 = Instant::now();
        let mut c = ssh_base()
            .args(["-S", &ctl_s, "localhost", "cat"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(&[b'q'; 128]).unwrap();
        let out = c.wait_with_output().unwrap();
        assert_eq!(out.stdout.len(), 128);
        s.push(t0.elapsed().as_secs_f64() * 1e6);
    }
    println!(
        "unary per-request ssh via ControlMaster (spawn cat)  p50 {:>7.0}us p99 {:>7.0}us",
        pct(&mut s, 0.5),
        pct(&mut s, 0.99)
    );
    let _ = Command::new("ssh")
        .args(["-S", &ctl_s, "-O", "exit", "localhost"])
        .stderr(Stdio::null())
        .status();
    let _ = master.wait(); // reap
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--agent") {
        agent_main();
        return;
    }
    let runs: usize = std::env::var("MUX_SPIKE_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let only = std::env::var("MUX_SPIKE_ONLY").unwrap_or_default();
    let dir = std::env::temp_dir().join(format!("mux-spike-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    if only.is_empty() || only == "echo" {
        for run in 0..runs {
            println!("--- run {}", run + 1);
            for kib in [64u32, 256, 1024] {
                print_row(&run_mux(kib * 1024));
            }
            print_row(&run_controlmaster(&dir));
        }
    }
    if only.is_empty() || only == "unary" {
        for _ in 0..runs {
            run_unary(256 * 1024);
        }
        run_unary_controlmaster(&dir);
    }
    let _ = std::fs::remove_dir_all(&dir); // best-effort
}
