//! Generation-owned supervisor for file-preview jobs, plus the bounded
//! subprocess runner the document renderers use (THE-363).
//!
//! * At most ONE job runs and ONE (the latest) waits. A new submission replaces
//!   the pending job (never started: free cancellation) and flips the active
//!   job's cancel flag, so rapid cursor movement costs one renderer at a time.
//! * Jobs run on one on-demand `std::thread` worker that exits when idle (0%
//!   idle, and the tokio blocking pool is never occupied by a hung renderer).
//! * A job delivers through [`JobCtx::deliver`], which checks the generation
//!   under the same lock `submit` takes, so a superseded job can never send.
//! * A job that panics (or cannot get a worker thread) runs its fallback, which
//!   delivers an error result for that generation, so a preview never sticks at
//!   "loading".
//! * Memory: rasters are capped (`rasterize::MAX_DIM`) and only the current
//!   generation is ever delivered, so queued + completed bytes are bounded by
//!   one active + one pending job plus the one result the loop has yet to drain.

use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use thegn_proc::{End, Limits, Stream};

/// Wall-clock budget for one external renderer. On expiry the whole process
/// group is SIGKILLed immediately (there is no grace period) and reaped.
pub(crate) const RENDERER_DEADLINE: Duration = Duration::from_secs(15);
/// Max stdout bytes kept from a renderer (a 96 dpi page PNG is far smaller).
pub(crate) const RENDERER_MAX_OUTPUT: usize = 32 * 1024 * 1024;
const READER_GRACE: Duration = Duration::from_millis(500);

/// Exact observable counters (test-only: nothing in production reads them).
#[cfg(test)]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PreviewJobStats {
    pub submitted: u64,
    /// Pending jobs replaced before they ever started.
    pub superseded_queued: u64,
    /// Active jobs whose cancel flag was raised.
    pub cancelled_active: u64,
    pub started: u64,
    pub delivered: u64,
    /// Deliveries refused because the generation moved on.
    pub stale_dropped: u64,
}

/// Bump a test-only counter; compiles to nothing outside `test`.
macro_rules! bump {
    ($st:expr, $field:ident) => {
        #[cfg(test)]
        {
            $st.stats.$field += 1;
        }
    };
}

type Work = Box<dyn FnOnce(&JobCtx) + Send>;
/// Runs instead of the result a job failed to produce (panic / no worker).
type Fallback = Box<dyn FnOnce(&JobCtx) + Send>;

struct Pending {
    generation: u64,
    work: Work,
    fallback: Option<Fallback>,
}

#[derive(Default)]
struct State {
    generation: u64,
    pending: Option<Pending>,
    active: Option<Arc<AtomicBool>>,
    worker_running: bool,
    #[cfg(test)]
    stats: PreviewJobStats,
}

/// One supervisor = one preview slot.
#[derive(Default)]
pub struct PreviewSupervisor {
    state: Arc<Mutex<State>>,
}

/// Handed to a running job.
pub struct JobCtx {
    generation: u64,
    cancel: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
}

impl JobCtx {
    pub fn cancelled(&self) -> &AtomicBool {
        &self.cancel
    }

    /// Run `send` only if this job is still the newest generation. The check
    /// and the send are atomic with respect to `submit`/`cancel_all`.
    pub fn deliver(&self, send: impl FnOnce() -> bool) -> bool {
        #[allow(unused_mut)] // only the test-only counters mutate it
        let mut st = lock(&self.state);
        if st.generation != self.generation {
            bump!(st, stale_dropped);
            return false;
        }
        let sent = send();
        if sent {
            bump!(st, delivered);
        }
        sent
    }
}

fn lock(state: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|p| p.into_inner())
}

/// Run a fallback, containing a panic in it.
fn run_fallback(fallback: Option<Fallback>, ctx: &JobCtx) {
    if let Some(fb) = fallback
        && thegn_core::log_trace::contain_panic(std::panic::AssertUnwindSafe(|| fb(ctx))).is_err()
    {
        tracing::warn!(target: "thegn::preview", "preview fallback panicked");
    }
}

impl PreviewSupervisor {
    #[cfg(test)]
    pub fn submit(&self, work: impl FnOnce(&JobCtx) + Send + 'static) {
        self.submit_inner(Box::new(work), None);
    }

