//! The per-session recorder: tees a daemon session's PTY output into an
//! asciicast v2 `.cast` file. File ownership and all encoding/writes live on a
//! named background worker. The actor only makes nonblocking sends into a
//! bounded queue; overload drops output into explicitly marked gaps.
//!
//! Protocol: `Output`, `Resize`, and `Gap` share one FIFO; channel disconnect
//! closes admission. The queue holds at most 64 commands and output is split
//! into 16 KiB chunks (1 MiB per recording), with an additional 8 MiB global
//! permit budget covering queued and in-flight output. There is one Background
//! thread per active recording, at most `MAX_RECORDING_WORKERS`. Timestamps are
//! captured by the actor at observation; UTF-8 carry belongs to the worker.
//! Queue order defines output and resize order. If queue or byte admission is
//! full, output is dropped and a later `m` marker reports the gap; later
//! commands cannot pass that marker.
//! Setup, write/flush, disconnect, and size-cap outcomes remain terminal.
//! `Finished` means the userspace writer flushed, not that data was fsynced.
//!
//! | Event | Owner and result |
//! | --- | --- |
//! | Start | Actor spawns one worker; refused with Busy when `MAX_RECORDING_WORKERS` workers are alive; setup failure is reported asynchronously as truncated. |
//! | Output/resize admitted | Actor timestamps and queues it; worker writes FIFO order. |
//! | Queue/budget full | Actor accumulates a gap; recording stays active and status counts dropped bytes. |
//! | Close | Actor closes admission and hands a pending gap to the worker as its final event. |
//! | Disk full/final-flush failure | Worker completion is truncated; the session remains alive. |
//! | Worker panic | Worker reports a distinct truncated completion; the session remains alive. |
//! | Sink disconnect | Worker completion is truncated; the session remains alive. |
//! | Size cap | Worker stops at the cap and reports `capped`; no later output is claimed. |
//! | Finish deadline | Caller reports timeout; the worker retains file ownership and may complete late. |
//! | Repeated Stop | Stop is idempotent; it returns the same stopping or final status. |
//! | Stop then Start | Start creates a new generation; an old completion is logged and cannot change its status. |
//! | Stopping | Admission is closed; status remains `stopping` through a timeout classification until the worker reports its actual result. |
//! | Late completion | While the actor lives, its real outcome replaces the timeout classification; after actor exit it is only logged. |
//! | Actor exit | The shutdown tail performs its bounded synchronous finish and records the path in the tombstone. |

use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use thegn_core::asciicast::{CastWriter, Header, Utf8Carry};
use thegn_core::config::Config;

const QUEUE_COMMANDS: usize = 64;
const MAX_CHUNK_BYTES: usize = 16 * 1024;
pub(super) const FINISH_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const LATE_TIMEOUT_REASON: &str =
    "recording finalization timed out; writer may still be flushing";
pub(super) const GLOBAL_INFLIGHT_BYTES: usize = 8 * 1024 * 1024;
const MAX_RECORDING_WORKERS: usize = 16;
const RECORDING_THREAD_NAME: &str = "thegn-record";

static RECORDING_INFLIGHT: OnceLock<Arc<AtomicUsize>> = OnceLock::new();
static RECORDING_WORKERS: OnceLock<Arc<AtomicUsize>> = OnceLock::new();
static NEXT_RECORDING_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_generation() -> u64 {
    NEXT_RECORDING_GENERATION.fetch_add(1, Ordering::Relaxed)
}

type LateCompletion = Arc<Mutex<Option<tokio::sync::mpsc::WeakUnboundedSender<Finished>>>>;

fn global_inflight() -> Arc<AtomicUsize> {
    Arc::clone(RECORDING_INFLIGHT.get_or_init(|| Arc::new(AtomicUsize::new(0))))
}

fn global_workers() -> Arc<AtomicUsize> {
    Arc::clone(RECORDING_WORKERS.get_or_init(|| Arc::new(AtomicUsize::new(0))))
}

struct WorkerSlot {
    active: Arc<AtomicUsize>,
}

impl WorkerSlot {
    fn try_acquire(active: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        match active.try_update(Ordering::AcqRel, Ordering::Acquire, |workers| {
            workers.checked_add(1).filter(|next| *next <= limit)
        }) {
            Ok(_) => Some(Self {
                active: Arc::clone(active),
            }),
            Err(_) => None,
        }
    }
}

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug)]
pub(crate) enum StartError {
    Busy { active: usize, limit: usize },
    Io(io::Error),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy { active, limit } => write!(
                f,
                "{active} recordings are already running (limit {limit}); stop one first"
            ),
            Self::Io(error) => std::fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for StartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Busy { .. } => None,
            Self::Io(error) => Some(error),
        }
    }
}

pub(super) fn start_error_to_control(error: StartError) -> thegn_svc::control::ControlError {
    match error {
        StartError::Busy { active, limit } => {
            let error = StartError::Busy { active, limit };
            thegn_svc::control::ControlError::ResourceExhausted(error.to_string())
        }
        StartError::Io(error) => thegn_svc::control::ControlError::Internal(error.into()),
    }
}

struct BytePermit {
    budget: Arc<AtomicUsize>,
    bytes: usize,
}

impl BytePermit {
    fn reserve(budget: &Arc<AtomicUsize>, bytes: usize, limit: usize) -> Option<Self> {
        match budget.try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
            used.checked_add(bytes).filter(|next| *next <= limit)
        }) {
            Ok(_) => Some(Self {
                budget: Arc::clone(budget),
                bytes,
            }),
            Err(_) => None,
        }
    }
}