    /// `submit` plus a `fallback` that runs (and should deliver
    /// an error for this generation) if `work` panics or no worker thread could
    /// be started.
    pub fn submit_guarded(
        &self,
        work: impl FnOnce(&JobCtx) + Send + 'static,
        fallback: impl FnOnce(&JobCtx) + Send + 'static,
    ) {
        self.submit_inner(Box::new(work), Some(Box::new(fallback)));
    }

    fn submit_inner(&self, work: Work, fallback: Option<Fallback>) {
        let spawn = {
            let mut st = lock(&self.state);
            st.generation = st.generation.wrapping_add(1);
            bump!(st, submitted);
            if st.pending.take().is_some() {
                bump!(st, superseded_queued);
            }
            if let Some(active) = st.active.as_ref() {
                active.store(true, Ordering::Release);
                bump!(st, cancelled_active);
            }
            let generation = st.generation;
            st.pending = Some(Pending {
                generation,
                work,
                fallback,
            });
            !std::mem::replace(&mut st.worker_running, true)
        };
        if spawn {
            let state = Arc::clone(&self.state);
            let spawned = thegn_core::thread_name::try_spawn_named("thegn-preview", move || {
                crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
                worker(&state);
            });
            if let Err(e) = spawned {
                tracing::warn!(target: "thegn::preview", error = %e, "preview worker spawn failed");
                let pending = {
                    let mut st = lock(&self.state);
                    st.worker_running = false;
                    st.pending.take()
                };
                if let Some(p) = pending {
                    let ctx = JobCtx {
                        generation: p.generation,
                        cancel: Arc::new(AtomicBool::new(false)),
                        state: Arc::clone(&self.state),
                    };
                    run_fallback(p.fallback, &ctx);
                }
            }
        }
    }

    /// Drop pending work and cancel the active job (preview closed/replaced).
    pub fn cancel_all(&self) {
        #[allow(unused_mut)] // only the test-only counters mutate it
        let mut st = lock(&self.state);
        st.generation = st.generation.wrapping_add(1);
        st.pending = None;
        if let Some(active) = st.active.as_ref() {
            active.store(true, Ordering::Release);
            bump!(st, cancelled_active);
        }
    }

    /// Cancel everything and wait up to `wait` for the worker to finish, so a
    /// renderer's process group is killed and reaped before thegn exits.
    pub fn shutdown(&self, wait: Duration) {
        self.cancel_all();
        let until = Instant::now() + wait;
        while lock(&self.state).worker_running && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[cfg(test)]
    pub fn stats(&self) -> PreviewJobStats {
        lock(&self.state).stats.clone()
    }

    /// Jobs queued or running right now (never more than 2).
    #[cfg(test)]
    pub fn in_flight(&self) -> usize {
        let st = lock(&self.state);
        usize::from(st.pending.is_some()) + usize::from(st.active.is_some())
    }
}

fn worker(state: &Arc<Mutex<State>>) {
    loop {
        let (pending, cancel) = {
            let mut st = lock(state);
            let Some(pending) = st.pending.take() else {
                st.worker_running = false;
                return;
            };
            let cancel = Arc::new(AtomicBool::new(false));
            st.active = Some(Arc::clone(&cancel));
            bump!(st, started);
            (pending, cancel)
        };
        let ctx = JobCtx {
            generation: pending.generation,
            cancel,
            state: Arc::clone(state),
        };
        // A panicking job must not wedge the slot, nor leave its preview stuck
        // at "loading": deliver the fallback's error for this generation.
        let Pending { work, fallback, .. } = pending;
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&ctx))).is_err() {
            tracing::warn!(target: "thegn::preview", "preview job panicked");
            run_fallback(fallback, &ctx);
        }
        lock(state).active = None;
    }
}

fn global_slot() -> &'static OnceLock<PreviewSupervisor> {
    static G: OnceLock<PreviewSupervisor> = OnceLock::new();
    &G
}

/// The process-wide preview slot.
pub fn global() -> &'static PreviewSupervisor {
    global_slot().get_or_init(PreviewSupervisor::default)
}

/// Loop shutdown: cancel the global slot and wait briefly for its renderer
/// tree to be killed and reaped. A no-op when no preview ever ran.
pub fn shutdown_global(wait: Duration) {
    if let Some(sup) = global_slot().get() {
        sup.shutdown(wait);
    }
}

#[derive(Debug)]
pub enum CaptureError {
    Spawn(std::io::Error),
    Cancelled,
    Timeout,
    Failed,
    /// Stdout reached the byte cap; carries the truncated output. The renderer
    /// was killed, so the data is incomplete (usable for text, not for a PNG).
    Capped(Vec<u8>),
}