impl Drop for BytePermit {
    fn drop(&mut self) {
        self.budget.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

enum Command {
    Output {
        at: f64,
        bytes: Vec<u8>,
        _permit: BytePermit,
    },
    Resize {
        at: f64,
        cols: u16,
        rows: u16,
    },
    Gap(PendingGap),
}

#[derive(Clone, Copy)]
enum GapReason {
    QueueFull,
    BufferBudget,
}

struct PendingGap {
    first_at: f64,
    last_at: f64,
    bytes: u64,
    chunks: u64,
    reason: GapReason,
    resize: Option<(u16, u16)>,
}

impl PendingGap {
    fn output(at: f64, bytes: usize, reason: GapReason) -> Self {
        Self {
            first_at: at,
            last_at: at,
            bytes: bytes as u64,
            chunks: 1,
            reason,
            resize: None,
        }
    }

    fn add_output(&mut self, at: f64, bytes: usize, reason: GapReason) {
        self.last_at = at;
        self.bytes = self.bytes.saturating_add(bytes as u64);
        self.chunks = self.chunks.saturating_add(1);
        if matches!(reason, GapReason::BufferBudget) {
            self.reason = reason;
        }
    }
}

fn gap_label(gap: &PendingGap) -> String {
    let reason = match gap.reason {
        GapReason::QueueFull => "queue full",
        GapReason::BufferBudget => "buffer budget",
    };
    format!(
        "thegn: output gap, {} bytes in {} chunks dropped ({reason})",
        gap.bytes, gap.chunks
    )
}

struct WorkerState {
    done: AtomicBool,
    capped: AtomicBool,
    bytes_written: AtomicU64,
    dropped_bytes: AtomicU64,
    failure: Mutex<Option<String>>,
    final_gap: Mutex<Option<PendingGap>>,
    completion_wake: Arc<tokio::sync::Notify>,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            done: AtomicBool::new(false),
            capped: AtomicBool::new(false),
            bytes_written: AtomicU64::new(0),
            dropped_bytes: AtomicU64::new(0),
            failure: Mutex::new(None),
            final_gap: Mutex::new(None),
            completion_wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    fn fail(&self, reason: String) {
        if let Ok(mut failure) = self.failure.lock()
            && failure.is_none()
        {
            *failure = Some(reason);
        }
        self.done.store(true, Ordering::Release);
    }

    fn done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    fn capped(&self) -> bool {
        self.capped.load(Ordering::Acquire)
    }
}

pub(crate) struct Recorder {
    tx: Option<mpsc::SyncSender<Command>>,
    worker: Option<JoinHandle<()>>,
    result: mpsc::Receiver<Finished>,
    state: Arc<WorkerState>,
    inflight: Arc<AtomicUsize>,
    inflight_limit: usize,
    path: PathBuf,
    start: Instant,
    pending_gap: Option<PendingGap>,
    generation: u64,
    late: LateCompletion,
}

/// What [`Recorder::finish`] leaves behind: where the recording was written,
/// and whether finalizing it actually succeeded.
pub(crate) struct Finished {
    /// The `.cast` file's path (written whether or not final flush worked).
    pub(crate) path: PathBuf,
    /// Whether the configured recording size cap was reached.
    pub(crate) capped: bool,
    /// `Some(reason)` when recording was incomplete or finalization failed.
    pub(crate) truncated: Option<String>,
    /// Raw PTY bytes omitted under overload, including UTF-8 carry discarded at gaps.
    pub(crate) dropped_bytes: u64,
    pub(crate) generation: u64,
    pub(crate) late: bool,
}

impl Recorder {
    /// Start a background writer. File creation and header output happen on
    /// that worker, so even startup filesystem latency cannot stall the actor.
    pub(crate) fn start(
        session_id: &str,
        cols: u16,
        rows: u16,
        cfg: &Config,
    ) -> Result<Self, StartError> {
        Self::start_with_slots(
            session_id,
            cols,
            rows,
            cfg,
            &global_workers(),
            MAX_RECORDING_WORKERS,
        )
    }

    fn start_with_slots(
        session_id: &str,
        cols: u16,
        rows: u16,
        cfg: &Config,
        active: &Arc<AtomicUsize>,
        limit: usize,
    ) -> Result<Self, StartError> {
        let worker_slot =
            WorkerSlot::try_acquire(active, limit).ok_or_else(|| StartError::Busy {
                active: active.load(Ordering::Acquire),
                limit,
            })?;
        let dir = cfg.recording.resolved_dir();
        let stamp = now_ms();
        let safe: String = session_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let path = dir.join(format!("{safe}_{stamp}.cast"));
        let max_bytes = cfg.recording.max_bytes;
        let (tx, rx) = mpsc::sync_channel(QUEUE_COMMANDS);
        let (result_tx, result) = mpsc::channel();
        let generation = next_generation();
        let late = Arc::new(Mutex::new(None));
        let state = Arc::new(WorkerState::new());
        let inflight = global_inflight();
        let worker_state = Arc::clone(&state);
        let worker_late = Arc::clone(&late);
        let worker_path = path.clone();
        let worker = thegn_core::thread_name::try_spawn_named(RECORDING_THREAD_NAME, move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
            let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_worker(
                    rx,
                    WorkerStart {
                        path: &worker_path,
                        cols,
                        rows,
                        max_bytes,
                        stamp,
                        generation,
                    },
                    worker_state.as_ref(),
                )
            }))
            .unwrap_or_else(|_| {
                worker_panic_finished(&worker_path, generation, worker_state.as_ref())
            });
            dispatch_finished(finished, &result_tx, &worker_late);
            worker_state.completion_wake.notify_one();
            drop(worker_slot);
        })
        .map_err(StartError::Io)?;
        Ok(Self {
            tx: Some(tx),
            worker: Some(worker),
            result,
            state,
            inflight,
            inflight_limit: GLOBAL_INFLIGHT_BYTES,
            path,
            start: Instant::now(),
            pending_gap: None,
            generation,
            late,
        })
    }

    /// Enqueue a raw PTY chunk without waiting for the disk.
    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        if self.done() {
            return;
        }
        let at = self.elapsed();
        let mut chunks = bytes.chunks(MAX_CHUNK_BYTES);
        let Some(first) = chunks.next() else { return };
        let Some(first_permit) =
            BytePermit::reserve(&self.inflight, first.len(), self.inflight_limit)
        else {
            self.add_gap(at, first.len(), GapReason::BufferBudget);
            for rest in chunks {
                self.add_gap(at, rest.len(), GapReason::BufferBudget);
            }
            return;
        };
        if !self.admit_pending_gap() {
            drop(first_permit);
            self.add_gap(at, first.len(), GapReason::QueueFull);
            for rest in chunks {
                self.add_gap(at, rest.len(), GapReason::QueueFull);
            }
            return;
        }
        if self.done() {
            return;
        }
        if let Err(command) = self.try_enqueue(Command::Output {
            at,
            bytes: first.to_vec(),
            _permit: first_permit,
        }) {
            if self.done() {
                return;
            }
            let Command::Output { bytes, .. } = command else {
                unreachable!()
            };
            self.add_gap(at, bytes.len(), GapReason::QueueFull);
            for rest in chunks {
                self.add_gap(at, rest.len(), GapReason::QueueFull);
            }
            return;
        }
        while let Some(chunk) = chunks.next() {
            if self.done() {
                break;
            }
            let Some(permit) =
                BytePermit::reserve(&self.inflight, chunk.len(), self.inflight_limit)
            else {
                self.add_gap(at, chunk.len(), GapReason::BufferBudget);
                for rest in chunks {
                    self.add_gap(at, rest.len(), GapReason::BufferBudget);
                }
                break;
            };
            if let Err(command) = self.try_enqueue(Command::Output {
                at,
                bytes: chunk.to_vec(),
                _permit: permit,
            }) {
                if self.done() {
                    break;
                }
                let Command::Output { bytes, .. } = command else {
                    unreachable!()
                };
                self.add_gap(at, bytes.len(), GapReason::QueueFull);
                for rest in chunks {
                    self.add_gap(at, rest.len(), GapReason::QueueFull);
                }
                break;
            }
        }
    }

    /// Record a geometry change in the same ordered queue as output.
    pub(crate) fn resize(&mut self, cols: u16, rows: u16) {
        if self.done() {
            return;
        }
        let at = self.elapsed();
        if !self.admit_pending_gap() {
            self.add_resize_gap(at, cols, rows);
            return;
        }
        if let Err(Command::Resize { .. }) = self.try_enqueue(Command::Resize { at, cols, rows }) {
            self.add_resize_gap(at, cols, rows);
        }
    }

    fn try_enqueue(&mut self, command: Command) -> Result<(), Command> {
        let Some(tx) = self.tx.as_ref() else {
            return Err(command);
        };
        match tx.try_send(command) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(command)) => Err(command),
            Err(mpsc::TrySendError::Disconnected(command)) => {
                self.state
                    .fail("recording truncated: writer stopped unexpectedly".to_string());
                Err(command)
            }
        }
    }

    fn admit_pending_gap(&mut self) -> bool {
        let Some(gap) = self.pending_gap.take() else {
            return true;
        };
        let gap_bytes = gap.bytes;
        match self.try_enqueue(Command::Gap(gap)) {
            Ok(()) => {
                // Count admitted loss immediately so status includes queued gaps.
                // The worker later adds only UTF-8 carry bytes discarded at the gap.
                self.state
                    .dropped_bytes
                    .fetch_add(gap_bytes, Ordering::AcqRel);
                true
            }
            Err(Command::Gap(gap)) => {
                self.pending_gap = Some(gap);
                false
            }
            Err(_) => false,
        }
    }

    fn add_gap(&mut self, at: f64, bytes: usize, reason: GapReason) {
        if let Some(gap) = self.pending_gap.as_mut() {
            gap.add_output(at, bytes, reason);
        } else {
            self.pending_gap = Some(PendingGap::output(at, bytes, reason));
        }
    }

    fn add_resize_gap(&mut self, at: f64, cols: u16, rows: u16) {
        if let Some(gap) = self.pending_gap.as_mut() {
            gap.last_at = at;
            gap.resize = Some((cols, rows));
        } else {
            let mut gap = PendingGap::output(at, 0, GapReason::QueueFull);
            gap.chunks = 0;
            gap.resize = Some((cols, rows));
            self.pending_gap = Some(gap);
        }
    }

    pub(crate) fn dropped_bytes(&self) -> u64 {
        self.state
            .dropped_bytes
            .load(Ordering::Acquire)
            .saturating_add(self.pending_gap.as_ref().map_or(0, |gap| gap.bytes))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn bytes_written(&self) -> u64 {
        self.state.bytes_written.load(Ordering::Acquire)
    }

    pub(crate) fn done(&self) -> bool {
        self.state.done()
    }

    pub(crate) fn completion_wake(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.state.completion_wake)
    }

    pub(crate) fn capped(&self) -> bool {
        self.state.capped()
    }

    pub(crate) fn failure(&self) -> Option<String> {
        self.state
            .failure
            .lock()
            .ok()
            .and_then(|failure| failure.clone())
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Close admission and wait at most two seconds for queued writes and flush.
    /// On timeout, the still-running worker retains file ownership; status says
    /// truncated even though the detached worker may finish flushing later.
    pub(crate) fn finish(self) -> Finished {
        self.finish_with_timeout(FINISH_TIMEOUT)
    }

    fn finish_with_timeout(mut self, timeout: Duration) -> Finished {
        self.close_admission();
        self.wait_finished(timeout)
    }

    fn close_admission(&mut self) {
        if let Some(gap) = self.pending_gap.take()
            && let Ok(mut final_gap) = self.state.final_gap.lock()
        {
            self.state
                .dropped_bytes
                .fetch_add(gap.bytes, Ordering::AcqRel);
            *final_gap = Some(gap);
        }
        drop(self.tx.take()); // disconnect after all accepted commands, preserving order
    }

    fn wait_finished(mut self, timeout: Duration) -> Finished {
        let outcome = self.result.recv_timeout(timeout);
        match outcome {
            Ok(finished) => self.settle(finished),
            Err(error) => {
                drop(self.worker.take()); // worker keeps its file and finishes independently
                let reason = if matches!(error, mpsc::RecvTimeoutError::Timeout) {
                    "recording finish deadline elapsed; writer may still be flushing"
                } else {
                    "recording writer stopped without a completion result"
                };
                Finished {
                    path: self.path.clone(),
                    capped: self.state.capped(),
                    truncated: Some(reason.to_string()),
                    dropped_bytes: self.state.dropped_bytes.load(Ordering::Acquire),
                    generation: self.generation,
                    late: false,
                }
            }
        }
    }

    fn settle(&mut self, mut finished: Finished) -> Finished {
        if self
            .worker
            .take()
            .is_some_and(|worker| worker.join().is_err())
            && finished.truncated.is_none()
        {
            finished.truncated = Some("recording writer panicked".to_string());
        }
        finished.dropped_bytes = finished
            .dropped_bytes
            .max(self.state.dropped_bytes.load(Ordering::Acquire));
        finished
    }

    /// Close admission immediately and perform the bounded wait away from the
    /// session actor. The actor receives completion through its own mailbox.
    pub(crate) fn finish_background(self, completed: tokio::sync::mpsc::UnboundedSender<Finished>) {
        self.finish_background_with_timeout(completed, FINISH_TIMEOUT);
    }

    fn finish_background_with_timeout(
        mut self,
        completed: tokio::sync::mpsc::UnboundedSender<Finished>,
        timeout: Duration,
    ) {
        self.close_admission();
        drop(tokio::task::spawn_blocking(move || {
            self.wait_finished_background(completed, timeout);
        }));
    }

    fn wait_finished_background(
        mut self,
        completed: tokio::sync::mpsc::UnboundedSender<Finished>,
        timeout: Duration,
    ) {
        match self.result.recv_timeout(timeout) {
            Ok(finished) => {
                send_completion(&completed, self.settle(finished));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut late = match self.late.lock() {
                    Ok(slot) => slot,
                    Err(error) => {
                        tracing::debug!(target: "thegn::daemon", "recording late-completion slot poisoned: {error}");
                        send_completion(&completed, self.worker_stopped_finished());
                        return;
                    }
                };
                let finished = match self.result.try_recv() {
                    Ok(finished) => Some(finished),
                    Err(mpsc::TryRecvError::Empty) => {
                        // Publish timeout first while holding the slot lock. The
                        // worker cannot select the late route until this send.
                        send_completion(&completed, self.timeout_finished());
                        *late = Some(completed.downgrade());
                        None
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        send_completion(&completed, self.worker_stopped_finished());
                        None
                    }
                };
                drop(late);
                if let Some(finished) = finished {
                    send_completion(&completed, self.settle(finished));
                }
                drop(self.worker.take());
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                send_completion(&completed, self.worker_stopped_finished());
            }
        }
    }

    fn timeout_finished(&self) -> Finished {
        Finished {
            path: self.path.clone(),
            capped: self.state.capped(),
            truncated: Some(LATE_TIMEOUT_REASON.to_string()),
            dropped_bytes: self.state.dropped_bytes.load(Ordering::Acquire),
            generation: self.generation,
            late: false,
        }
    }

    fn worker_stopped_finished(&self) -> Finished {
        Finished {
            path: self.path.clone(),
            capped: self.state.capped(),
            truncated: Some("recording writer stopped without a completion result".to_string()),
            dropped_bytes: self.state.dropped_bytes.load(Ordering::Acquire),
            generation: self.generation,
            late: false,
        }
    }

    fn elapsed(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }
}

struct WorkerStart<'a> {
    path: &'a Path,
    cols: u16,
    rows: u16,
    max_bytes: u64,
    stamp: i64,
    generation: u64,
}

fn dispatch_finished(
    mut finished: Finished,
    result_tx: &mpsc::Sender<Finished>,
    late: &LateCompletion,
) {
    let slot = match late.lock() {
        Ok(slot) => slot,
        Err(error) => {
            tracing::debug!(target: "thegn::daemon", "recording late-completion slot poisoned: {error}");
            if let Err(error) = result_tx.send(finished) {
                tracing::debug!(target: "thegn::daemon", "recording completion receiver dropped: {error}");
            }
            return;
        }
    };
    if let Some(completed) = slot.as_ref() {
        finished.late = true;
        if let Some(completed) = completed.upgrade() {
            if let Err(error) = completed.send(finished) {
                tracing::debug!(target: "thegn::daemon", "recording late-completion receiver dropped: {error}");
            }
        } else {
            tracing::debug!(
                target: "thegn::daemon",
                generation = finished.generation,
                path = %finished.path.display(),
                truncated = ?finished.truncated,
                "recording actor is gone; late completion is logged only"
            );
        }
    } else if let Err(error) = result_tx.send(finished) {
        tracing::debug!(target: "thegn::daemon", "recording completion receiver dropped: {error}");
    }
}

fn send_completion(completed: &tokio::sync::mpsc::UnboundedSender<Finished>, finished: Finished) {
    if let Err(error) = completed.send(finished) {
        tracing::debug!(target: "thegn::daemon", "recording completion receiver dropped: {error}");
    }
}

fn worker_panic_finished(path: &Path, generation: u64, state: &WorkerState) -> Finished {
    Finished {
        path: path.to_path_buf(),
        capped: state.capped(),
        truncated: Some("recording writer panicked".to_string()),
        dropped_bytes: state.dropped_bytes.load(Ordering::Acquire),
        generation,
        late: false,
    }
}

fn run_worker(
    rx: mpsc::Receiver<Command>,
    start: WorkerStart<'_>,
    state: &WorkerState,
) -> Finished {
    let initialized = open_cast_writer(start.path, start.cols, start.rows, start.stamp);
    let writer = match initialized {
        Ok(writer) => writer,
        Err(error) => {
            state.fail(format!("recording start failed: {error}"));
            return Finished {
                path: start.path.to_path_buf(),
                capped: false,
                truncated: Some(format!("recording start failed: {error}")),
                dropped_bytes: state.dropped_bytes.load(Ordering::Acquire),
                generation: start.generation,
                late: false,
            };
        }
    };
    run_writer(
        rx,
        start.path,
        start.max_bytes,
        state,
        writer,
        start.generation,
    )
}

fn open_cast_writer(
    path: &Path,
    cols: u16,
    rows: u16,
    stamp: i64,
) -> io::Result<CastWriter<BufWriter<std::fs::File>>> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "recording path has no file name",
            )
        })?;
    // Establish owner-only permissions on the directory before any terminal
    // content is published, then create the cast exclusively through the
    // retained directory handle so a replaced path cannot redirect the write.
    thegn_core::fsperm::ensure_private_dir(dir)?;
    let directory = thegn_core::fsperm::open_private_dir(dir)?;
    let file = directory.create_owner_only_exclusive(name)?;
    let mut header = Header::new(cols, rows);
    header.timestamp = Some(stamp / 1000);
    header.term = Some("thegn".to_string());
    CastWriter::new(BufWriter::new(file), &header)
}