/// Run `cmd` in its own process group, capture at most `max_out` stdout bytes,
/// and bound it by `deadline` and `cancel`. On every exit path the whole group
/// is killed and the leader reaped; the stdout reader is waited for only a
/// bounded grace (a descendant that escaped the group cannot hang the worker).
pub fn bounded_capture(
    cmd: &mut Command,
    cancel: &AtomicBool,
    deadline: Duration,
    max_out: usize,
) -> Result<Vec<u8>, CaptureError> {
    capture(cmd, cancel, deadline, Some(max_out))
}

/// Like [`bounded_capture`] for a renderer whose output goes to a file: stdout
/// is `/dev/null` and there is no reader, so a descendant (a browser) can never
/// hold a pipe open.
pub fn bounded_run(
    cmd: &mut Command,
    cancel: &AtomicBool,
    deadline: Duration,
) -> Result<(), CaptureError> {
    capture(cmd, cancel, deadline, None).map(|_| ())
}

fn capture(
    cmd: &mut Command,
    cancel: &AtomicBool,
    deadline: Duration,
    max_out: Option<usize>,
) -> Result<Vec<u8>, CaptureError> {
    // `thegn_proc` owns stdin (null), the pipes, the process group, the
    // deadline/cancel polling, the group kill and the reap; this only adds the
    // parent-death signal. The run happens inline on the calling (preview
    // worker) thread, which the Linux PDEATHSIG is keyed to.
    crate::platform::set_die_with_parent(cmd);
    let limits = Limits {
        stdout: max_out.map_or(Stream::Null, |cap| Stream::HeadOrFail { cap }),
        stderr: Stream::Null,
        // The group is killed as soon as the leader exits.
        quiesce_after_leader: Some(Duration::ZERO),
        // SIGKILL straight away: there is no grace period.
        term_grace: Duration::ZERO,
        // A descendant that escaped the group cannot hang the worker.
        reader_grace: READER_GRACE,
        ..Limits::silent(deadline)
    };
    map_run(thegn_proc::run(cmd, &limits, cancel), max_out.is_some())
}

/// Map a finished [`thegn_proc::Run`] onto the renderer outcome. `piped` says
/// whether stdout was captured (it only documents intent: a `Null` stream
/// yields empty bytes either way).
fn map_run(run: thegn_proc::Run, piped: bool) -> Result<Vec<u8>, CaptureError> {
    debug_assert!(piped || run.stdout.bytes.is_empty());
    let success = run.success();
    let thegn_proc::Run { end, stdout, .. } = run;
    match end {
        End::Spawn(e) => Err(CaptureError::Spawn(e)),
        End::Cancelled => Err(CaptureError::Cancelled),
        End::TimedOut => Err(CaptureError::Timeout),
        End::OutputLimit(_) => Err(CaptureError::Capped(stdout.bytes)),
        End::Supervise(_) => Err(CaptureError::Failed),
        // The renderer exited on its own right at the cap: still truncated.
        End::LeaderExited if stdout.truncated => Err(CaptureError::Capped(stdout.bytes)),
        End::LeaderExited if success => Ok(stdout.bytes),
        // Non-zero exit, or the leader was not reaped.
        End::LeaderExited => Err(CaptureError::Failed),
    }
}

/// Run `bounded_capture` with the standard budgets.
pub fn run_renderer(cmd: &mut Command, cancel: &AtomicBool) -> Result<Vec<u8>, CaptureError> {
    bounded_capture(cmd, cancel, RENDERER_DEADLINE, RENDERER_MAX_OUTPUT)
}