#[cfg(test)]
fn start_with_writer<W: Write + Send + 'static>(writer: CastWriter<W>) -> Recorder {
    start_with_writer_budget(
        writer,
        Arc::new(AtomicUsize::new(0)),
        GLOBAL_INFLIGHT_BYTES,
        &Arc::new(AtomicUsize::new(0)),
        MAX_RECORDING_WORKERS,
    )
    .expect("test recording worker slot")
}

#[cfg(test)]
pub(super) fn start_with_writer_budget<W: Write + Send + 'static>(
    writer: CastWriter<W>,
    inflight: Arc<AtomicUsize>,
    inflight_limit: usize,
    slots: &Arc<AtomicUsize>,
    limit: usize,
) -> Result<Recorder, StartError> {
    let worker_slot = WorkerSlot::try_acquire(slots, limit).ok_or_else(|| StartError::Busy {
        active: slots.load(Ordering::Acquire),
        limit,
    })?;
    let (tx, rx) = mpsc::sync_channel(QUEUE_COMMANDS);
    let (result_tx, result) = mpsc::channel();
    let generation = next_generation();
    let late = Arc::new(Mutex::new(None));
    let state = Arc::new(WorkerState::new());
    let worker_state = Arc::clone(&state);
    let worker_late = Arc::clone(&late);
    let path = PathBuf::from("injected.cast");
    let worker_path = path.clone();
    let worker = thegn_core::thread_name::spawn_named("thegn-cast-test", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_writer(rx, &worker_path, 0, &worker_state, writer, generation)
        }))
        .unwrap_or_else(|_| worker_panic_finished(&worker_path, generation, &worker_state));
        dispatch_finished(finished, &result_tx, &worker_late);
        worker_state.completion_wake.notify_one();
        drop(worker_slot);
    });
    Ok(Recorder {
        tx: Some(tx),
        worker: Some(worker),
        result,
        state,
        inflight,
        inflight_limit,
        path,
        start: Instant::now(),
        pending_gap: None,
        generation,
        late,
    })
}

fn run_writer<W: Write>(
    rx: mpsc::Receiver<Command>,
    path: &Path,
    max_bytes: u64,
    state: &WorkerState,
    mut writer: CastWriter<W>,
    generation: u64,
) -> Finished {
    let mut carry = Utf8Carry::default();
    let mut carry_raw = Vec::with_capacity(3);
    let mut last_at = 0.0;
    let mut failure = None;
    while let Ok(command) = rx.recv() {
        let result = match command {
            Command::Output { at, bytes, .. } => {
                last_at = at;
                let suffix_start = bytes.len().saturating_sub(3);
                carry_raw.extend_from_slice(&bytes[suffix_start..]);
                let text = carry.push(&bytes);
                let pending = incomplete_utf8_tail_len(&carry_raw);
                let keep_from = carry_raw.len() - pending;
                carry_raw.drain(..keep_from);
                if text.is_empty() {
                    Ok(())
                } else {
                    writer.output(at, &text)
                }
            }
            Command::Resize { at, cols, rows } => writer.resize(at, cols, rows),
            Command::Gap(gap) => {
                let carried_bytes = carry_raw.len() as u64;
                carry_raw.clear();
                drop(carry.flush());
                state
                    .dropped_bytes
                    .fetch_add(carried_bytes, Ordering::AcqRel);
                if let Err(error) = writer.marker(gap.first_at, &gap_label(&gap)) {
                    Err(error)
                } else if let Some((cols, rows)) = gap.resize {
                    writer.resize(gap.last_at, cols, rows)
                } else {
                    Ok(())
                }
            }
        };
        if let Err(error) = result {
            failure = Some(format!("recording write failed: {error}"));
            if let Some(reason) = failure.as_ref() {
                state.fail(reason.clone());
            }
            break;
        }
        state
            .bytes_written
            .store(writer.bytes_written(), Ordering::Release);
        if max_bytes > 0 && writer.bytes_written() >= max_bytes {
            state.capped.store(true, Ordering::Release);
            state.done.store(true, Ordering::Release);
            if let Err(error) = writer.flush() {
                failure = Some(format!("recording cap flush failed: {error}"));
                if let Some(reason) = failure.as_ref() {
                    state.fail(reason.clone());
                }
            }
            break;
        }
    }
    if !state.capped()
        && let Ok(mut final_gap) = state.final_gap.lock()
        && let Some(gap) = final_gap.take()
    {
        let carried_bytes = carry_raw.len() as u64;
        carry_raw.clear();
        drop(carry.flush());
        state
            .dropped_bytes
            .fetch_add(carried_bytes, Ordering::AcqRel);
        if let Err(error) = writer.marker(gap.first_at, &gap_label(&gap)) {
            failure.get_or_insert_with(|| format!("recording gap marker failed: {error}"));
        } else if let Some((cols, rows)) = gap.resize
            && let Err(error) = writer.resize(gap.last_at, cols, rows)
        {
            failure.get_or_insert_with(|| format!("recording gap resize failed: {error}"));
        }
    }
    if failure.is_none() {
        match state.failure.lock() {
            Ok(guard) => {
                if let Some(reason) = guard.clone() {
                    failure = Some(reason);
                }
            }
            Err(_) => failure = Some("recording failure state was poisoned".to_string()),
        }
    }
    if !state.capped() {
        let tail = carry.flush();
        if !tail.is_empty()
            && let Err(error) = writer.output(last_at, &tail)
        {
            failure.get_or_insert_with(|| format!("final write failed: {error}"));
        }
    }
    if let Err(error) = writer.flush() {
        failure.get_or_insert_with(|| format!("final flush failed: {error}"));
    }
    state
        .bytes_written
        .store(writer.bytes_written(), Ordering::Release);
    Finished {
        path: path.to_path_buf(),
        capped: state.capped(),
        truncated: if state.capped() && failure.is_none() {
            None
        } else {
            failure
        },
        dropped_bytes: state.dropped_bytes.load(Ordering::Acquire),
        generation,
        late: false,
    }
}

fn incomplete_utf8_tail_len(bytes: &[u8]) -> usize {
    let n = bytes.len();
    for back in 1..=3.min(n) {
        let byte = bytes[n - back];
        if byte < 0x80 {
            return 0;
        }
        if byte >= 0xC0 {
            let expected = if byte >= 0xF0 {
                4
            } else if byte >= 0xE0 {
                3
            } else {
                2
            };
            return if back < expected { back } else { 0 };
        }
    }
    0
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| thegn_core::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .map_err(|_| io::Error::other("capture poisoned"))?
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn captured_recorder() -> (Recorder, Arc<Mutex<Vec<u8>>>) {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut header = Header::new(80, 24);
        header.timestamp = Some(0);
        let writer = CastWriter::new(BufWriter::new(Capture(Arc::clone(&captured))), &header)
            .expect("capture header");
        (start_with_writer(writer), captured)
    }

    fn captured_events(captured: &Arc<Mutex<Vec<u8>>>) -> Vec<serde_json::Value> {
        let bytes = captured.lock().unwrap();
        String::from_utf8(bytes.clone())
            .unwrap()
            .lines()
            .skip(1)
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn wait_for_worker_count(active: &AtomicUsize, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while active.load(Ordering::Acquire) != expected && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            active.load(Ordering::Acquire),
            expected,
            "recording worker count did not reach {expected} before the 5 second deadline"
        );
    }

    #[test]
    fn production_recording_thread_name_follows_linux_comm_rule() {
        assert!(RECORDING_THREAD_NAME.starts_with("thegn-"));
        assert!(RECORDING_THREAD_NAME.len() <= 15);
    }

    #[test]
    fn start_errors_map_to_control_resource_exhausted_or_internal() {
        let busy = start_error_to_control(StartError::Busy {
            active: 16,
            limit: 16,
        });
        assert!(matches!(
            busy,
            thegn_svc::control::ControlError::ResourceExhausted(message)
                if message == "16 recordings are already running (limit 16); stop one first"
        ));

        let io = start_error_to_control(StartError::Io(io::Error::other("setup failed")));
        match io {
            thegn_svc::control::ControlError::Internal(error) => {
                assert_eq!(error.to_string(), "setup failed");
            }
            other => panic!("expected Internal for I/O startup error, got {other:?}"),
        }
    }

    fn recording_config(tmp: &tempfile::TempDir) -> Config {
        Config {
            recording: thegn_core::config::RecordingConfig {
                dir: tmp.path().to_string_lossy().into_owned(),
                ..Config::default().recording
            },
            ..Config::default()
        }
    }

    #[test]
    fn recordings_tighten_a_shared_directory_and_create_private_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("casts");
        std::fs::create_dir(&dir).unwrap();
        match thegn_core::fsperm::set_mode_for_test(&dir, 0o777) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {}
            Err(error) => panic!("fixture mode: {error}"),
        }
        let mut cfg = Config::default();
        cfg.recording.dir = dir.to_string_lossy().into_owned();
        let mut rec = Recorder::start("sess-shared", 80, 24, &cfg).expect("start");
        rec.feed(b"secret-token");
        let fin = rec.finish();
        assert!(fin.truncated.is_none());
        if let Some(mode) = thegn_core::fsperm::mode_bits(&dir).unwrap() {
            assert_eq!(mode, 0o700, "recordings directory must be owner-only");
        }
        if let Some(mode) = thegn_core::fsperm::mode_bits(&fin.path).unwrap() {
            assert_eq!(mode, 0o600, "cast file must be owner-only");
        }
    }

    #[test]
    fn hostile_recording_directory_link_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        match thegn_core::fsperm::set_mode_for_test(&victim, 0o755) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {}
            Err(error) => panic!("fixture mode: {error}"),
        }
        let link = tmp.path().join("casts");
        if let Err(error) = thegn_core::fsperm::create_symlink(&victim, &link, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("fixture symlink: {error}");
        }
        let mut cfg = Config::default();
        cfg.recording.dir = link.to_string_lossy().into_owned();
        let mut rec = Recorder::start("sess-link", 80, 24, &cfg).expect("worker starts");
        rec.feed(b"secret-token");
        let fin = rec.finish();
        assert!(
            fin.truncated.is_some(),
            "recording through a directory symlink must fail"
        );
        if let Some(mode) = thegn_core::fsperm::mode_bits(&victim).unwrap() {
            assert_eq!(mode, 0o755, "symlink target permissions must not change");
        }
        assert_eq!(
            std::fs::read_dir(&victim).unwrap().count(),
            0,
            "no cast may be written through the symlink"
        );
    }

    #[test]
    fn worker_cap_refuses_start_at_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = recording_config(&tmp);
        let limit = 2;
        let slots = Arc::new(AtomicUsize::new(limit - 1));
        let recorder = Recorder::start_with_slots("slot-cap", 80, 24, &cfg, &slots, limit)
            .expect("last worker slot is admitted");
        assert_eq!(slots.load(Ordering::Acquire), limit);
        let refused = Recorder::start_with_slots("slot-full", 80, 24, &cfg, &slots, limit);
        assert!(matches!(
            refused,
            Err(StartError::Busy {
                active: 2,
                limit: 2
            })
        ));
        let finished = recorder.finish();
        assert!(finished.truncated.is_none());
        wait_for_worker_count(&slots, limit - 1);
    }

    #[test]
    fn finished_worker_releases_its_slot_for_a_new_start() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = recording_config(&tmp);
        let initial = 3;
        let limit = 4;
        let slots = Arc::new(AtomicUsize::new(initial));
        let recorder = Recorder::start_with_slots("slot-reuse", 80, 24, &cfg, &slots, limit)
            .expect("worker starts below limit");
        let finished = recorder.finish();
        assert!(finished.truncated.is_none());
        wait_for_worker_count(&slots, initial);
        let recorder = Recorder::start_with_slots("slot-reuse-again", 80, 24, &cfg, &slots, limit)
            .expect("released worker slot admits a new start");
        let finished = recorder.finish();
        assert!(finished.truncated.is_none());
        wait_for_worker_count(&slots, initial);
    }

    #[test]
    fn feed_and_finish_write_a_parseable_cast() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.recording.dir = tmp.path().to_string_lossy().into_owned();
        let mut rec = Recorder::start("sess-1", 80, 24, &cfg).expect("start");
        rec.feed(b"hello ");
        rec.resize(120, 40);
        rec.feed("wörld".as_bytes());
        let fin = rec.finish();
        assert!(fin.truncated.is_none(), "clean finish is not truncated");
        let text = std::fs::read_to_string(&fin.path).unwrap();
        let mut lines = text.lines();
        let header: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(header["version"], 2);
        assert_eq!(header["width"], 80);
        let events: Vec<serde_json::Value> = lines
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 3, "output, resize, output retain queue order");
        assert_eq!(events[1][1], "r");
    }

    #[test]
    fn gap_pending_at_close_is_written_last() {
        let (mut rec, captured) = captured_recorder();
        rec.feed(b"before");
        rec.pending_gap = Some(PendingGap::output(0.2, 4, GapReason::QueueFull));
        let finished = rec.finish();
        assert!(finished.truncated.is_none());
        let events = captured_events(&captured);
        assert_eq!(events.last().unwrap()[1], "m");
    }

    #[test]
    fn dropped_resize_is_replayed_after_gap_marker() {
        let (mut rec, captured) = captured_recorder();
        let mut gap = PendingGap::output(0.2, 4, GapReason::QueueFull);
        gap.resize = Some((120, 40));
        rec.pending_gap = Some(gap);
        rec.finish();
        let events = captured_events(&captured);
        assert_eq!(events[0][1], "m");
        assert_eq!(events[1][1], "r");
        assert_eq!(events[1][2], "120x40");
    }

    #[test]
    fn split_utf8_across_a_gap_never_joins() {
        let (mut rec, captured) = captured_recorder();
        rec.feed(&[0xE2, 0x82]);
        rec.pending_gap = Some(PendingGap::output(0.2, 1, GapReason::QueueFull));
        rec.feed(b"z");
        rec.finish();
        let events = captured_events(&captured);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0][1], "m");
        assert_eq!(events[1][1], "o");
        assert_eq!(events[1][2], "z");
    }

    #[test]
    fn feed_splits_a_64k_chunk_and_recording_continues() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.recording.dir = tmp.path().to_string_lossy().into_owned();
        let mut rec = Recorder::start("sess-large", 80, 24, &cfg).expect("start");
        rec.feed(&vec![b'a'; 64 * 1024]);
        assert!(
            !rec.done(),
            "a PTY sized 64 KiB chunk is split, not rejected"
        );
        rec.feed(b"continues");
        let fin = rec.finish();
        assert!(fin.truncated.is_none());
        let text = std::fs::read_to_string(&fin.path).unwrap();
        assert_eq!(
            text.lines().count(),
            6,
            "header, four chunks, and later output"
        );
    }

    #[test]
    fn asynchronous_start_failure_marks_recorder_done() {
        let tmp = tempfile::tempdir().unwrap();
        let blocker = tmp.path().join("not-a-directory");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let mut cfg = Config::default();
        cfg.recording.dir = blocker.to_string_lossy().into_owned();
        let rec = Recorder::start("sess-fail", 80, 24, &cfg).expect("worker starts");
        let deadline = Instant::now() + Duration::from_secs(1);
        while !rec.done() && Instant::now() < deadline {
            thread::yield_now();
        }
        assert!(
            rec.done(),
            "startup I/O failure is visible while output is idle"
        );
        assert!(
            rec.failure()
                .as_deref()
                .is_some_and(|reason| reason.contains("recording start failed"))
        );
        let finished = rec.finish();
        assert!(finished.truncated.is_some());
    }

    #[test]
    fn slow_sink_does_not_block_admission_and_overflow_is_bounded() {
        struct SlowWriter {
            started: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
            stalled: bool,
            captured: Arc<Mutex<Vec<u8>>>,
        }
        impl Write for SlowWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.stalled {
                    self.started
                        .send(())
                        .map_err(|_| io::Error::other("test writer observer dropped"))?;
                    self.release
                        .recv()
                        .map_err(|_| io::Error::other("test writer stall released"))?;
                    self.stalled = false;
                }
                self.captured
                    .lock()
                    .map_err(|_| io::Error::other("capture poisoned"))?
                    .extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut header = Header::new(80, 24);
        header.timestamp = Some(0);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let writer = CastWriter::new(
            BufWriter::new(SlowWriter {
                started: started_tx,
                release: release_rx,
                stalled: true,
                captured: Arc::clone(&captured),
            }),
            &header,
        )
        .expect("buffered header");
        let mut rec = start_with_writer(writer);
        rec.feed(&vec![b'a'; MAX_CHUNK_BYTES]);
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("slow sink was entered");
        let started = Instant::now();
        for _ in 0..=QUEUE_COMMANDS {
            rec.feed(&vec![b'x'; MAX_CHUNK_BYTES]);
        }
        assert!(started.elapsed() < Duration::from_millis(100));
        assert!(
            !rec.done(),
            "queue overflow records a gap and keeps admission active"
        );
        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while rec.inflight.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            thread::yield_now();
        }
        rec.feed(b"after");
        assert!(rec.dropped_bytes() > 0, "dropped output is reported");
        let finished = rec.finish();
        assert!(
            finished.truncated.is_none(),
            "a gap alone is not a terminal failure"
        );
        let events = captured_events(&captured);
        let markers: Vec<_> = events
            .iter()
            .enumerate()
            .filter(|(_, event)| event[1] == "m")
            .collect();
        assert_eq!(
            markers.len(),
            1,
            "overflow is represented by one gap marker"
        );
        assert!(
            markers[0].1[2]
                .as_str()
                .unwrap()
                .starts_with("thegn: output gap,")
        );
        let after = events
            .iter()
            .position(|event| event[1] == "o" && event[2] == "after")
            .unwrap();
        assert!(
            markers[0].0 < after,
            "gap marker precedes later admitted output"
        );
        assert_eq!(QUEUE_COMMANDS * MAX_CHUNK_BYTES, 1024 * 1024);
    }

    #[test]
    fn recorders_share_a_global_inflight_byte_budget() {
        struct SlowWriter {
            started: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
            stalled: bool,
        }
        impl Write for SlowWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.stalled {
                    self.started
                        .send(())
                        .map_err(|_| io::Error::other("test observer dropped"))?;
                    self.release
                        .recv()
                        .map_err(|_| io::Error::other("test stall released"))?;
                    self.stalled = false;
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        fn slow_recorder(
            budget: &Arc<AtomicUsize>,
            started: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        ) -> Recorder {
            let mut header = Header::new(80, 24);
            header.timestamp = Some(0);
            let writer = CastWriter::new(
                BufWriter::new(SlowWriter {
                    started,
                    release,
                    stalled: true,
                }),
                &header,
            )
            .expect("buffered header");
            start_with_writer_budget(
                writer,
                Arc::clone(budget),
                MAX_CHUNK_BYTES,
                &Arc::new(AtomicUsize::new(0)),
                MAX_RECORDING_WORKERS,
            )
            .expect("test recording worker slot")
        }

        let budget = Arc::new(AtomicUsize::new(0));
        let (first_started_tx, first_started_rx) = mpsc::channel();
        let (first_release_tx, first_release_rx) = mpsc::channel();
        let (second_started_tx, _second_started_rx) = mpsc::channel();
        let (second_release_tx, second_release_rx) = mpsc::channel();
        let mut first = slow_recorder(&budget, first_started_tx, first_release_rx);
        let mut second = slow_recorder(&budget, second_started_tx, second_release_rx);

        first.feed(&vec![b'a'; MAX_CHUNK_BYTES]);
        first_started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("first slow sink entered");
        second.feed(b"second recorder still has queue slots");
        assert!(!second.done(), "global pressure is a gap, not a stop");
        assert!(second.failure().is_none());
        assert!(second.dropped_bytes() > 0);
        assert_eq!(budget.load(Ordering::Acquire), MAX_CHUNK_BYTES);

        first_release_tx.send(()).unwrap();
        second_release_tx.send(()).unwrap();
        let first_finished = first.finish();
        let second_finished = second.finish();
        assert!(first_finished.truncated.is_none());
        assert!(second_finished.truncated.is_none());
        assert_eq!(budget.load(Ordering::Acquire), 0);
    }

    #[test]
    fn global_budget_exhaustion_coalesces_consecutive_reads_into_one_gap() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut header = Header::new(80, 24);
        header.timestamp = Some(0);
        let writer = CastWriter::new(BufWriter::new(Capture(Arc::clone(&captured))), &header)
            .expect("capture header");
        let budget = Arc::new(AtomicUsize::new(MAX_CHUNK_BYTES));
        let mut rec = start_with_writer_budget(
            writer,
            Arc::clone(&budget),
            MAX_CHUNK_BYTES,
            &Arc::new(AtomicUsize::new(0)),
            MAX_RECORDING_WORKERS,
        )
        .expect("test recording worker slot");

        rec.feed(b"one");
        rec.feed(b"two");
        rec.feed(b"three");
        assert_eq!(rec.dropped_bytes(), 11);
        let finished = rec.finish();
        assert!(finished.truncated.is_none());

        let events = captured_events(&captured);
        let markers: Vec<_> = events.iter().filter(|event| event[1] == "m").collect();
        assert_eq!(markers.len(), 1, "one contiguous overload makes one marker");
        assert!(markers[0][2].as_str().unwrap().contains("11 bytes"));
    }

    #[test]
    fn finish_timeout_reports_truncation() {
        struct StalledWriter(mpsc::Receiver<()>);
        impl Write for StalledWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0
                    .recv()
                    .map_err(|_| io::Error::other("stall released"))?;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.0
                    .recv()
                    .map_err(|_| io::Error::other("stall released"))
            }
        }
        let mut header = Header::new(80, 24);
        header.timestamp = Some(0);
        let (release_tx, release_rx) = mpsc::channel();
        let writer = CastWriter::new(BufWriter::new(StalledWriter(release_rx)), &header)
            .expect("buffered header");
        let slots = Arc::new(AtomicUsize::new(0));
        let mut rec = start_with_writer_budget(
            writer,
            Arc::new(AtomicUsize::new(0)),
            GLOBAL_INFLIGHT_BYTES,
            &slots,
            1,
        )
        .expect("stalled worker slot");
        rec.feed(b"block on final flush");
        let finished = rec.finish_with_timeout(Duration::from_millis(20));
        assert!(
            finished
                .truncated
                .as_deref()
                .is_some_and(|reason| reason.contains("deadline elapsed")),
            "a stalled worker must report the finish timeout"
        );
        assert_eq!(
            slots.load(Ordering::Acquire),
            1,
            "timed-out worker retains its slot"
        );
        let capped = start_with_writer_budget(
            {
                let mut header = Header::new(80, 24);
                header.timestamp = Some(0);
                CastWriter::new(
                    BufWriter::new(Capture(Arc::new(Mutex::new(Vec::new())))),
                    &header,
                )
                .expect("capture header")
            },
            Arc::new(AtomicUsize::new(0)),
            GLOBAL_INFLIGHT_BYTES,
            &slots,
            1,
        );
        assert!(matches!(
            capped,
            Err(StartError::Busy {
                active: 1,
                limit: 1
            })
        ));
        release_tx.send(()).unwrap();
        release_tx.send(()).unwrap();
        wait_for_worker_count(&slots, 0);
    }

    #[tokio::test]
    async fn late_completion_after_finish_timeout_reaches_the_mailbox() {
        struct StalledWriter(mpsc::Receiver<()>);
        impl Write for StalledWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0
                    .recv()
                    .map_err(|_| io::Error::other("stall released"))?;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.0
                    .recv()
                    .map_err(|_| io::Error::other("stall released"))
            }
        }

        let mut header = Header::new(80, 24);
        header.timestamp = Some(0);
        let (release_tx, release_rx) = mpsc::channel();
        let writer = CastWriter::new(BufWriter::new(StalledWriter(release_rx)), &header)
            .expect("buffered header");
        let mut recorder = start_with_writer(writer);
        recorder.feed(b"block on final flush");
        let generation = recorder.generation();
        let (completed_tx, mut completed_rx) = tokio::sync::mpsc::unbounded_channel();
        // The session actor keeps its own sender for its lifetime; the late slot
        // holds only a weak one, so the test must model that owner too.
        recorder.finish_background_with_timeout(completed_tx.clone(), Duration::from_millis(20));

        let timed_out = tokio::time::timeout(Duration::from_secs(2), completed_rx.recv())
            .await
            .expect("timeout result arrives")
            .expect("timeout result is sent");
        assert_eq!(timed_out.generation, generation);
        assert!(!timed_out.late);
        assert!(
            timed_out
                .truncated
                .as_deref()
                .is_some_and(|reason| reason.contains("timed out"))
        );

        release_tx.send(()).unwrap();
        release_tx.send(()).unwrap();
        let finished = tokio::time::timeout(Duration::from_secs(2), completed_rx.recv())
            .await
            .expect("late result arrives")
            .expect("late result is sent");
        assert_eq!(finished.generation, generation);
        assert!(finished.late);
        assert!(finished.truncated.is_none());
    }

    #[test]
    fn generations_are_unique_per_recorder() {
        let (first, _) = captured_recorder();
        let (second, _) = captured_recorder();
        let first_generation = first.generation();
        let second_generation = second.generation();
        let first_finished = first.finish();
        let second_finished = second.finish();
        assert_ne!(first_generation, second_generation);
        assert_eq!(first_finished.generation, first_generation);
        assert_eq!(second_finished.generation, second_generation);
    }

    #[test]
    fn failed_sink_is_reported_by_worker() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("injected sink failure"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("injected sink failure"))
            }
        }
        let path = PathBuf::from("injected.cast");
        let mut header = Header::new(80, 24);
        header.timestamp = Some(0);
        let writer =
            CastWriter::new(BufWriter::new(FailingWriter), &header).expect("header is buffered");
        let state = WorkerState::new();
        let budget = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::sync_channel(2);
        for bytes in [b"fail".as_slice(), b"queued".as_slice()] {
            let permit = BytePermit::reserve(&budget, bytes.len(), 64).unwrap();
            tx.send(Command::Output {
                at: 0.1,
                bytes: bytes.to_vec(),
                _permit: permit,
            })
            .unwrap();
        }
        assert_eq!(budget.load(Ordering::Acquire), 10);
        drop(tx);
        let fin = run_writer(rx, &path, 0, &state, writer, 1);
        assert!(
            fin.truncated.is_some(),
            "sink failure must not report a clean save"
        );
        assert_eq!(budget.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn worker_completion_pulses_the_wake() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("injected sink failure"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("injected sink failure"))
            }
        }
        let mut header = Header::new(80, 24);
        header.timestamp = Some(0);
        let writer =
            CastWriter::new(BufWriter::new(FailingWriter), &header).expect("header is buffered");
        let mut rec = start_with_writer(writer);
        let wake = rec.completion_wake();
        rec.feed(b"fail");
        rec.close_admission();

        tokio::time::timeout(Duration::from_secs(1), wake.notified())
            .await
            .expect("worker completion wakes its observer");
        assert!(
            rec.finish().truncated.is_some(),
            "the failing sink must finish with a reported error"
        );
    }

    #[test]
    fn size_cap_finalizes_rather_than_growing() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.recording.dir = tmp.path().to_string_lossy().into_owned();
        cfg.recording.max_bytes = 200;
        let mut rec = Recorder::start("sess-cap", 80, 24, &cfg).expect("start");
        for _ in 0..100 {
            let before = rec.bytes_written();
            rec.feed(b"a lot of output to blow the cap\n");
            let deadline = Instant::now() + Duration::from_secs(1);
            while rec.bytes_written() == before && !rec.done() && Instant::now() < deadline {
                thread::yield_now();
            }
            assert!(
                rec.bytes_written() > before || rec.done(),
                "worker should process each admitted event"
            );
            if rec.done() {
                break;
            }
        }
        let fin = rec.finish();
        assert!(fin.truncated.is_none(), "cap stop leaves a complete cast");
        let text = std::fs::read_to_string(&fin.path).unwrap();
        let header: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(header["version"], 2);
    }

    #[test]
    fn late_completion_slot_does_not_keep_actor_mailbox_alive() {
        let (completed_tx, mut completed_rx) = tokio::sync::mpsc::unbounded_channel();
        let late: LateCompletion = Arc::new(Mutex::new(Some(completed_tx.downgrade())));
        let weak = late
            .lock()
            .expect("late slot lock")
            .as_ref()
            .expect("late sender")
            .clone();
        drop(completed_tx);

        let (result_tx, result_rx) = mpsc::channel();
        dispatch_finished(
            Finished {
                path: PathBuf::from("late.cast"),
                capped: false,
                truncated: None,
                dropped_bytes: 0,
                generation: 1,
                late: false,
            },
            &result_tx,
            &late,
        );

        assert!(
            weak.upgrade().is_none(),
            "the late slot must not own the actor mailbox"
        );
        assert!(matches!(
            completed_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
        assert!(matches!(
            result_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    struct GatedWriter {
        started: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
        stalled: bool,
        fail_after_release: bool,
        captured: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for GatedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.stalled {
                self.started
                    .send(())
                    .map_err(|_| io::Error::other("test observer dropped"))?;
                self.release
                    .recv()
                    .map_err(|_| io::Error::other("test stall released"))?;
                self.stalled = false;
                if self.fail_after_release {
                    return Err(io::Error::other("injected failure after stall"));
                }
            }
            self.captured
                .lock()
                .map_err(|_| io::Error::other("capture poisoned"))?
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// The recorder, the writer's "started" signal, its release handle, and
    /// the bytes it has written.
    type GatedRecorder = (
        Recorder,
        mpsc::Receiver<()>,
        mpsc::Sender<()>,
        Arc<Mutex<Vec<u8>>>,
    );

    fn gated_recorder(
        budget: &Arc<AtomicUsize>,
        limit: usize,
        fail_after_release: bool,
    ) -> GatedRecorder {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut header = Header::new(80, 24);
        header.timestamp = Some(0);
        let writer = CastWriter::new(
            BufWriter::new(GatedWriter {
                started: started_tx,
                release: release_rx,
                stalled: true,
                fail_after_release,
                captured: Arc::clone(&captured),
            }),
            &header,
        )
        .expect("buffered header");
        let recorder = start_with_writer_budget(
            writer,
            Arc::clone(budget),
            limit,
            &Arc::new(AtomicUsize::new(0)),
            MAX_RECORDING_WORKERS,
        )
        .expect("test recording worker slot");
        (recorder, started_rx, release_tx, captured)
    }

    #[test]
    fn blocked_sink_queue_is_delivered_in_order_and_budget_fills_exactly() {
        let limit = 4 * MAX_CHUNK_BYTES;
        let budget = Arc::new(AtomicUsize::new(0));
        let (mut rec, started_rx, release_tx, captured) = gated_recorder(&budget, limit, false);

        rec.feed(&vec![b'a'; MAX_CHUNK_BYTES]);
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("sink entered");
        rec.feed(&vec![b'b'; MAX_CHUNK_BYTES]);
        rec.feed(&vec![b'c'; MAX_CHUNK_BYTES]);
        rec.feed(&vec![b'd'; MAX_CHUNK_BYTES]);
        assert_eq!(
            budget.load(Ordering::Acquire),
            limit,
            "four chunks fill the budget to exactly its limit"
        );

        rec.feed(b"e");
        assert_eq!(rec.dropped_bytes(), 1);
        assert!(!rec.done());
        assert!(rec.failure().is_none());
        assert_eq!(
            budget.load(Ordering::Acquire),
            limit,
            "the budget never exceeds its limit"
        );

        release_tx.send(()).unwrap();
        let finished = rec.finish();
        assert!(finished.truncated.is_none());
        assert_eq!(
            budget.load(Ordering::Acquire),
            0,
            "budget returns to baseline"
        );

        let events = captured_events(&captured);
        let output: String = events
            .iter()
            .filter(|event| event[1] == "o")
            .map(|event| event[2].as_str().unwrap())
            .collect();
        let expected = "a".repeat(MAX_CHUNK_BYTES)
            + &"b".repeat(MAX_CHUNK_BYTES)
            + &"c".repeat(MAX_CHUNK_BYTES)
            + &"d".repeat(MAX_CHUNK_BYTES);
        assert!(output == expected, "queued chunks lost or reordered");
        assert_eq!(events.last().unwrap()[1], "m", "gap marker is written last");
    }

    #[test]
    fn healthy_recorder_finishes_while_another_sink_is_blocked() {
        let limit = 8 * MAX_CHUNK_BYTES;
        let budget = Arc::new(AtomicUsize::new(0));
        let (mut a, started_rx, release_tx, _a_captured) = gated_recorder(&budget, limit, false);
        a.feed(&vec![b'a'; MAX_CHUNK_BYTES]);
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("sink entered");

        let b_captured = Arc::new(Mutex::new(Vec::new()));
        let mut header = Header::new(80, 24);
        header.timestamp = Some(0);
        let writer = CastWriter::new(BufWriter::new(Capture(Arc::clone(&b_captured))), &header)
            .expect("buffered header");
        let mut b = start_with_writer_budget(
            writer,
            Arc::clone(&budget),
            limit,
            &Arc::new(AtomicUsize::new(0)),
            MAX_RECORDING_WORKERS,
        )
        .expect("test recording worker slot");
        b.feed(b"independent");
        b.resize(100, 30);
        let fb = b.finish();
        assert!(
            fb.truncated.is_none(),
            "B must not wait on A's blocked sink"
        );
        let events = captured_events(&b_captured);
        assert!(
            events
                .iter()
                .any(|event| event[1] == "o" && event[2] == "independent")
        );
        assert!(
            events
                .iter()
                .any(|event| event[1] == "r" && event[2] == "100x30")
        );
        assert_eq!(
            budget.load(Ordering::Acquire),
            MAX_CHUNK_BYTES,
            "only A's blocked chunk is still held"
        );

        release_tx.send(()).unwrap();
        let fa = a.finish();
        assert!(fa.truncated.is_none());
        assert_eq!(budget.load(Ordering::Acquire), 0);
    }

    #[test]
    fn failing_sink_after_saturation_reports_truncation_and_returns_budget() {
        // Covers the real `Recorder` path; `failed_sink_is_reported_by_worker`
        // calls `run_writer` directly.
        let limit = 4 * MAX_CHUNK_BYTES;
        let budget = Arc::new(AtomicUsize::new(0));
        let (mut rec, started_rx, release_tx, _captured) = gated_recorder(&budget, limit, true);

        rec.feed(&vec![b'a'; MAX_CHUNK_BYTES]);
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("sink entered");
        rec.feed(&vec![b'b'; MAX_CHUNK_BYTES]);
        rec.feed(&vec![b'c'; MAX_CHUNK_BYTES]);
        rec.feed(&vec![b'd'; MAX_CHUNK_BYTES]);
        assert_eq!(budget.load(Ordering::Acquire), limit);

        release_tx.send(()).unwrap();
        let finished = rec.finish();
        assert!(
            finished.truncated.is_some(),
            "a failed sink must never report a clean save"
        );
        assert_eq!(
            budget.load(Ordering::Acquire),
            0,
            "queued permits are returned when the worker exits"
        );
    }

    fn output_of(captured: &Arc<Mutex<Vec<u8>>>) -> (String, Vec<serde_json::Value>) {
        let events = captured_events(captured);
        let output: String = events
            .iter()
            .filter(|event| event[1] == "o")
            .map(|event| event[2].as_str().unwrap())
            .collect();
        (output, events)
    }

    #[test]
    fn aggregate_admission_across_two_blocked_recorders_is_exact() {
        let limit = 2 * MAX_CHUNK_BYTES;
        let budget = Arc::new(AtomicUsize::new(0));
        let (mut a, a_started, a_release, a_captured) = gated_recorder(&budget, limit, false);
        let (mut b, b_started, b_release, b_captured) = gated_recorder(&budget, limit, false);

        a.feed(&vec![b'a'; MAX_CHUNK_BYTES]);
        a_started
            .recv_timeout(Duration::from_secs(5))
            .expect("sink A entered");
        b.feed(&vec![b'b'; MAX_CHUNK_BYTES]);
        b_started
            .recv_timeout(Duration::from_secs(5))
            .expect("sink B entered");
        assert_eq!(
            budget.load(Ordering::Acquire),
            limit,
            "two recorders fill the shared budget to exactly its limit"
        );

        a.feed(b"x");
        b.feed(b"yy");
        assert_eq!(a.dropped_bytes(), 1);
        assert_eq!(b.dropped_bytes(), 2);
        assert!(!a.done());
        assert!(!b.done());
        assert!(a.failure().is_none());
        assert!(b.failure().is_none());
        assert_eq!(
            budget.load(Ordering::Acquire),
            limit,
            "the shared budget never exceeds its limit"
        );

        a_release.send(()).unwrap();
        b_release.send(()).unwrap();
        let a_finished = a.finish();
        let b_finished = b.finish();
        assert!(a_finished.truncated.is_none());
        assert!(b_finished.truncated.is_none());
        assert_eq!(budget.load(Ordering::Acquire), 0);

        let (a_output, a_events) = output_of(&a_captured);
        let (b_output, b_events) = output_of(&b_captured);
        assert!(a_output == "a".repeat(MAX_CHUNK_BYTES), "recorder A output");
        assert!(b_output == "b".repeat(MAX_CHUNK_BYTES), "recorder B output");
        assert_eq!(a_events.last().unwrap()[1], "m");
        assert_eq!(b_events.last().unwrap()[1], "m");
    }

    #[test]
    fn tiny_chunks_splitting_every_multibyte_char_reassemble_exactly() {
        let (mut rec, captured) = captured_recorder();
        let text = "a\u{e9}\u{20ac}\u{1f600}z";
        for byte in text.as_bytes() {
            rec.feed(std::slice::from_ref(byte));
        }
        assert_eq!(rec.dropped_bytes(), 0);
        let fin = rec.finish();
        assert!(fin.truncated.is_none());
        assert_eq!(fin.dropped_bytes, 0);

        let (output, events) = output_of(&captured);
        assert_eq!(output, text);
        assert!(events.iter().all(|event| event[1] != "m"));
        assert!(!output.contains('\u{fffd}'));
    }

    fn straddling_payload() -> Vec<u8> {
        let mut payload = vec![b'a'; MAX_CHUNK_BYTES - 1];
        payload.extend_from_slice("\u{20ac}".as_bytes());
        payload
    }

    #[test]
    fn near_cap_utf8_split_at_the_chunk_boundary_reassembles() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut header = Header::new(80, 24);
        header.timestamp = Some(0);
        let writer = CastWriter::new(BufWriter::new(Capture(Arc::clone(&captured))), &header)
            .expect("capture header");
        let budget = Arc::new(AtomicUsize::new(0));
        let mut rec = start_with_writer_budget(
            writer,
            Arc::clone(&budget),
            MAX_CHUNK_BYTES + 2,
            &Arc::new(AtomicUsize::new(0)),
            MAX_RECORDING_WORKERS,
        )
        .expect("test recording worker slot");

        rec.feed(&straddling_payload());
        let fin = rec.finish();
        assert!(fin.truncated.is_none());
        assert_eq!(fin.dropped_bytes, 0);

        let (output, events) = output_of(&captured);
        let mut expected = "a".repeat(MAX_CHUNK_BYTES - 1);
        expected.push('\u{20ac}');
        assert!(output == expected, "the straddling char did not rejoin");
        assert!(events.iter().all(|event| event[1] != "m"));
        assert_eq!(budget.load(Ordering::Acquire), 0);
    }

    #[test]
    fn near_cap_budget_refusal_never_emits_a_partial_char() {
        let limit = MAX_CHUNK_BYTES + 1;
        let budget = Arc::new(AtomicUsize::new(0));
        let (mut rec, started_rx, release_tx, captured) = gated_recorder(&budget, limit, false);

        rec.feed(&straddling_payload());
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("sink entered");
        assert_eq!(
            rec.dropped_bytes(),
            2,
            "the second chunk is refused as a budget gap"
        );

        release_tx.send(()).unwrap();
        let fin = rec.finish();
        assert!(fin.truncated.is_none());
        assert_eq!(
            fin.dropped_bytes, 3,
            "2 refused bytes plus the 1 carried partial byte"
        );
        assert_eq!(budget.load(Ordering::Acquire), 0);

        let (output, events) = output_of(&captured);
        assert!(
            output == "a".repeat(MAX_CHUNK_BYTES - 1),
            "a partial char leaked into the output"
        );
        assert!(!output.contains('\u{20ac}'));
        assert!(!output.contains('\u{fffd}'));
        assert_eq!(events.last().unwrap()[1], "m");
    }
}