/// Spawn-and-wait for a renderer that writes a file instead of stdout.
pub fn run_renderer_quiet(cmd: &mut Command, cancel: &AtomicBool) -> Result<(), CaptureError> {
    bounded_run(cmd, cancel, RENDERER_DEADLINE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        c
    }

    #[test]
    fn rapid_submissions_run_at_most_active_plus_latest() {
        let sup = PreviewSupervisor::default();
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<u32>();
        let ran = Arc::new(Mutex::new(Vec::<u32>::new()));
        // Job 0 blocks until released, so everything after it queues.
        {
            let ran = Arc::clone(&ran);
            let st = started_tx.clone();
            sup.submit(move |_| {
                st.send(0).unwrap();
                gate_rx.recv().unwrap();
                ran.lock().unwrap().push(0);
            });
        }
        assert_eq!(started_rx.recv().unwrap(), 0);
        for i in 1..=2000u32 {
            let ran = Arc::clone(&ran);
            sup.submit(move |_| ran.lock().unwrap().push(i));
            assert!(sup.in_flight() <= 2);
        }
        gate_tx.send(()).unwrap();
        let t = Instant::now();
        while sup.in_flight() > 0 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let ran = ran.lock().unwrap().clone();
        assert_eq!(ran, vec![0, 2000], "only the active and the latest ran");
        let s = sup.stats();
        assert_eq!(s.submitted, 2001);
        assert_eq!(s.superseded_queued, 1999);
        assert_eq!(s.started, 2);
    }

    #[test]
    fn superseded_job_is_cancelled_and_cannot_deliver() {
        let sup = PreviewSupervisor::default();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (res_tx, res_rx) = mpsc::channel::<&'static str>();
        let r1 = res_tx.clone();
        sup.submit(move |ctx| {
            started_tx.send(()).unwrap();
            while !ctx.cancelled().load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(2));
            }
            // Cancelled, but even a late send must be refused.
            ctx.deliver(|| r1.send("stale").is_ok());
        });
        started_rx.recv().unwrap();
        sup.submit(move |ctx| {
            ctx.deliver(|| res_tx.send("fresh").is_ok());
        });
        assert_eq!(
            res_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "fresh"
        );
        assert!(res_rx.recv_timeout(Duration::from_millis(200)).is_err());
        assert_eq!(sup.stats().stale_dropped, 1);
        assert_eq!(sup.stats().cancelled_active, 1);
    }

    #[test]
    fn cancel_all_drops_pending_and_blocks_delivery() {
        let sup = PreviewSupervisor::default();
        let (res_tx, res_rx) = mpsc::channel::<u8>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        sup.submit(move |ctx| {
            started_tx.send(()).unwrap();
            while !ctx.cancelled().load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(2));
            }
            ctx.deliver(|| res_tx.send(1).is_ok());
        });
        started_rx.recv().unwrap();
        sup.cancel_all();
        assert!(res_rx.recv_timeout(Duration::from_millis(300)).is_err());
        let t = Instant::now();
        while sup.in_flight() > 0 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(sup.in_flight(), 0);
    }

    #[test]
    fn panicking_job_does_not_wedge_the_slot_and_delivers_its_fallback() {
        let sup = PreviewSupervisor::default();
        let (etx, erx) = mpsc::channel::<&'static str>();
        sup.submit_guarded(
            |_| panic!("boom"),
            move |ctx| {
                ctx.deliver(|| etx.send("error").is_ok());
            },
        );
        assert_eq!(erx.recv_timeout(Duration::from_secs(5)).unwrap(), "error");
        let (tx, rx) = mpsc::channel::<()>();
        sup.submit(move |_| tx.send(()).unwrap());
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn shutdown_cancels_and_waits_for_the_worker() {
        let sup = PreviewSupervisor::default();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        sup.submit(move |ctx| {
            started_tx.send(()).unwrap();
            while !ctx.cancelled().load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        started_rx.recv().unwrap();
        sup.shutdown(Duration::from_secs(5));
        assert_eq!(sup.in_flight(), 0);
    }

    fn pid_alive(pid: i32) -> bool {
        std::fs::metadata(format!("/proc/{pid}")).is_ok()
            && std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .map(|s| {
                    !s.rsplit_once(')')
                        .is_some_and(|(_, r)| r.trim_start().starts_with('Z'))
                })
                .unwrap_or(false)
    }

    #[test]
    fn deadline_kills_never_exiting_renderer_and_pipe_holding_descendant() {
        let dir = tempfile::tempdir().unwrap();
        let pidf = dir.path().join("pid");
        let script = format!("sleep 60 & echo $! > {}; wait", pidf.display());
        let t = Instant::now();
        // A 2s deadline leaves ample time for the shell to record the pid on a
        // loaded box; the whole run must still end far below the 60s sleep.
        let r = bounded_capture(
            &mut sh(&script),
            &AtomicBool::new(false),
            Duration::from_secs(2),
            1024,
        );
        assert!(matches!(r, Err(CaptureError::Timeout)));
        assert!(t.elapsed() < Duration::from_secs(5));
        let pid: i32 = std::fs::read_to_string(&pidf)
            .expect("renderer recorded the descendant pid within the deadline")
            .trim()
            .parse()
            .expect("pid file holds a pid");
        std::thread::sleep(Duration::from_millis(100));
        assert!(!pid_alive(pid), "descendant must be killed");
    }

    #[test]
    fn cancellation_kills_the_tree_promptly() {
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            c2.store(true, Ordering::Release);
        });
        let t = Instant::now();
        let r = bounded_capture(
            &mut sh("sleep 60 & wait"),
            &cancel,
            Duration::from_secs(30),
            1024,
        );
        assert!(matches!(r, Err(CaptureError::Cancelled)));
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn captures_stdout_and_caps_oversized_output() {
        let ok = bounded_capture(
            &mut sh("printf hello"),
            &AtomicBool::new(false),
            Duration::from_secs(5),
            1024,
        )
        .unwrap();
        assert_eq!(ok, b"hello");
        let big = bounded_capture(
            &mut sh("head -c 1000000 /dev/zero"),
            &AtomicBool::new(false),
            Duration::from_secs(5),
            4096,
        );
        match big {
            Err(CaptureError::Capped(bytes)) => assert_eq!(bytes.len(), 4096),
            other => panic!("expected the capped outcome, got {other:?}"),
        }
    }

    #[test]
    fn quiet_runner_has_no_stdout_pipe() {
        // The renderer's stdout is /dev/null: output is neither captured nor
        // able to block the run.
        let r = bounded_run(
            &mut sh("head -c 1000000 /dev/zero"),
            &AtomicBool::new(false),
            Duration::from_secs(5),
        );
        assert!(r.is_ok(), "{r:?}");
    }

    #[test]
    fn nonzero_exit_is_failure() {
        let r = bounded_capture(
            &mut sh("exit 3"),
            &AtomicBool::new(false),
            Duration::from_secs(5),
            16,
        );
        assert!(matches!(r, Err(CaptureError::Failed)));
    }

    #[test]
    fn stdout_round_trips() {
        let r = bounded_capture(
            &mut sh("printf hello"),
            &AtomicBool::new(false),
            Duration::from_secs(5),
            1024,
        );
        assert!(matches!(&r, Ok(b) if b == b"hello"), "{r:?}");
    }

    #[test]
    fn output_above_the_cap_is_capped_within_the_cap() {
        let cap = 1024;
        // 3 x the cap: the producer is well past the limit.
        let r = bounded_capture(
            &mut sh("head -c 3072 /dev/zero"),
            &AtomicBool::new(false),
            Duration::from_secs(5),
            cap,
        );
        match r {
            Err(CaptureError::Capped(bytes)) => {
                assert!(bytes.len() <= cap, "{} > {cap}", bytes.len());
                assert!(bytes.iter().all(|b| *b == 0));
            }
            other => panic!("expected the capped outcome, got {other:?}"),
        }
    }

    #[test]
    fn deadline_is_a_timeout_and_returns_promptly() {
        let t = Instant::now();
        let r = bounded_capture(
            &mut sh("sleep 30"),
            &AtomicBool::new(false),
            Duration::from_millis(200),
            1024,
        );
        assert!(matches!(r, Err(CaptureError::Timeout)), "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

    #[test]
    fn cancel_from_another_thread_is_cancelled() {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            flag.store(true, Ordering::Release);
        });
        let t = Instant::now();
        let r = bounded_capture(&mut sh("sleep 30"), &cancel, Duration::from_secs(20), 1024);
        setter.join().unwrap();
        assert!(matches!(r, Err(CaptureError::Cancelled)), "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    }

    #[test]
    fn grandchild_holding_stdout_does_not_hang_the_capture() {
        let deadline = Duration::from_secs(10);
        let t = Instant::now();
        let r = bounded_capture(
            &mut sh("sleep 30 & echo x"),
            &AtomicBool::new(false),
            deadline,
            1024,
        );
        assert!(
            t.elapsed() < deadline + READER_GRACE,
            "took {:?}",
            t.elapsed()
        );
        assert!(matches!(&r, Ok(b) if b == b"x\n"), "{r:?}");
    }

    #[test]
    fn missing_program_is_a_spawn_error() {
        let r = bounded_capture(
            &mut Command::new("thegn-definitely-not-a-real-renderer"),
            &AtomicBool::new(false),
            Duration::from_secs(5),
            16,
        );
        assert!(matches!(r, Err(CaptureError::Spawn(_))), "{r:?}");
    }

    #[test]
    fn bounded_run_without_stdout_succeeds() {
        let r = bounded_run(
            &mut sh("true"),
            &AtomicBool::new(false),
            Duration::from_secs(5),
        );
        assert!(r.is_ok(), "{r:?}");
    }

    /// A real reaped status for `exit code` (portable: no `ExitStatusExt`).
    fn status(code: u8) -> std::process::ExitStatus {
        thegn_proc::run(
            &mut sh(&format!("exit {code}")),
            &Limits::silent(Duration::from_secs(10)),
            &AtomicBool::new(false),
        )
        .exit_status()
        .expect("sh reaped")
    }

    fn hand_run(
        end: End,
        leader: thegn_proc::Leader,
        stdout: thegn_proc::Capture,
    ) -> thegn_proc::Run {
        thegn_proc::Run {
            end,
            group: thegn_proc::GroupState::Terminated,
            leader,
            leader_exited_first: true,
            idle_expired: false,
            stdout,
            stderr: thegn_proc::Capture::default(),
            containment: thegn_proc::Containment::ProcessGroup,
        }
    }

    fn out(bytes: &[u8], truncated: bool) -> thegn_proc::Capture {
        thegn_proc::Capture {
            bytes: bytes.to_vec(),
            total: bytes.len() as u64,
            truncated,
            eof: !truncated,
            read_error: false,
        }
    }

    #[test]
    fn map_run_covers_every_end() {
        use thegn_proc::{Leader, Which};
        let ok = status(0);
        let bad = status(3);

        let r = map_run(
            hand_run(
                End::Spawn(std::io::Error::from(std::io::ErrorKind::NotFound)),
                Leader::NotSpawned,
                thegn_proc::Capture::default(),
            ),
            true,
        );
        assert!(
            matches!(&r, Err(CaptureError::Spawn(e)) if e.kind() == std::io::ErrorKind::NotFound),
            "{r:?}"
        );

        let r = map_run(
            hand_run(End::Cancelled, Leader::Reaped(bad), out(b"", false)),
            true,
        );
        assert!(matches!(r, Err(CaptureError::Cancelled)), "{r:?}");

        let r = map_run(
            hand_run(End::TimedOut, Leader::Reaped(bad), out(b"part", false)),
            true,
        );
        assert!(matches!(r, Err(CaptureError::Timeout)), "{r:?}");

        let r = map_run(
            hand_run(
                End::OutputLimit(Which::Stdout),
                Leader::Reaped(bad),
                out(b"head", true),
            ),
            true,
        );
        assert!(
            matches!(&r, Err(CaptureError::Capped(b)) if b == b"head"),
            "{r:?}"
        );

        let r = map_run(
            hand_run(
                End::Supervise(std::io::Error::other("waitid")),
                Leader::NotSpawned,
                thegn_proc::Capture::default(),
            ),
            true,
        );
        assert!(matches!(r, Err(CaptureError::Failed)), "{r:?}");

        // Exited on its own right at the cap: still truncated, even on success.
        let r = map_run(
            hand_run(End::LeaderExited, Leader::Reaped(ok), out(b"cap", true)),
            true,
        );
        assert!(
            matches!(&r, Err(CaptureError::Capped(b)) if b == b"cap"),
            "{r:?}"
        );

        let r = map_run(
            hand_run(End::LeaderExited, Leader::Reaped(ok), out(b"png", false)),
            true,
        );
        assert!(matches!(&r, Ok(b) if b == b"png"), "{r:?}");

        // Quiet run: no stdout, success.
        let r = map_run(
            hand_run(
                End::LeaderExited,
                Leader::Reaped(ok),
                thegn_proc::Capture::default(),
            ),
            false,
        );
        assert!(matches!(&r, Ok(b) if b.is_empty()), "{r:?}");

        let r = map_run(
            hand_run(End::LeaderExited, Leader::Reaped(bad), out(b"", false)),
            true,
        );
        assert!(matches!(r, Err(CaptureError::Failed)), "{r:?}");

        let r = map_run(
            hand_run(End::LeaderExited, Leader::Detached, out(b"x", false)),
            true,
        );
        assert!(matches!(r, Err(CaptureError::Failed)), "{r:?}");

        let r = map_run(
            hand_run(
                End::LeaderExited,
                Leader::ReapFailed(std::io::Error::other("reap")),
                out(b"x", false),
            ),
            true,
        );
        assert!(matches!(r, Err(CaptureError::Failed)), "{r:?}");
    }
}
