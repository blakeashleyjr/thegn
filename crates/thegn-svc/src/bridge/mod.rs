//! Resident-agent **bridge**: a framed JSON request/response (+ notification)
//! protocol over any duplex byte stream, so the host runs commands / watches
//! files *inside* a remote env over one persistent connection instead of a
//! process spawn per op. The agent is `thegn --bridge` ([`serve`]); the host
//! side is [`BridgeClient`]. This is the latency-killing + live-`fs.watch` core
//! of the thin-client ("feels local") model; it rides ssh / `sprite exec` /
//! local-pipe transports identically.
//!
//! Frames reuse the LSP Content-Length codec (`crate::lsp::framing`); the
//! client mirrors `LspClient` (atomic id + `HashMap<id,Sender>` correlation +
//! reader thread). The protocol is intentionally tiny: a generic `exec`
//! (the workhorse — git/gh/cli/tasks all ride it, host-side parsers unchanged),
//! plus bounded `fs.read`, `proc.list` and streaming `fs.watch`.

use anyhow::{Context, Result, anyhow, bail};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{
    Receiver, Sender, SyncSender, TryRecvError, TrySendError, channel, sync_channel,
};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};

use crate::lsp::framing::{self, FramedReader};
use thegn_core::remote::GitLoc;

mod git_owner;
pub use git_owner::{GitOwnerCapability, Registration};
#[cfg(test)]
pub(crate) mod test_alloc;

/// Maximum concurrent stateless bridge RPCs across all connections.
const MAX_BRIDGE_WORK: usize = 8;
/// Bounded FIFO for short bursts that arrive while all workers are occupied.
const MAX_QUEUED_BRIDGE_WORK: usize = 32;
/// Maximum time a bridge RPC may wait behind active work (matches the default read timeout).
const MAX_QUEUED_WAIT: Duration = Duration::from_secs(20);
/// Per-stream capture ceiling. Readers continue draining after this limit.
const MAX_CAPTURE_BYTES: usize = 1024 * 1024;
/// Upper bound accepted by the opt-in cancellable read protocol.
const MAX_CANCELLABLE_READ_TIMEOUT: Duration = Duration::from_secs(90);
/// Worst-case JSON escaping expands captured control bytes sixfold, and stdout
/// also has a base64 copy. Five full results can exceed the 64 MiB frame cap;
/// shed display stdout only when the complete serialized response needs it.
const MAX_BATCH_CMDS: usize = 5;
/// Worst-case JSON size of one shrunk exec result: base64 stdout, stderr whose
/// every byte JSON-escapes to `\u00XX` (six bytes), and the fixed field envelope.
const WORST_RESULT_WIRE_BYTES: usize = ((MAX_CAPTURE_BYTES + 2) / 3) * 4
    + 6 * MAX_CAPTURE_BYTES
    + 256;
/// Largest frame the host accepts from an env agent, derived from its output
/// caps and the `exec.batch` reply after `shrink_batch_for_frame`.
pub(crate) const HOST_MAX_FRAME_LEN: usize =
    MAX_BATCH_CMDS * WORST_RESULT_WIRE_BYTES + 64 * 1024;
/// Pending filesystem events per watch. Consumers need a wake, so full queues
/// drop new events instead of growing.
const FS_EVENT_DEPTH: usize = 16;
/// Per-command limits keep OS argument/environment blocks comfortably below ARG_MAX.
const MAX_ARGV_ITEMS: usize = 256;
const MAX_ARGV_BYTES: usize = 256 * 1024;
const MAX_ENV_PAIRS: usize = 128;
const MAX_ENV_BYTES: usize = 64 * 1024;
/// Keep proc.list's worst-case escaped path map below half of the 64 MiB frame cap.
const MAX_PROC_PATHS: usize = 1024;
const MAX_PROC_PATH_BYTES: usize = 4 * 1024 * 1024;
/// Per-process client backlog: 256 × 8 KiB output chunks (about 2 MiB).
const PROC_EVENT_DEPTH: usize = 256;
/// Stateful notification producers are bounded per connection.
#[cfg(not(test))]
const MAX_WATCHERS_PER_CONNECTION: usize = 16;
#[cfg(test)]
const MAX_WATCHERS_PER_CONNECTION: usize = 3;
const MAX_PROCS_PER_CONNECTION: usize = 16;
/// Total `exec.batch` budget when the client does not state one (the client's
/// default read timeout: past it nobody is waiting for the response).
const DEFAULT_BATCH_DEADLINE: Duration = Duration::from_secs(20);
/// Upper bound on a client-stated `exec.batch` budget.
const MAX_BATCH_DEADLINE: Duration = Duration::from_secs(120);

type BridgeWork = Box<dyn FnOnce() + Send + 'static>;

struct AdmissionJob {
    cancel: Arc<AtomicBool>,
    queued_at: Instant,
    work: BridgeWork,
    on_expire: Box<dyn FnOnce() + Send + 'static>,
    on_cancel: Box<dyn FnOnce() + Send + 'static>,
}

#[derive(Default)]
struct AdmissionQueue {
    active: usize,
    jobs: VecDeque<AdmissionJob>,
}

struct AdmissionLimiter {
    active: std::sync::atomic::AtomicUsize,
    queue: Mutex<AdmissionQueue>,
    queue_wait: Duration,
}

impl Default for AdmissionLimiter {
    fn default() -> Self {
        Self {
            active: std::sync::atomic::AtomicUsize::default(),
            queue: Mutex::new(AdmissionQueue::default()),
            queue_wait: MAX_QUEUED_WAIT,
        }
    }
}

#[derive(Debug)]
enum AdmissionError {
    Busy,
    Spawn(std::io::Error),
}

impl AdmissionLimiter {
    fn cancel_queued(&self, cancel: &Arc<AtomicBool>) -> bool {
        let job = {
            let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(index) = queue
                .jobs
                .iter()
                .position(|job| Arc::ptr_eq(&job.cancel, cancel))
            else {
                return false;
            };
            queue.jobs.remove(index)
        };
        if let Some(job) = job {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job.on_cancel)).is_err() {
                tracing::error!(target: "thegn::bridge", "queued bridge cancellation callback panicked");
            }
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    fn submit(
        self: &Arc<Self>,
        cancel: Arc<AtomicBool>,
        work: impl FnOnce() + Send + 'static,
    ) -> std::result::Result<(), AdmissionError> {
        self.submit_expiring(cancel, work, || {})
    }

    fn submit_expiring(
        self: &Arc<Self>,
        cancel: Arc<AtomicBool>,
        work: impl FnOnce() + Send + 'static,
        on_expire: impl FnOnce() + Send + 'static,
    ) -> std::result::Result<(), AdmissionError> {
        self.submit_expiring_with_cancel(cancel, work, on_expire, || {})
    }

    fn submit_expiring_with_cancel(
        self: &Arc<Self>,
        cancel: Arc<AtomicBool>,
        work: impl FnOnce() + Send + 'static,
        on_expire: impl FnOnce() + Send + 'static,
        on_cancel: impl FnOnce() + Send + 'static,
    ) -> std::result::Result<(), AdmissionError> {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        let job = AdmissionJob {
            cancel,
            queued_at: Instant::now(),
            work: Box::new(work),
            on_expire: Box::new(on_expire),
            on_cancel: Box::new(on_cancel),
        };
        if queue.active >= MAX_BRIDGE_WORK {
            if queue.jobs.len() >= MAX_QUEUED_BRIDGE_WORK {
                return Err(AdmissionError::Busy);
            }
            queue.jobs.push_back(job);
            return Ok(());
        }

        queue.active += 1;
        self.active.fetch_add(1, Ordering::AcqRel);
        let limiter = self.clone();
        match thegn_core::thread_name::try_spawn_named("thegn-br-exec", move || {
            Self::run_worker(limiter, job)
        }) {
            Ok(_) => Ok(()),
            Err(error) => {
                queue.active -= 1;
                self.active.fetch_sub(1, Ordering::AcqRel);
                Err(AdmissionError::Spawn(error))
            }
        }
    }

    fn run_worker(limiter: Arc<Self>, first: AdmissionJob) {
        let mut next = Some((first, false));
        loop {
            if let Some((job, was_queued)) = next.take() {
                let callback: BridgeWork = if job.cancel.load(Ordering::Acquire) {
                    job.on_cancel
                } else if was_queued && job.queued_at.elapsed() > limiter.queue_wait {
                    job.on_expire
                } else {
                    job.work
                };
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback)).is_err() {
                    tracing::error!(target: "thegn::bridge", "bridge RPC worker panicked");
                }
            }
            let mut queue = limiter.queue.lock().unwrap_or_else(PoisonError::into_inner);
            match queue.jobs.pop_front() {
                Some(job) => next = Some((job, true)),
                None => {
                    queue.active -= 1;
                    limiter.active.fetch_sub(1, Ordering::AcqRel);
                    return;
                }
            }
        }
    }

    // Test helper for code paths that exercise permit release independently of
    // queue scheduling.
    #[cfg(test)]
    fn try_acquire(self: &Arc<Self>) -> Option<AdmissionPermit> {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if queue.active >= MAX_BRIDGE_WORK {
            return None;
        }
        queue.active += 1;
        self.active.fetch_add(1, Ordering::AcqRel);
        Some(AdmissionPermit(self.clone()))
    }

    #[cfg(test)]
    fn with_queue_wait(queue_wait: Duration) -> Self {
        Self {
            queue_wait,
            ..Self::default()
        }
    }
}

#[cfg(test)]
struct AdmissionPermit(Arc<AdmissionLimiter>);

#[cfg(test)]
impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        let mut queue = self.0.queue.lock().unwrap_or_else(PoisonError::into_inner);
        queue.active -= 1;
        self.0.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn bridge_admission() -> Arc<AdmissionLimiter> {
    static LIMITER: OnceLock<Arc<AdmissionLimiter>> = OnceLock::new();
    LIMITER
        .get_or_init(|| Arc::new(AdmissionLimiter::default()))
        .clone()
}

/// Parameters for the `exec` method: run `argv` (optionally in `cwd`, with extra
/// `env`) and return its captured output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecParams {
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
}

/// The captured result of an `exec`. `stdout` is retained as display text for
/// existing callers; `stdout_b64` is the authoritative, byte-exact stream for
/// protocols such as Git metadata. Stderr is redacted with the core secret
/// scrubber before it leaves the bridge agent. Each stream is capped; its
/// corresponding `*_truncated` flag is true when additional bytes were drained
/// and discarded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub stdout: String,
    /// Exact stdout bytes, base64 encoded in the bridge JSON envelope.
    /// Optional only so old peers deserialize; callers requiring exact bytes
    /// reject a response without it.
    #[serde(default)]
    pub stdout_b64: Option<String>,
    pub stderr: String,
    pub exit: i32,
    #[serde(default)]
    pub stdout_truncated: bool,
    #[serde(default)]
    pub stderr_truncated: bool,
}

impl ExecResult {
    /// Return exact stdout bytes, rejecting old peers and malformed encoding.
    pub fn stdout_bytes(&self) -> Result<Vec<u8>> {
        let encoded = self
            .stdout_b64
            .as_deref()
            .context("bridge response is missing byte-exact stdout")?;
        let max_encoded = MAX_CAPTURE_BYTES.div_ceil(3) * 4;
        anyhow::ensure!(
            encoded.len() <= max_encoded,
            "bridge response byte-exact stdout exceeds the capture limit"
        );
        let bytes = B64
            .decode(encoded)
            .context("bridge response has malformed base64 stdout")?;
        anyhow::ensure!(
            bytes.len() <= MAX_CAPTURE_BYTES,
            "bridge response byte-exact stdout exceeds the capture limit"
        );
        Ok(bytes)
    }
}

/// A filesystem change streamed from an `fs.watch` subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsEvent {
    pub paths: Vec<String>,
    /// Coarse kind: `"create"` | `"modify"` | `"remove"`.
    pub kind: String,
}

/// Params for `exec.batch`: run each argv (with the shared `env`) and return all
/// results in order. Each argv is self-contained (`git -C <path> …`), so no
/// per-command cwd is carried.
#[derive(Serialize, Deserialize)]
struct BatchParams {
    cmds: Vec<Vec<String>>,
    #[serde(default)]
    env: Vec<(String, String)>,
    /// Total wall-clock budget for the whole batch: how long the client will
    /// wait for the response. Absent from older clients, which always waited
    /// the default read timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deadline_ms: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct WatchParams {
    path: String,
    watch_id: u64,
}
/// Params for `fs.unwatch`: stop the watcher registered under `watch_id`.
#[derive(Serialize, Deserialize)]
struct UnwatchParams {
    watch_id: u64,
}
#[derive(Serialize, Deserialize)]
struct ReadParams {
    path: String,
    offset: u64,
    length: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CancellableExecParams {
    argv: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    env: Vec<(String, String)>,
    timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CancelExecParams {
    request_id: u64,
}

/// Terminal state of an opt-in bridge read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "result", rename_all = "snake_case")]
pub enum CancellableExecOutcome {
    Completed(ExecResult),
    TimedOut,
    Truncated,
    Canceled,
    Unavailable,
}

#[derive(Debug, Default)]
struct BridgeCancelState {
    request_id: AtomicU64,
    canceled: AtomicBool,
}

/// Request-scoped cancellation signal for [`BridgeClient::exec_read_cancellable`].
#[derive(Debug, Clone, Default)]
pub struct BridgeCancelHandle(Arc<BridgeCancelState>);

impl BridgeCancelHandle {
    /// Request cancellation of the associated bridge read.
    pub fn cancel(&self) {
        self.0.canceled.store(true, Ordering::Release);
    }
}
/// One bounded byte range read from the filesystem owned by this bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsChunk {
    pub offset: u64,
    pub total_len: u64,
    /// Change hint for this opened file; not a unique file or placement id.
    pub modified_ns: Option<u128>,
    pub bytes: Vec<u8>,
}
#[derive(Serialize, Deserialize)]
struct ProcParams {
    paths: Vec<String>,
}
#[derive(Serialize, Deserialize)]
struct ProcResult {
    jiffies: BTreeMap<String, u64>,
}
/// The params of an `fs.event` server→client notification.
#[derive(Serialize, Deserialize)]
struct FsEventNote {
    watch_id: u64,
    paths: Vec<String>,
    kind: String,
}

const FS_EVENT_WINDOW: Duration = Duration::from_millis(500);
const MAX_FS_EVENT_PATHS: usize = 256;
const MAX_FS_EVENT_PATH_BYTES: usize = 64 * 1024;
/// One `fs.read` reply is small enough for a browser range request and bounded
/// even when a caller asks for more.
pub const MAX_FS_READ_BYTES: usize = 64 * 1024;

#[derive(Default)]
struct PendingFsEvent {
    paths: BTreeSet<String>,
    path_bytes: usize,
    kind: String,
    mixed_kinds: bool,
}

/// Leading + trailing edge coalescer for one filesystem watcher.
///
/// The first event is emitted immediately. Events within its 500 ms window are
/// merged into one trailing note, with bounded path storage.
#[derive(Default)]
struct FsCoalescer {
    last_emit: Option<Instant>,
    pending: Option<PendingFsEvent>,
}

impl FsCoalescer {
    fn observe(&mut self, now: Instant, kind: &str, paths: &[String]) -> Option<FsEventNote> {
        if self
            .last_emit
            .is_none_or(|last| now.saturating_duration_since(last) >= FS_EVENT_WINDOW)
        {
            if self.pending.is_some() {
                self.merge_pending(kind, paths);
                return self.flush_due(now);
            }
            self.last_emit = Some(now);
            return Some(FsEventNote {
                watch_id: 0,
                paths: bounded_unique_paths(paths),
                kind: kind.to_owned(),
            });
        }

        self.merge_pending(kind, paths);
        None
    }

    fn merge_pending(&mut self, kind: &str, paths: &[String]) {
        let pending = self.pending.get_or_insert_with(|| PendingFsEvent {
            kind: kind.to_owned(),
            ..PendingFsEvent::default()
        });
        if pending.kind != kind {
            pending.mixed_kinds = true;
            pending.kind = "modify".to_owned();
        }
        for path in paths {
            if pending.paths.contains(path) {
                continue;
            }
            let added_bytes = path.len();
            if pending.paths.len() >= MAX_FS_EVENT_PATHS
                || pending.path_bytes.saturating_add(added_bytes) > MAX_FS_EVENT_PATH_BYTES
            {
                continue;
            }
            pending.path_bytes += added_bytes;
            pending.paths.insert(path.clone());
        }
    }

    fn flush_due(&mut self, now: Instant) -> Option<FsEventNote> {
        let deadline = self.next_deadline()?;
        if now < deadline {
            return None;
        }
        let pending = self.pending.take()?;
        self.last_emit = Some(now);
        Some(FsEventNote {
            watch_id: 0,
            paths: pending.paths.into_iter().collect(),
            kind: if pending.mixed_kinds {
                "modify".to_owned()
            } else {
                pending.kind
            },
        })
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.pending
            .as_ref()
            .and(self.last_emit)
            .and_then(|last| last.checked_add(FS_EVENT_WINDOW))
    }
}

fn bounded_unique_paths(paths: &[String]) -> Vec<String> {
    let mut unique = BTreeSet::new();
    let mut bytes: usize = 0;
    for path in paths {
        if unique.contains(path) {
            continue;
        }
        if unique.len() >= MAX_FS_EVENT_PATHS
            || bytes.saturating_add(path.len()) > MAX_FS_EVENT_PATH_BYTES
        {
            continue;
        }
        bytes += path.len();
        unique.insert(path.clone());
    }
    unique.into_iter().collect()
}

// --- streaming process channel (proc.spawn) -------------------------------
// A long-lived child in the env with bidirectional stdio over the bridge — the
// shared primitive for a remote LSP server (lsp-forward) and an interactive pane
// (drop the provider CLI). Distinct from `exec` (one-shot, buffered): here output
// streams as `proc.out` notifications and the client feeds stdin via `proc.stdin`.
// Binary-safe: payloads are base64 (LSP is UTF-8, but a PTY is arbitrary bytes).

#[derive(Serialize, Deserialize)]
struct SpawnParams {
    chan: u64,
    argv: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    env: Vec<(String, String)>,
}
#[derive(Serialize, Deserialize)]
struct ChanData {
    chan: u64,
    /// base64-encoded bytes.
    data: String,
}
#[derive(Serialize, Deserialize)]
struct ChanRef {
    chan: u64,
}
/// `proc.out` server→client notification: a chunk of the child's stdout/stderr.
#[derive(Serialize, Deserialize)]
struct ProcOutNote {
    chan: u64,
    /// `"stdout"` | `"stderr"`.
    stream: String,
    data: String,
}
/// `proc.exit` server→client notification: the child terminated with `code`.
#[derive(Serialize, Deserialize)]
struct ProcExitNote {
    chan: u64,
    code: i32,
}

/// Server→client notification envelope, serialized directly without an
/// intermediate `serde_json::Value` tree.
#[derive(Serialize)]
struct Notification<T> {
    method: &'static str,
    params: T,
}

/// Borrowing form of `ProcOutNote` for the per-chunk relay path.
#[derive(Serialize)]
struct ProcOutEmit<'a> {
    chan: u64,
    stream: &'static str,
    data: &'a str,
}

/// An event from a streaming process channel ([`BridgeClient::spawn_proc`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcEvent {
    /// A chunk of output. `stream` is `"stdout"` or `"stderr"`; `data` is raw bytes.
    Out { stream: String, data: Vec<u8> },
    /// The process exited with this code (`-1` if killed/unknown).
    Exit { code: i32 },
}

#[derive(Debug, Serialize, Deserialize)]
struct Request {
    id: u64,
    method: String,
    /// Defaulted so a request without `params` still reaches its handler and
    /// gets an id-correlated error instead of being dropped (host would wait
    /// out the full RPC deadline).
    #[serde(default)]
    params: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize)]
struct Response {
    id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ok: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    err: Option<String>,
}

/// The client's outgoing form of [`Request`]: the same wire envelope, but
/// borrowing the method and serializing typed params in place, so a request's
/// argv/env/batch commands are written straight into the frame instead of
/// being copied into an intermediate `serde_json::Value` first.
#[derive(Serialize)]
struct RequestRef<'a, P: Serialize> {
    id: u64,
    method: &'a str,
    params: &'a P,
}

/// Serialize one request envelope directly from its typed params.
fn encode_request(id: u64, method: &str, params: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(&RequestRef { id, method, params })?)
}

#[derive(Serialize)]
struct TypedResponse<T> {
    id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    ok: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    err: Option<String>,
}

type Pending = Arc<Mutex<HashMap<u64, Sender<std::result::Result<serde_json::Value, String>>>>>;
/// Active bounded `fs.watch` subscriptions: watch_id → the channel delivering events.
type Subs = Arc<Mutex<HashMap<u64, SyncSender<FsEvent>>>>;
/// Active streaming-process channels: chan → the channel delivering its events.
type Procs = Arc<Mutex<HashMap<u64, SyncSender<ProcEvent>>>>;
type DroppedWatches = Arc<(Mutex<Vec<u64>>, std::sync::Condvar)>;

/// A live `fs.watch` subscription ([`BridgeClient::watch`]). Derefs to the
/// event [`Receiver`]. Dropping it unsubscribes locally at once and frees the
/// agent's watcher slot (`fs.unwatch`) through the connection's release worker,
/// without doing transport I/O in `Drop`.
pub struct FsWatch {
    rx: Receiver<FsEvent>,
    watch_id: u64,
    subs: Subs,
    dropped: DroppedWatches,
}

impl std::fmt::Debug for FsWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FsWatch")
            .field("watch_id", &self.watch_id)
            .finish_non_exhaustive()
    }
}

impl std::ops::Deref for FsWatch {
    type Target = Receiver<FsEvent>;

    fn deref(&self) -> &Receiver<FsEvent> {
        &self.rx
    }
}

impl Drop for FsWatch {
    fn drop(&mut self) {
        self.subs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.watch_id);
        self.dropped
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(self.watch_id);
        self.dropped.1.notify_one();
    }
}

/// The host side of the bridge: spawn-over-transport happens by the caller (it
/// hands us the connected stream's reader+writer), then `exec()` issues blocking
/// RPCs correlated by id. Cloneable handles share one connection via `Arc`.
pub struct BridgeClient {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    next_id: Arc<AtomicU64>,
    pending: Pending,
    /// RPC deadline for the default/write path (fetch/push/pull run long).
    timeout: Duration,
    /// Shorter deadline for interactive read-only ops (glyph fan-out, status).
    read_timeout: Duration,
    /// Set once by the reader loop when the stream closes (see `reader_loop`
    /// teardown). Read/written **only under the `pending` lock** so a `call`
    /// registering a waiter and the reader draining-on-close are serialized: a
    /// call either inserts before the drain (woken fast by it) or observes
    /// `closed` afterwards and errors immediately — never orphaned until the
    /// deadline. (Prior bug: a call that registered *after* the reader had
    /// already torn down blocked the full RPC timeout.)
    closed: Arc<AtomicBool>,
    /// The reader thread, owned so [`BridgeClient::close`] can prove it ended.
    reader: Mutex<Option<std::thread::JoinHandle<()>>>,
    subs: Subs,
    next_watch: AtomicU64,
    /// watch_ids whose [`FsWatch`] was dropped; the release worker sends their
    /// `fs.unwatch` requests, while the watch gate orders them before new watches.
    dropped_watches: DroppedWatches,
    watch_gate: Arc<Mutex<()>>,
    procs: Procs,
    next_chan: AtomicU64,
    /// The spawned agent process, owned so it's killed when the client drops
    /// (subprocess transports). `None` for a caller-provided stream (tests).
    child: Mutex<Option<Child>>,
    /// Whether the child was reaped inline by the first `close` (`None` until
    /// a child has been handled), so a repeat `close` reports the truth.
    child_reaped: Mutex<Option<bool>>,
}

/// Resolve a bridge RPC deadline from `var` (seconds), falling back to
/// `default_secs`. A missing/blank/unparseable value uses the default; `0` is
/// treated as the default too (a bridge RPC with no deadline could hang forever).
fn env_timeout(var: &str, default_secs: u64) -> Duration {
    let secs = std::env::var(var)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(default_secs);
    Duration::from_secs(secs)
}

impl BridgeClient {
    /// Whether this peer can prove cleanup for descendants that escape the
    /// command's initial process group. Current peers only supervise that
    /// group, so panel reads must remain unavailable.
    pub fn supports_verified_panel_process_tree_cleanup(&self) -> bool {
        false
    }

    /// Build a client over an already-connected duplex stream (the transport's
    /// reader and writer halves). For a subprocess transport these are the
    /// child's stdout and stdin; for tests, two ends of a socket/pipe.
    pub fn new(
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
    ) -> std::result::Result<BridgeClient, BridgeError> {
        Self::build(reader, writer, None, spawn_reader_thread)
    }

    /// Spawn `cmd` (e.g. `ssh host thegn --bridge`, `sprite exec … thegn
    /// --bridge`, or `thegn --bridge` locally) and talk to it over its stdio.
    /// The child is owned and killed on drop / [`close`](Self::close).
    pub fn spawn(cmd: Command) -> Result<BridgeClient> {
        Ok(Self::spawn_typed(cmd)?)
    }

    fn spawn_typed(mut cmd: Command) -> std::result::Result<BridgeClient, BridgeError> {
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = cmd.spawn().map_err(BridgeError::Spawn)?;
        let (Some(stdout), Some(stdin)) = (child.stdout.take(), child.stdin.take()) else {
            reap_child(child, Duration::from_millis(500));
            return Err(BridgeError::MissingStdio);
        };
        Self::build(stdout, stdin, Some(child), spawn_reader_thread)
    }

    /// `spawner` creates the reader thread (a seam so thread-creation failure is
    /// testable). On failure any owned child is killed and reaped (bounded)
    /// before the typed error is returned.
    fn build(
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
        child: Option<Child>,
        spawner: ReaderSpawner,
    ) -> std::result::Result<BridgeClient, BridgeError> {
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let subs: Subs = Arc::new(Mutex::new(HashMap::new()));
        let procs: Procs = Arc::new(Mutex::new(HashMap::new()));
        let closed: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
        let reader_pending = pending.clone();
        let reader_subs = subs.clone();
        let reader_procs = procs.clone();
        let reader_closed = closed.clone();
        let handle = match spawner(Box::new(move || {
            reader_loop(
                reader,
                reader_pending,
                reader_subs,
                reader_procs,
                reader_closed,
            )
        })) {
            Ok(h) => h,
            Err(e) => {
                if let Some(c) = child {
                    reap_child(c, CLOSE_DEADLINE);
                }
                return Err(BridgeError::ReaderThread(e));
            }
        };
        let writer = Arc::new(Mutex::new(Box::new(writer) as Box<dyn Write + Send>));
        let next_id = Arc::new(AtomicU64::new(1));
        let dropped_watches: DroppedWatches = Arc::default();
        let watch_gate = Arc::new(Mutex::new(()));
        let release_dropped = dropped_watches.clone();
        let release_gate = watch_gate.clone();
        let release_writer = writer.clone();
        let release_closed = closed.clone();
        let release_ids = next_id.clone();
        if let Err(error) = thegn_core::thread_name::try_spawn_named("thegn-unwatch", move || {
            watch_release_loop(
                release_dropped,
                release_gate,
                release_writer,
                release_ids,
                release_closed,
            )
        }) {
            fail_all(&pending, &subs, &procs, &closed);
            return Err(BridgeError::ReaderThread(error));
        }
        Ok(BridgeClient {
            writer,
            next_id,
            pending,
            timeout: env_timeout("THEGN_BRIDGE_TIMEOUT_SECS", 120),
            read_timeout: env_timeout("THEGN_BRIDGE_READ_TIMEOUT_SECS", 20),
            closed,
            reader: Mutex::new(Some(handle)),
            subs,
            next_watch: AtomicU64::new(1),
            dropped_watches,
            watch_gate,
            procs,
            next_chan: AtomicU64::new(1),
            child: Mutex::new(child),
            child_reaped: Mutex::new(None),
        })
    }

    /// Idempotent, bounded explicit close. Fails every pending call, closes
    /// every subscription, drops the client's write half (which sends EOF
    /// only if that half is the last handle on the transport — not for a
    /// duplicated socket), kills the owned child and waits for it and the reader thread up
    /// to `deadline` in total. Never blocks past `deadline` (plus one poll
    /// tick); a repeat call after completion returns immediately.
    pub fn close(&self, deadline: Duration) -> CloseReport {
        let end = Instant::now() + deadline;
        fail_all(&self.pending, &self.subs, &self.procs, &self.closed);
        self.dropped_watches.1.notify_all();
        self.shut_writer();
        let handle = self.reader.lock().ok().and_then(|mut g| g.take());
        let reader_finished = match handle {
            None => true,
            Some(h) => {
                while !h.is_finished() && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(2));
                }
                if h.is_finished() {
                    let _ = h.join(); // best-effort: a panicked reader has nothing more to report
                    true
                } else {
                    // Still blocked in a read: keep ownership so a later close
                    // (or the lifecycle owner) can observe completion.
                    if let Ok(mut g) = self.reader.lock() {
                        *g = Some(h);
                    }
                    false
                }
            }
        };
        // Let the agent's EOF handler finish request cleanup before the
        // subprocess fallback can kill it. If the reader is still blocked at
        // the caller's deadline, reap_child provides the bounded last resort.
        let taken = self.child.lock().ok().and_then(|mut g| g.take());
        let child_reaped = {
            let mut outcome = self
                .child_reaped
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(c) = taken {
                *outcome = Some(reap_child(c, end.saturating_duration_since(Instant::now())));
            }
            outcome.unwrap_or(true)
        };
        CloseReport {
            reader_finished,
            child_reaped,
        }
    }

    /// Drop the transport's write half without ever blocking on a wedged writer.
    fn shut_writer(&self) {
        if let Ok(mut w) = self.writer.try_lock() {
            *w = Box::new(std::io::sink());
        }
    }

    fn call(&self, method: &str, params: impl Serialize) -> Result<serde_json::Value> {
        self.call_within(method, params, self.timeout)
    }

    /// [`call`](Self::call) with an explicit RPC deadline. Interactive read-only
    /// ops (the sidebar glyph fan-out, `git status`/`rev-list` reads) pass the
    /// shorter `read_timeout` so a stalled remote can't freeze a panel poll for
    /// two minutes; network writes (fetch/push/pull via `run_w`) keep the long
    /// default because a large fetch legitimately runs for a while.
    fn call_within(
        &self,
        method: &str,
        params: impl Serialize,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        warn_if_on_loop_thread(method);
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        // Encode before registering the waiter, so params that fail to
        // serialize leave no pending entry behind.
        let req = encode_request(id, method, &params)?;
        drop(params);
        let (tx, rx) = channel();
        {
            // Register the waiter under the same lock the reader's close-teardown
            // holds, and bail if the stream already closed — otherwise a call
            // that lands after teardown would wait out the full RPC deadline for
            // a response that can never come.
            let mut p = self.pending.lock().unwrap();
            if self.closed.load(Ordering::SeqCst) {
                bail!("bridge connection closed");
            }
            p.insert(id, tx);
        }
        {
            let mut w = self.writer.lock().unwrap();
            if let Err(e) = w.write_all(&framing::encode(&req)).and_then(|_| w.flush()) {
                self.pending.lock().unwrap().remove(&id);
                bail!("bridge write failed: {e}");
            }
        }
        match rx.recv_timeout(timeout) {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(anyhow!("bridge: {e}")),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(anyhow!("bridge: timed out waiting for {method}"))
            }
        }
    }

    /// Run a command in the env and return its captured output. Uses the long
    /// default RPC timeout — the write path (`run_w`: fetch/push/pull) rides this,
    /// and those can legitimately run for a while.
    pub fn exec(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        env: &[(String, String)],
    ) -> Result<ExecResult> {
        self.exec_within(argv, cwd, env, self.timeout)
    }

    /// [`exec`](Self::exec) bounded by the shorter interactive `read_timeout`, for
    /// read-only git ops on the panel-poll path where a stalled remote must not
    /// wedge the UI for the full write deadline.
    pub fn exec_read(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        env: &[(String, String)],
    ) -> Result<ExecResult> {
        self.exec_within(argv, cwd, env, self.read_timeout)
    }

    /// Run an opt-in read whose cancellation and process cleanup are
    /// acknowledged by the remote bridge. Older agents report `Unavailable`.
    pub fn exec_read_cancellable(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        env: &[(String, String)],
        cancel: &BridgeCancelHandle,
    ) -> Result<CancellableExecOutcome> {
        self.exec_read_cancellable_while(argv, cwd, env, cancel, || {
            cancel.0.canceled.load(Ordering::Acquire)
        })
    }

    /// Run an acknowledged cancellable read while polling a shared owner flag.
    /// The bridge request still owns its own request-scoped handle, so each
    /// command in a multi-command operation can use the same caller flag.
    pub fn exec_read_cancellable_while(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        env: &[(String, String)],
        cancel: &BridgeCancelHandle,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<CancellableExecOutcome> {
        self.exec_read_cancellable_while_with_limits(
            argv,
            cwd,
            env,
            cancel,
            self.read_timeout,
            MAX_CAPTURE_BYTES,
            is_cancelled,
        )
    }

    /// Run an acknowledged read under caller limits, capped by bridge limits.
    #[allow(clippy::too_many_arguments)]
    pub fn exec_read_cancellable_while_with_limits(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        env: &[(String, String)],
        cancel: &BridgeCancelHandle,
        caller_timeout: Duration,
        stdout_cap: usize,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<CancellableExecOutcome> {
        let timeout = caller_timeout
            .min(self.read_timeout)
            .min(MAX_CANCELLABLE_READ_TIMEOUT);
        if timeout.is_zero() {
            return Ok(CancellableExecOutcome::TimedOut);
        }
        let stdout_cap = stdout_cap.min(MAX_CAPTURE_BYTES);
        let params = CancellableExecParams {
            argv: argv.iter().map(|value| (*value).to_owned()).collect(),
            cwd: cwd.map(str::to_owned),
            env: env.to_vec(),
            timeout_ms: timeout.as_millis().min(u64::MAX as u128) as u64,
        };
        let request_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        cancel
            .0
            .request_id
            .compare_exchange(0, request_id, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| anyhow!("bridge cancellation handle is already bound to a request"))?;
        let (tx, rx) = channel();
        {
            let mut pending = self.pending.lock().unwrap();
            if self.closed.load(Ordering::SeqCst) {
                bail!("bridge connection closed");
            }
            pending.insert(request_id, tx);
        }
        let request = match encode_request(request_id, "exec.read.cancellable", &params) {
            Ok(request) => request,
            Err(error) => {
                self.pending.lock().unwrap().remove(&request_id);
                return Err(error);
            }
        };
        drop(params);
        let write_result = {
            let mut writer = self.writer.lock().unwrap();
            writer
                .write_all(&framing::encode(&request))
                .and_then(|_| writer.flush())
        };
        if let Err(error) = write_result {
            self.pending.lock().unwrap().remove(&request_id);
            bail!("bridge write failed: {error}");
        }

        let deadline = Instant::now() + MAX_QUEUED_WAIT + timeout + CANCELLABLE_CLEANUP_BOUND;
        let mut cancel_sent = false;
        loop {
            if is_cancelled() && !cancel_sent {
                cancel.cancel();
                if let Err(error) = self.send_exec_cancel(request_id) {
                    self.pending.lock().unwrap().remove(&request_id);
                    return Err(error);
                }
                cancel_sent = true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.pending.lock().unwrap().remove(&request_id);
                bail!("bridge: cleanup acknowledgement timed out");
            }
            match rx.recv_timeout(left.min(Duration::from_millis(20))) {
                Ok(Ok(value)) => {
                    let outcome = serde_json::from_value::<CancellableExecOutcome>(value)
                        .context("decode cancellable bridge read result")?;
                    return match outcome {
                        CancellableExecOutcome::Completed(result) => {
                            if result.stdout_bytes()?.len() > stdout_cap {
                                Ok(CancellableExecOutcome::Truncated)
                            } else {
                                Ok(CancellableExecOutcome::Completed(result))
                            }
                        }
                        other => Ok(other),
                    };
                }
                Ok(Err(error)) if error.contains("unknown method") => {
                    return Ok(CancellableExecOutcome::Unavailable);
                }
                Ok(Err(error)) => bail!("bridge: {error}"),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("bridge connection closed before cleanup acknowledgement")
                }
            }
        }
    }

    fn send_exec_cancel(&self, request_id: u64) -> Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let request = encode_request(id, "exec.cancel", &CancelExecParams { request_id })?;
        let mut writer = self.writer.lock().unwrap();
        writer
            .write_all(&framing::encode(&request))
            .and_then(|_| writer.flush())
            .context("send bridge cancellation")
    }

    fn exec_within(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        env: &[(String, String)],
        timeout: Duration,
    ) -> Result<ExecResult> {
        let params = ExecParams {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: cwd.map(str::to_string),
            env: env.to_vec(),
        };
        let result: ExecResult =
            serde_json::from_value(self.call_within("exec", params, timeout)?)?;
        if result.stdout_truncated || result.stderr_truncated {
            let argv0 = argv.first().copied().unwrap_or("<empty argv>");
            bail!("bridge: {argv0} output exceeded the {MAX_CAPTURE_BYTES}-byte capture limit");
        }
        Ok(result)
    }

    /// Register and verify one exact remote Git worktree on this authenticated
    /// bridge connection. The bridge retains the mutation lock until release
    /// or connection teardown; this RPC never accepts arbitrary Git commands.
    pub fn acquire_git_owner(&self, worktree: &str) -> Result<Registration> {
        let params = git_owner::AcquireParams {
            worktree: worktree.to_owned(),
        };
        Ok(serde_json::from_value(
            self.call("git.owner.acquire", params)?,
        )?)
    }

    pub fn verify_git_owner(&self, capability: &str) -> Result<Registration> {
        let params = git_owner::VerifyParams {
            capability: git_owner::GitOwnerCapability::from_token(capability)?,
        };
        Ok(serde_json::from_value(
            self.call("git.owner.verify", params)?,
        )?)
    }

    pub fn release_git_owner(&self, capability: &str) -> Result<()> {
        let params = git_owner::VerifyParams {
            capability: git_owner::GitOwnerCapability::from_token(capability)?,
        };
        let _: serde_json::Value = self.call("git.owner.release", params)?;
        Ok(())
    }

    /// Run several commands in the env in **one** round-trip, returning each one's
    /// captured output in order. Semantically N sequential [`exec`](Self::exec)s
    /// (same shared `env`, no per-command cwd — pass `git -C <path> …` argv), but a
    /// single RPC — collapses the per-worktree git fan-out (status + ahead/behind +
    /// branch) from three hops to one over the persistent connection.
    pub fn exec_batch(
        &self,
        cmds: &[Vec<String>],
        env: &[(String, String)],
    ) -> Result<Vec<ExecResult>> {
        let params = BatchParams {
            cmds: cmds.to_vec(),
            env: env.to_vec(),
            deadline_ms: Some(u64::try_from(self.read_timeout.as_millis()).unwrap_or(u64::MAX)),
        };
        // Read-only glyph fan-out — bound by the shorter interactive deadline.
        let mut results: Vec<ExecResult> =
            serde_json::from_value(self.call_within("exec.batch", params, self.read_timeout)?)?;
        anyhow::ensure!(
            results.len() == cmds.len(),
            "bridge exec.batch returned {} results for {} commands",
            results.len(),
            cmds.len()
        );
        for result in &mut results {
            anyhow::ensure!(
                !result.stdout_truncated && !result.stderr_truncated,
                "bridge exec.batch output exceeded the {MAX_CAPTURE_BYTES}-byte capture limit"
            );
            match result.stdout_bytes().and_then(|bytes| {
                String::from_utf8(bytes).context("bridge stdout is not valid UTF-8")
            }) {
                Ok(stdout) => result.stdout = stdout,
                Err(error) => return Err(error.context("decode bridge exec.batch stdout")),
            }
        }
        Ok(results)
    }

    /// Sum of CPU jiffies per path for processes in the env whose cwd is under it
    /// (feeds the activity FSM with the *env's* processes). Runs on the recurring
    /// hydration/activity poll — a read-only interactive op — so it's bound by the
    /// shorter `read_timeout`: a stalled remote must freeze the sidebar refresh for
    /// the read deadline, not the full 120s write deadline.
    pub fn proc_list(&self, paths: &[String]) -> Result<BTreeMap<String, u64>> {
        let params = ProcParams {
            paths: paths.to_vec(),
        };
        let r: ProcResult =
            serde_json::from_value(self.call_within("proc.list", params, self.read_timeout)?)?;
        Ok(r.jiffies)
    }

    /// Subscribe to filesystem changes under `path` in the env. The agent streams
    /// `fs.event` notifications; they arrive on the returned watch until it is
    /// dropped or the client (and thus the connection) drops.
    pub fn watch(&self, path: &str) -> Result<FsWatch> {
        let _gate = self
            .watch_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.release_dropped_watches();
        let (tx, rx) = sync_channel(FS_EVENT_DEPTH);
        let watch_id = self.next_watch.fetch_add(1, Ordering::SeqCst);
        // Register before the request so an immediate event can't race the insert.
        self.subs.lock().unwrap().insert(watch_id, tx);
        let params = serde_json::json!({ "path": path, "watch_id": watch_id });
        if let Err(e) = self.call("fs.watch", params) {
            self.subs.lock().unwrap().remove(&watch_id);
            self.queue_unwatch(watch_id);
            return Err(e);
        }
        Ok(FsWatch {
            rx,
            watch_id,
            subs: self.subs.clone(),
            dropped: self.dropped_watches.clone(),
        })
    }

    /// Send `fs.unwatch` for every watch dropped since the last call, freeing
    /// the agent's per-connection watcher slots. Best-effort: an agent without
    /// `fs.unwatch` keeps the watcher until the connection ends, as before.
    fn release_dropped_watches(&self) {
        let dropped = std::mem::take(
            &mut *self
                .dropped_watches
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        for watch_id in dropped {
            self.write_unwatch(watch_id);
        }
    }

    fn queue_unwatch(&self, watch_id: u64) {
        self.dropped_watches
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(watch_id);
        self.dropped_watches.1.notify_one();
    }

    fn write_unwatch(&self, watch_id: u64) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let request = Request {
            id,
            method: "fs.unwatch".to_string(),
            params: serde_json::json!({ "watch_id": watch_id }),
        };
        let Ok(payload) = serde_json::to_string(&request) else {
            return;
        };
        if let Ok(mut writer) = self.writer.lock()
            && let Err(error) = writer
                .write_all(&framing::encode(&payload))
                .and_then(|()| writer.flush())
        {
            tracing::debug!(target: "thegn::bridge", watch_id, %error, "fs.unwatch write failed");
        }
    }

    /// Read one byte range from the exact filesystem served by this bridge.
    /// A disconnected bridge errors; callers must not retry against a local
    /// path with the same spelling. The response includes the opened file's
    /// length and modification timestamp as a change hint; the timestamp is
    /// not a unique file identity.
    pub fn read_range(&self, path: &str, offset: u64, length: usize) -> Result<FsChunk> {
        if length == 0 || length > MAX_FS_READ_BYTES {
            bail!("bridge fs.read range must be between 1 and {MAX_FS_READ_BYTES} bytes");
        }
        let params = ReadParams {
            path: path.to_string(),
            offset,
            length,
        };
        serde_json::from_value(self.call_within("fs.read", params, self.read_timeout)?)
            .context("decode bridge fs.read result")
    }

    /// Spawn a long-lived process in the env with streaming stdio — the
    /// foundation for a forwarded LSP server and an interactive pane. Returns the
    /// channel id and a receiver of [`ProcEvent`]s (output chunks + exit); feed
    /// its stdin with [`proc_stdin`](Self::proc_stdin), end it with
    /// [`proc_kill`](Self::proc_kill). Events flow until the process exits or the
    /// connection drops. The output backlog is bounded; `Disconnected` without
    /// an `Exit` means output or terminal capacity overflowed, and the caller
    /// should stop the remote process with [`proc_kill`](Self::proc_kill).
    pub fn spawn_proc(
        &self,
        argv: &[&str],
        cwd: Option<&str>,
        env: &[(String, String)],
    ) -> Result<(u64, Receiver<ProcEvent>)> {
        let (tx, rx) = sync_channel(PROC_EVENT_DEPTH);
        let chan = self.next_chan.fetch_add(1, Ordering::SeqCst);
        // Register before the request so early output can't race the insert.
        self.procs.lock().unwrap().insert(chan, tx);
        let params = SpawnParams {
            chan,
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: cwd.map(str::to_string),
            env: env.to_vec(),
        };
        if let Err(e) = self.call("proc.spawn", params) {
            self.procs.lock().unwrap().remove(&chan);
            return Err(e);
        }
        Ok((chan, rx))
    }

    /// Write bytes to a streaming process's stdin.
    pub fn proc_stdin(&self, chan: u64, data: &[u8]) -> Result<()> {
        let params = ChanData {
            chan,
            data: B64.encode(data),
        };
        self.call("proc.stdin", params)?;
        Ok(())
    }

    /// Terminate a streaming process tree and report how it ended. The server
    /// writes the channel's terminal `proc.exit` before this response, so the
    /// subscriber is dropped only after the exit event was delivered (or when
    /// the request itself failed to confirm).
    pub fn proc_kill(&self, chan: u64) -> Result<ProcKillOutcome> {
        let params = ChanRef { chan };
        let result = self.call("proc.kill", params)?;
        let outcome: ProcKillOutcome =
            serde_json::from_value(result).context("decode proc.kill outcome")?;
        if outcome != ProcKillOutcome::Timeout {
            self.procs.lock().unwrap().remove(&chan);
        }
        Ok(outcome)
    }
}

impl Drop for BridgeClient {
    /// Never blocks: fails waiters, closes the write half, kills the child and
    /// reaps it with a single non-blocking check (a bounded background reaper
    /// finishes the job if it has not exited yet). The reader thread ends on
    /// the resulting EOF; use [`BridgeClient::close`] to wait for it.
    fn drop(&mut self) {
        fail_all(&self.pending, &self.subs, &self.procs, &self.closed);
        self.dropped_watches.1.notify_all();
        self.shut_writer();
        if let Ok(mut guard) = self.child.lock()
            && let Some(c) = guard.take()
        {
            reap_child(c, Duration::ZERO);
        }
        if let Ok(mut g) = self.reader.lock()
            && let Some(h) = g.take()
            && h.is_finished()
        {
            let _ = h.join(); // best-effort: finished reader, nothing to report
        }
    }
}

/// Default bound for teardown on construction failure.
const CLOSE_DEADLINE: Duration = Duration::from_secs(2);

/// Typed failure to construct a [`BridgeClient`].
#[derive(Debug)]
pub enum BridgeError {
    /// The transport child could not be spawned.
    Spawn(std::io::Error),
    /// The spawned child did not expose piped stdin/stdout.
    MissingStdio,
    /// The reader thread could not be created (resource pressure).
    ReaderThread(std::io::Error),
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "spawn bridge agent: {e}"),
            Self::MissingStdio => write!(f, "bridge agent: stdio not piped"),
            Self::ReaderThread(e) => write!(f, "spawn bridge reader thread: {e}"),
        }
    }
}

impl std::error::Error for BridgeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn(e) | Self::ReaderThread(e) => Some(e),
            Self::MissingStdio => None,
        }
    }
}

/// What [`BridgeClient::close`] proved within its deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloseReport {
    pub reader_finished: bool,
    pub child_reaped: bool,
}

type ReaderSpawner = fn(Box<dyn FnOnce() + Send>) -> std::io::Result<std::thread::JoinHandle<()>>;

fn spawn_reader_thread(
    f: Box<dyn FnOnce() + Send>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    thegn_core::thread_name::try_spawn_named("thegn-br-read", f)
}

fn watch_release_loop(
    dropped: DroppedWatches,
    gate: Arc<Mutex<()>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    next_id: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
) {
    loop {
        let (queue, changed) = (&dropped.0, &dropped.1);
        {
            let pending = queue.lock().unwrap_or_else(PoisonError::into_inner);
            if pending.is_empty() && !closed.load(Ordering::Acquire) {
                let (pending, _) = changed
                    .wait_timeout(pending, Duration::from_millis(100))
                    .unwrap_or_else(PoisonError::into_inner);
                drop(pending);
            }
        }
        if closed.load(Ordering::Acquire) {
            return;
        }
        let _gate = gate.lock().unwrap_or_else(PoisonError::into_inner);
        let ids = std::mem::take(&mut *queue.lock().unwrap_or_else(PoisonError::into_inner));
        for watch_id in ids {
            write_unwatch_frame(&writer, &next_id, watch_id);
        }
    }
}

fn write_unwatch_frame(
    writer: &Arc<Mutex<Box<dyn Write + Send>>>,
    next_id: &AtomicU64,
    watch_id: u64,
) {
    let request = Request {
        id: next_id.fetch_add(1, Ordering::SeqCst),
        method: "fs.unwatch".to_string(),
        params: serde_json::json!({ "watch_id": watch_id }),
    };
    let Ok(payload) = serde_json::to_string(&request) else {
        return;
    };
    if let Ok(mut writer) = writer.lock()
        && let Err(error) = writer
            .write_all(&framing::encode(&payload))
            .and_then(|()| writer.flush())
    {
        tracing::debug!(target: "thegn::bridge", watch_id, %error, "fs.unwatch write failed");
    }
}

/// Kill `child` and reap it, waiting up to `deadline`. If it has not exited by
/// then, a short-lived reaper thread finishes the `wait` so no zombie remains
/// (the kill is already sent, so the wait is bounded by the kernel). Returns
/// whether it was reaped inline.
fn reap_child(mut child: Child, deadline: Duration) -> bool {
    let _ = child.kill(); // best-effort: child may already have exited
    let end = Instant::now() + deadline;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(2)),
            Ok(None) | Err(_) => break,
        }
    }
    let spawned = thegn_core::thread_name::try_spawn_named("thegn-br-reap", move || {
        let _ = child.wait(); // best-effort: reap only
    });
    if let Err(e) = spawned {
        tracing::warn!(target: "thegn::bridge", error = %e, "reaper thread unavailable; child may linger");
    }
    false
}

/// Fail every pending call, signal subscribers, and mark the client closed
/// (inside the `pending` lock, serializing with `call_within`).
fn fail_all(pending: &Pending, subs: &Subs, procs: &Procs, closed: &AtomicBool) {
    {
        let mut p = pending.lock().unwrap_or_else(PoisonError::into_inner);
        closed.store(true, Ordering::SeqCst);
        for (_, tx) in p.drain() {
            let _ = tx.send(Err("bridge connection closed".into())); // best-effort: nobody may be listening
        }
    }
    let drained: Vec<_> = procs
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .drain()
        .collect();
    for (chan, tx) in drained {
        deliver_proc_exit(chan, tx, -1);
    }
    // Dropping the Senders disconnects each fs.watch receiver's `recv()`.
    subs.lock().unwrap_or_else(PoisonError::into_inner).clear();
}

/// Deliver a channel's terminal `Exit` without blocking the client reader thread.
/// A full backlog is terminal overflow: disconnect after queued output, so no
/// per-process thread can remain parked waiting for an unread receiver.
fn deliver_proc_exit(chan: u64, tx: SyncSender<ProcEvent>, code: i32) {
    match tx.try_send(ProcEvent::Exit { code }) {
        Ok(()) => {}
        Err(TrySendError::Disconnected(_)) => {
            tracing::debug!(target: "thegn::bridge", chan, "proc.exit subscriber disconnected");
        }
        Err(TrySendError::Full(_)) => {
            tracing::warn!(target: "thegn::bridge", chan, "proc.exit terminal event overflowed the full subscriber backlog");
        }
    }
}

// ---------------------------------------------------------------------------
// Process-global registry: the host registers a live `BridgeClient` per remote
// worktree; `thegn-svc::git`'s `run`/`run_w` consult `for_loc` to route git
// (and gh/cli/mutations) through the bridge instead of a per-op process spawn.
// Local locs never touch the registry (the hot-path fast exit).
// ---------------------------------------------------------------------------

type Registry = Mutex<HashMap<String, Arc<BridgeClient>>>;

fn registry() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The host's event-loop thread id, recorded once at startup by
/// [`note_loop_thread`]. A bridge RPC issued on this thread blocks the compositor
/// on a network/subprocess round-trip — and, before the writer's `try_send` fix,
/// could panic. `None` in tests / non-host callers (the guard is then inert).
static LOOP_THREAD: OnceLock<std::thread::ThreadId> = OnceLock::new();
static LOOP_WARNED: AtomicBool = AtomicBool::new(false);

/// Record the current thread as the event loop so `BridgeClient::call` can flag
/// any bridge RPC issued on it. Called once by the host at startup; a no-op
/// second call is harmless.
pub fn note_loop_thread() {
    let _ = LOOP_THREAD.set(std::thread::current().id()); // best-effort: first set wins, later calls are no-ops
}

/// Whether the caller is running on the event-loop thread recorded by
/// [`note_loop_thread`]. The reusable "am I about to block the compositor?"
/// predicate — blocking I/O seams (bridge RPCs, and future git/DB guards) can
/// `debug_assert!(!is_on_loop_thread())` to catch loop-thread stalls in tests.
/// `false` when no loop thread was recorded (tests / non-host callers).
pub fn is_on_loop_thread() -> bool {
    LOOP_THREAD.get() == Some(&std::thread::current().id())
}

/// Warn (once) if a bridge RPC is being issued on the event-loop thread — the
/// "never block the loop" invariant. Non-fatal: the `try_send` writer keeps this
/// from crashing, but the caller should move the op off-loop (`spawn_blocking`).
fn warn_if_on_loop_thread(method: &str) {
    if is_on_loop_thread() && !LOOP_WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            method,
            "bridge RPC issued on the event-loop thread — this blocks the \
             compositor; move it off-loop (spawn_blocking)",
        );
    }
}

/// The registry key for a loc, or `None` for a local worktree (no bridge).
/// Provider keys on the control prefix (unique per sandbox — it carries the
/// sprite name); ssh keys on host:port:path.
pub fn bridge_key(loc: &GitLoc) -> Option<String> {
    match loc {
        GitLoc::Local(_) => None,
        GitLoc::Provider { control_prefix, .. } => Some(control_prefix.join("\u{1f}")),
        GitLoc::Remote { ssh, path } => Some(format!("ssh:{}:{}:{}", ssh.host, ssh.port, path)),
    }
}

/// Register a live bridge for the loc identified by `key` (from [`bridge_key`]).
pub fn register(key: &str, client: Arc<BridgeClient>) {
    registry().lock().unwrap().insert(key.to_string(), client);
}

/// Remove a worktree's bridge from the process-global registry. This drops **only
/// the registry's** `Arc`; the agent is killed by `BridgeClient::drop` **only if
/// this was the last `Arc`**. Callers that hold a second `Arc` (the host's
/// `BridgeSupervisor` keeps one in its `conns` map) must drop that too — route
/// teardown through the supervisor's disconnect path, not this alone — or the
/// agent keeps running and `is_connected` still reports the stale client alive.
pub fn drop_key(key: &str) {
    registry().lock().unwrap().remove(key);
}

/// The live bridge for a loc, if one is registered. Returns `None` (without
/// locking) for local locs — keeps the common case off the registry mutex.
pub fn for_loc(loc: &GitLoc) -> Option<Arc<BridgeClient>> {
    let key = bridge_key(loc)?;
    registry().lock().unwrap().get(&key).cloned()
}

/// Resolve a remote placement through the existing location registry, then
/// bind its authenticated bridge to Git's canonical registered worktree.
pub fn acquire_git_owner_for_worktree(
    worktree: &Path,
) -> Result<(Arc<BridgeClient>, Registration)> {
    let loc = GitLoc::for_worktree_op(worktree, "remote Git transaction owner")
        .map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        loc.is_remote(),
        "remote Git owner requires a remote placement"
    );
    let bridge = for_loc(&loc)
        .context("remote Git transaction owner requires an authenticated connected bridge")?;
    let expected = loc.path();
    let registration = bridge.acquire_git_owner(&expected)?;
    let capability = registration.capability.as_str().to_owned();
    let result = validate_owner_admission(&bridge, &loc, &expected, &registration, &capability);
    if result.is_err() {
        // Admission acquired the remote lock before the host-side route checks.
        // Do not leave a failed admission holding that lock until disconnect.
        let _ = bridge.release_git_owner(&capability);
    }
    result.map(|()| (bridge, registration))
}

fn validate_owner_admission(
    bridge: &Arc<BridgeClient>,
    loc: &GitLoc,
    expected: &str,
    registration: &Registration,
    capability: &str,
) -> Result<()> {
    ensure_owner_route(expected, registration)?;
    let verified = bridge.verify_git_owner(capability)?;
    ensure_owner_registration(expected, registration, &verified)?;
    anyhow::ensure!(
        for_loc(loc).is_some_and(|current| Arc::ptr_eq(bridge, &current)),
        "authenticated bridge owner changed during transaction admission"
    );
    Ok(())
}

fn ensure_owner_route(expected: &str, registration: &Registration) -> Result<()> {
    anyhow::ensure!(
        registration.worktree == expected,
        "remote Git bridge registered a sibling worktree; refusing transaction owner"
    );
    Ok(())
}

fn ensure_owner_registration(
    expected: &str,
    admitted: &Registration,
    verified: &Registration,
) -> Result<()> {
    ensure_owner_route(expected, admitted)?;
    anyhow::ensure!(
        verified.worktree == expected
            && verified.capability == admitted.capability
            && verified.generation == admitted.generation,
        "remote Git owner registration changed during verification"
    );
    Ok(())
}

fn reader_loop(
    reader: impl Read,
    pending: Pending,
    subs: Subs,
    procs: Procs,
    closed: Arc<AtomicBool>,
) {
    let mut reader = FramedReader::with_limit(reader, HOST_MAX_FRAME_LEN);
    loop {
        let body = match reader.read_message() {
            Ok(Some(body)) => body,
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(target: "thegn::bridge", %error, "closing invalid framed stream");
                break;
            }
        };
        {
            let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&body) else {
                continue;
            };
            // A server→client notification (no `id`): route to its subscriber.
            // Take `params` out of the parsed value instead of cloning large
            // streamed payloads (proc.out base64 chunks can be megabytes).
            enum InboundFrame {
                FsEvent,
                ProcOut,
                ProcExit,
                Response,
            }
            let kind = match v.get("method").and_then(|m| m.as_str()) {
                Some("fs.event") => InboundFrame::FsEvent,
                Some("proc.out") => InboundFrame::ProcOut,
                Some("proc.exit") => InboundFrame::ProcExit,
                _ => InboundFrame::Response,
            };
            match kind {
                InboundFrame::FsEvent => {
                    if let Some(note) = v
                        .as_object_mut()
                        .and_then(|object| object.remove("params"))
                        .and_then(|p| serde_json::from_value::<FsEventNote>(p).ok())
                        && let Some(tx) = subs.lock().unwrap().get(&note.watch_id)
                    {
                        let _ = tx.try_send(FsEvent {
                            // Best-effort and bounded: a full queue already has
                            // a pending wake; a disconnected one was dropped.
                            paths: note.paths,
                            kind: note.kind,
                        });
                    }
                    continue;
                }
                InboundFrame::ProcOut => {
                    if let Some(note) = v
                        .as_object_mut()
                        .and_then(|object| object.remove("params"))
                        .and_then(|p| serde_json::from_value::<ProcOutNote>(p).ok())
                    {
                        // A malformed payload is a protocol violation; drop the
                        // frame (never deliver a silently-empty chunk) but keep
                        // the stream alive.
                        match B64.decode(&note.data) {
                            Ok(data) => {
                                let mut channels =
                                    procs.lock().unwrap_or_else(PoisonError::into_inner);
                                let send_result = channels.get(&note.chan).map(|tx| {
                                    tx.try_send(ProcEvent::Out {
                                        stream: note.stream,
                                        data,
                                    })
                                });
                                match send_result {
                                    Some(Ok(())) | None => {}
                                    Some(Err(TrySendError::Full(_))) => {
                                        channels.remove(&note.chan);
                                        tracing::warn!(target: "thegn::bridge", chan = note.chan, "proc.out backlog full; dropping subscription");
                                    }
                                    Some(Err(TrySendError::Disconnected(_))) => {
                                        channels.remove(&note.chan);
                                        tracing::debug!(target: "thegn::bridge", chan = note.chan, "proc.out subscriber disconnected");
                                    }
                                }
                            }
                            Err(e) => tracing::warn!(
                                chan = note.chan,
                                "proc.out: dropping frame with invalid base64: {e}"
                            ),
                        }
                    }
                    continue;
                }
                InboundFrame::ProcExit => {
                    if let Some(note) = v
                        .as_object_mut()
                        .and_then(|object| object.remove("params"))
                        .and_then(|p| serde_json::from_value::<ProcExitNote>(p).ok())
                    {
                        // Final event, then drop the sub so the receiver ends.
                        let removed = procs
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&note.chan);
                        if let Some(tx) = removed {
                            deliver_proc_exit(note.chan, tx, note.code);
                        }
                    }
                    continue;
                }
                InboundFrame::Response => {}
            }
            // Otherwise a response to a pending request.
            if let Ok(resp) = serde_json::from_value::<Response>(v)
                && let Some(tx) = pending.lock().unwrap().remove(&resp.id)
            {
                let payload = match resp.err {
                    Some(e) => Err(e),
                    None => Ok(resp.ok.unwrap_or(serde_json::Value::Null)),
                };
                let _ = tx.send(payload); // best-effort: requester may have disconnected
            }
        }
    }
    // Stream closed — tear down every consumer so none hangs waiting for events
    // that can never arrive (the connection can die without the client dropping).
    // Pending RPC waiters get an error; proc subscribers get a final synthetic
    // Exit; fs.watch subscribers observe the drop (Sender gone → recv errs).
    // Mark `closed` *inside* the same critical section as the drain so a
    // concurrent `call_within` is serialized: it either inserted before us (and
    // is drained here) or observes `closed` after us and errors immediately —
    // no waiter is left to time out.
    fail_all(&pending, &subs, &procs, &closed);
}

/// The agent side (`thegn --bridge`): read framed requests off `reader`, run
/// them, write framed responses to `writer`, until the stream closes. Runs
/// *inside* the env. The stateless, potentially-slow ops (`exec`/`exec.batch`/
/// `proc.list`) run on their own thread so a slow git command doesn't
/// head-of-line-block the *concurrent* requests the host issues (the panel /
/// sidebar git fan-out across scoped threads) — responses are id-correlated, so
/// out-of-order completion is fine and the shared writer is mutex-guarded. The
/// writer is shared between the request loop, those exec threads, and the
/// `fs.watch` background watcher threads (which push `fs.event` notifications).
type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

/// A live streaming child. Its stdin is owned by a dedicated per-channel writer
/// thread; `proc.stdin` just hands bytes to that thread over a **bounded** channel
/// so the blocking pipe write never runs on the serve read loop (a child that
/// stops draining stdin must not wedge the whole agent — every other request,
/// including the `proc.kill` that would free the pipe, would sit unread otherwise).
///
/// Every child leads its own process group and each channel retains an
/// [`Arc<ProcCtl>`] holding the termination authority for that tree. The waiter
/// thread keeps the leader **unreaped** (`waitid(WNOWAIT)`) until the group has
/// been SIGKILLed, so a group signal can never reach a recycled pid; `proc.kill`
/// and connection teardown signal only while the phase is `Running`, under the
/// same lock the waiter takes to reap.
struct ProcState {
    /// Bounded so a wedged child's backlog can't grow without limit; a full queue
    /// makes `proc.stdin` fail fast rather than block the read loop.
    stdin_tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    ctl: Arc<ProcCtl>,
}
/// Backlog depth for a channel's stdin writer thread before `proc.stdin` errors.
const STDIN_QUEUE_DEPTH: usize = 64;
/// How long `proc.kill` waits after SIGTERM before escalating to SIGKILL.
const KILL_TERM_GRACE: Duration = Duration::from_millis(1000);
/// How long `proc.kill` waits after SIGKILL for the reap + `proc.exit` before
/// reporting `timeout` (an uninterruptible child cannot be bounded further).
const KILL_FORCE_WAIT: Duration = Duration::from_millis(3000);
/// One shared budget for killing a cancellable command and settling its relays.
const CANCELLABLE_CLEANUP_BOUND: Duration = Duration::from_secs(5);
/// Total bound for connection-close teardown of every channel.
const TEARDOWN_BOUND: Duration = Duration::from_millis(3000);
/// How long the waiter lets relay threads drain after the group is dead before
/// announcing `proc.exit` (a descendant that escaped the group via setsid can
/// hold a pipe open indefinitely).
const RELAY_DRAIN_BOUND: Duration = Duration::from_millis(1000);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ProcPhase {
    /// Leader not yet reaped: the pgid is pinned and safe to signal.
    Running,
    /// Leader reaped with this exit code; `proc.exit` not yet written.
    Reaped(i32),
    /// `proc.exit` has been written for this channel generation.
    Announced(i32),
}

/// Termination authority + completion signal for one channel generation.
struct ProcCtl {
    pid: u32,
    phase: Mutex<ProcPhase>,
    changed: std::sync::Condvar,
    /// Serializes `proc.kill` and remembers its settled outcome.
    kill_gate: Mutex<Option<ProcKillOutcome>>,
}

impl ProcCtl {
    fn new(pid: u32) -> Arc<Self> {
        Arc::new(Self {
            pid,
            phase: Mutex::new(ProcPhase::Running),
            changed: std::sync::Condvar::new(),
            kill_gate: Mutex::new(None),
        })
    }

    /// Signal the group while the leader is still unreaped. Returns whether a
    /// signal was sent.
    fn signal(&self, force: bool) -> bool {
        let phase = self.phase.lock().unwrap();
        if *phase != ProcPhase::Running {
            return false;
        }
        if force {
            crate::plugin::proc::kill_group(self.pid);
        } else {
            crate::plugin::proc::term_group(self.pid);
        }
        true
    }

    /// Wait until `proc.exit` was written or `deadline` passes.
    fn wait_announced(&self, deadline: Instant) -> Option<i32> {
        let mut phase = self.phase.lock().unwrap();
        loop {
            if let ProcPhase::Announced(code) = *phase {
                return Some(code);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            phase = self.changed.wait_timeout(phase, left).unwrap().0;
        }
    }

    fn set(&self, next: ProcPhase) {
        *self.phase.lock().unwrap() = next;
        self.changed.notify_all();
    }
}

/// Typed `proc.kill` result: how the channel's process tree ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProcKillOutcome {
    /// Ended after SIGTERM; reaped, `proc.exit` delivered.
    Terminated { code: i32 },
    /// Needed SIGKILL; reaped, `proc.exit` delivered.
    Killed { code: i32 },
    /// The process had already exited on its own when the kill arrived.
    Exited { code: i32 },
    /// No live channel (already exited, or never existed): nothing to kill.
    Gone,
    /// Termination was requested but not confirmed within the bound.
    Timeout,
}

type ProcRegistry = Arc<Mutex<HashMap<u64, ProcState>>>;

pub fn serve(reader: impl Read, writer: impl Write + Send + 'static) {
    serve_with_admission(reader, writer, bridge_admission());
}

fn serve_with_admission(
    reader: impl Read,
    writer: impl Write + Send + 'static,
    admission: Arc<AdmissionLimiter>,
) {
    let writer: SharedWriter = Arc::new(Mutex::new(Box::new(writer)));
    // Live fs.watch watchers by watch_id, kept alive until fs.unwatch or the
    // connection ends.
    let mut watchers: HashMap<u64, RecommendedWatcher> = HashMap::new();
    // Live streaming processes (proc.spawn), keyed by channel id.
    let procs: ProcRegistry = Arc::new(Mutex::new(HashMap::new()));
    let git_owners = Arc::new(Mutex::new(git_owner::Owners::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    let cancellable: Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mut reader = FramedReader::new(reader);
    loop {
        let body = match reader.read_message() {
            Ok(Some(body)) => body,
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(target: "thegn::bridge", %error, "closing invalid framed stream");
                break;
            }
        };
        {
            let Ok(req) = serde_json::from_str::<Request>(&body) else {
                continue;
            };
            match req.method.as_str() {
                "git.owner.acquire" | "git.owner.verify" | "git.owner.release" => {
                    let (w, owners) = (writer.clone(), git_owners.clone());
                    let req_id = req.id;
                    let expiry_writer = w.clone();
                    let method = req.method.clone();
                    let owner_cancel = cancel.clone();
                    let result = admission.submit_expiring(
                        cancel.clone(),
                        move || {
                            let response = (|| -> Result<serde_json::Value> {
                                if method == "git.owner.acquire" {
                                    // Acquire runs Git and waits for a contended
                                    // mutation lock, so it takes the owners mutex
                                    // only around admission and install, and
                                    // stops waiting once the connection is gone.
                                    return Ok(serde_json::to_value(git_owner::acquire(
                                        &owners,
                                        serde_json::from_value::<git_owner::AcquireParams>(
                                            req.params,
                                        )?,
                                        &owner_cancel,
                                    )?)?);
                                }
                                let mut owners =
                                    owners.lock().unwrap_or_else(PoisonError::into_inner);
                                match method.as_str() {
                                    "git.owner.verify" => {
                                        Ok(serde_json::to_value(owners.verify(
                                            serde_json::from_value::<git_owner::VerifyParams>(
                                                req.params,
                                            )?,
                                        )?)?)
                                    }
                                    _ => {
                                        owners.release(serde_json::from_value::<
                                            git_owner::VerifyParams,
                                        >(
                                            req.params
                                        )?)?;
                                        Ok(serde_json::json!({"released": true}))
                                    }
                                }
                            })();
                            let response = match response {
                                Ok(value) => resp_ok(req_id, value),
                                Err(error) => resp_err(req_id, format!("{error:#}")),
                            };
                            write_frame(&w, &response);
                        },
                        move || {
                            write_frame(
                                &expiry_writer,
                                &resp_err(
                                    req_id,
                                    "bridge busy: queued past admission deadline".into(),
                                ),
                            )
                        },
                    );
                    match result {
                        Ok(()) => {}
                        Err(AdmissionError::Busy) => write_frame(
                            &writer,
                            &resp_err(req_id, "bridge busy: execution capacity exhausted".into()),
                        ),
                        Err(AdmissionError::Spawn(error)) => write_frame(
                            &writer,
                            &resp_err(req_id, format!("spawn Git owner worker: {error}")),
                        ),
                    }
                }
                // Stateless + potentially slow: run off the read loop so concurrent
                // host requests parallelize (restores the pre-bridge parallel-
                // subprocess behavior instead of serializing every git read
                // through one connection).
                "proc.kill" => {
                    // Bounded waits (TERM grace + escalation) must not stall the
                    // read loop, so the kill runs off it like the exec ops.
                    let (w, procs) = (writer.clone(), procs.clone());
                    let req_id = req.id;
                    if let Err(e) =
                        thegn_core::thread_name::try_spawn_named("thegn-br-pkill", move || {
                            write_frame(&w, &proc_kill_response(&req, &procs))
                        })
                    {
                        write_frame(
                            &writer,
                            &resp_err(req_id, format!("spawn kill worker: {e}")),
                        );
                    }
                }
                "exec.cancel" => {
                    if let Ok(params) = serde_json::from_value::<CancelExecParams>(req.params) {
                        let request_cancel = cancellable
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .get(&params.request_id)
                            .cloned();
                        if let Some(request_cancel) = request_cancel {
                            request_cancel.store(true, Ordering::Release);
                            admission.cancel_queued(&request_cancel);
                        }
                    }
                }
                "exec.read.cancellable" => {
                    let req_id = req.id;
                    let request_cancel = Arc::new(AtomicBool::new(false));
                    {
                        let mut registrations =
                            cancellable.lock().unwrap_or_else(PoisonError::into_inner);
                        if registrations.contains_key(&req_id) {
                            // A duplicate frame cannot own a second response slot.
                            // Leave the existing request and cancellation authority intact.
                            continue;
                        }
                        registrations.insert(req_id, request_cancel.clone());
                    }
                    let (w, registry) = (writer.clone(), cancellable.clone());
                    let expiry_writer = w.clone();
                    let cancel_writer = w.clone();
                    let expiry_registry = registry.clone();
                    let cancel_registry = registry.clone();
                    let work_cancel = request_cancel.clone();
                    let result = admission.submit_expiring_with_cancel(
                        request_cancel,
                        move || {
                            let response = cancellable_exec_response(&req, &work_cancel);
                            write_frame(&w, &response);
                            registry
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .remove(&req_id);
                        },
                        move || {
                            write_frame(
                                &expiry_writer,
                                &resp_err(
                                    req_id,
                                    "bridge busy: queued past admission deadline".into(),
                                ),
                            );
                            expiry_registry
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .remove(&req_id);
                        },
                        move || {
                            write_frame(
                                &cancel_writer,
                                &resp_ok(req_id, CancellableExecOutcome::Canceled),
                            );
                            cancel_registry
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .remove(&req_id);
                        },
                    );
                    if let Err(error) = result {
                        cancellable
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&req_id);
                        let message = match error {
                            AdmissionError::Busy => {
                                "bridge busy: execution capacity exhausted".into()
                            }
                            AdmissionError::Spawn(error) => {
                                format!("spawn exec worker: {error}")
                            }
                        };
                        write_frame(&writer, &resp_err(req_id, message));
                    }
                }
                "exec" | "exec.batch" | "proc.list" | "fs.read" => {
                    let (w, worker_cancel) = (writer.clone(), cancel.clone());
                    let req_id = req.id;
                    // Start a batch's budget when its frame is received, before
                    // it can wait in the shared admission queue.
                    let batch_end = (req.method == "exec.batch").then(|| batch_deadline(&req));
                    let expiry_writer = w.clone();
                    let result = admission.submit_expiring(
                        worker_cancel.clone(),
                        move || match req.method.as_str() {
                            "exec" => write_frame(&w, &exec_response(&req, &worker_cancel)),
                            "exec.batch" => write_frame(
                                &w,
                                &exec_batch_response(
                                    &req,
                                    &worker_cancel,
                                    batch_end.unwrap_or_else(Instant::now),
                                ),
                            ),
                            "proc.list" => write_frame(&w, &proc_response(&req)),
                            _ => write_frame(&w, &read_response(&req)),
                        },
                        move || {
                            write_frame(
                                &expiry_writer,
                                &resp_err(
                                    req_id,
                                    "bridge busy: queued past admission deadline".into(),
                                ),
                            );
                        },
                    );
                    match result {
                        Ok(()) => {}
                        Err(AdmissionError::Busy) => write_frame(
                            &writer,
                            &resp_err(req_id, "bridge busy: execution capacity exhausted".into()),
                        ),
                        Err(AdmissionError::Spawn(error)) => {
                            // A failed spawn would leave the host waiting on a
                            // response that never comes — answer now.
                            write_frame(
                                &writer,
                                &resp_err(req_id, format!("spawn exec worker: {error}")),
                            );
                        }
                    }
                }
                // Stateful / fast: stay inline (they borrow `watchers`/`procs`).
                _ => {
                    let resp = match req.method.as_str() {
                        "fs.watch" => watch_response(&req, &writer, &mut watchers),
                        "fs.unwatch" => unwatch_response(&req, &mut watchers),
                        "proc.spawn" => proc_spawn_response(&req, &writer, &procs),
                        "proc.stdin" => proc_stdin_response(&req, &procs),
                        other => resp_err(req.id, format!("unknown method: {other}")),
                    };
                    write_frame(&writer, &resp);
                }
            }
        }
    }
    cancel.store(true, Ordering::Release);
    for request_cancel in cancellable
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
    {
        request_cancel.store(true, Ordering::Release);
    }
    // Remove disconnected queued work from admission. Active workers keep their
    // registration until their process cleanup and relay settlement completes.
    let queued = cancellable
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .values()
        .cloned()
        .collect::<Vec<_>>();
    for request_cancel in &queued {
        admission.cancel_queued(request_cancel);
    }
    // `serve` owns the process supervisors' lifetime. In particular stdio
    // agents must not exit on EOF while their admitted cancellable reads clean up.
    loop {
        if cancellable
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    git_owners
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
    // Connection closed: terminate and reap every owned process tree, bounded.
    teardown_procs(&procs);
}

/// SIGKILL every live channel's group and wait (bounded) for each to be reaped.
/// Dropping the drained `ProcState`s also closes every stdin writer thread.
fn teardown_procs(procs: &ProcRegistry) {
    let states: Vec<ProcState> = procs.lock().unwrap().drain().map(|(_, s)| s).collect();
    let deadline = Instant::now() + TEARDOWN_BOUND;
    for st in &states {
        st.ctl.signal(true);
    }
    for st in &states {
        if st.ctl.wait_announced(deadline).is_none() {
            tracing::warn!(target: "thegn::bridge", pid = st.ctl.pid, "process tree not reaped within teardown bound");
        }
    }
}

fn proc_spawn_response(req: &Request, writer: &SharedWriter, procs: &ProcRegistry) -> Response {
    let p: SpawnParams = match serde_json::from_value(req.params.clone()) {
        Ok(p) => p,
        Err(e) => return resp_err(req.id, format!("bad proc.spawn params: {e}")),
    };
    match do_spawn(p, writer.clone(), procs.clone()) {
        Ok(()) => resp_ok(req.id, serde_json::json!({})),
        Err(e) => resp_err(req.id, format!("proc.spawn failed: {e}")),
    }
}

/// Spawn a streaming child in its own process group. Note the whole group is
/// SIGKILLed once the leader exits, so background jobs a command leaves in its
/// group (`foo &`) do not outlive it.
fn do_spawn(p: SpawnParams, writer: SharedWriter, procs: ProcRegistry) -> Result<()> {
    check_command_shape(&p.argv, &p.env)?;
    let Some((cmd, args)) = p.argv.split_first() else {
        bail!("empty argv");
    };
    // A live channel id must not be re-registered: the old generation's
    // authority would be lost and its exit would tear down the new one.
    if procs.lock().unwrap().contains_key(&p.chan) {
        bail!("channel {} already in use", p.chan);
    }
    if procs.lock().unwrap().len() >= MAX_PROCS_PER_CONNECTION {
        bail!("proc.spawn capacity exhausted for this connection");
    }
    let mut c = Command::new(cmd);
    c.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = &p.cwd {
        c.current_dir(cwd);
    }
    scrub_git_env(&mut c);
    for (k, v) in &p.env {
        c.env(k, v);
    }
    // Lead a fresh process group so termination reaches the whole tree.
    crate::plugin::proc::set_process_group(&mut c);
    let mut child = c
        .spawn()
        .with_context(|| format!("spawn {}", p.argv.join(" ")))?;
    let pid = child.id();
    let (Some(stdout), Some(stderr), Some(stdin)) =
        (child.stdout.take(), child.stderr.take(), child.stdin.take())
    else {
        kill_and_reap(&mut child);
        bail!("child stdio pipes missing");
    };
    let chan = p.chan;
    // Stream stdout + stderr as proc.out notifications. A relay thread that
    // fails to start would leave a channel that silently drops output, so reap
    // the child and fail the spawn instead of registering a dead channel.
    let out_relay = match spawn_stream_relay(stdout, chan, "stdout", writer.clone()) {
        Ok(h) => h,
        Err(e) => {
            kill_and_reap(&mut child);
            return Err(e).context("spawn bridge proc relay thread");
        }
    };
    let err_relay = match spawn_stream_relay(stderr, chan, "stderr", writer.clone()) {
        Ok(h) => h,
        Err(e) => {
            kill_and_reap(&mut child);
            return Err(e).context("spawn bridge proc relay thread");
        }
    };
    // A dedicated writer thread owns stdin: proc.stdin bytes arrive over a bounded
    // channel, so the blocking pipe write happens here, never on the serve read
    // loop. The thread ends when the sender drops (ProcState removed) or the pipe
    // errors — either way stdin drops → EOF.
    let (stdin_tx, stdin_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(STDIN_QUEUE_DEPTH);
    let writer_thread = thegn_core::thread_name::try_spawn_named("thegn-br-pstdin", move || {
        let mut stdin = stdin;
        while let Ok(chunk) = stdin_rx.recv() {
            if stdin
                .write_all(&chunk)
                .and_then(|()| stdin.flush())
                .is_err()
            {
                break;
            }
        }
        // Drop stdin → child sees EOF.
    });
    if let Err(e) = writer_thread {
        kill_and_reap(&mut child);
        return Err(e).context("spawn thegn-br-pstdin thread");
    }
    let ctl = ProcCtl::new(pid);
    procs.lock().unwrap().insert(
        chan,
        ProcState {
            stdin_tx,
            ctl: ctl.clone(),
        },
    );
    // Waiter: owns the Child. It observes the leader's exit WITHOUT reaping,
    // SIGKILLs whatever is left of the group (descendants holding the pipes),
    // reaps the leader, lets the relays drain (bounded), then announces
    // proc.exit and deregisters exactly this generation.
    let slot = Arc::new(Mutex::new(Some(child)));
    let (slot2, ctl2, procs2) = (slot.clone(), ctl.clone(), procs.clone());
    let waiter = thegn_core::thread_name::try_spawn_named("thegn-br-pwait", move || {
        let relays = [out_relay, err_relay];
        // Err = no WNOWAIT support: fall through to a plain reap.
        let observed = crate::plugin::proc::wait_leader_exit_nowait(pid).is_ok();
        let mut child = slot2.lock().unwrap().take();
        let reap = |c: &mut Option<Child>| {
            c.as_mut()
                .and_then(|c| c.wait().ok())
                .and_then(|s| s.code())
                .unwrap_or(-1)
        };
        let code = if observed {
            // Hold the phase lock across kill + reap so a concurrent
            // proc.kill can never signal after the pid is released.
            let mut phase = ctl2.phase.lock().unwrap();
            crate::plugin::proc::kill_group(pid);
            let code = reap(&mut child);
            *phase = ProcPhase::Reaped(code);
            code
        } else {
            // No WNOWAIT: poll try_wait, reaping only under the phase lock so
            // a concurrent signal() never sees Running for a released pid.
            loop {
                let mut phase = ctl2.phase.lock().unwrap();
                let done = match child.as_mut().map(Child::try_wait) {
                    Some(Ok(None)) => None,
                    Some(Ok(Some(st))) => Some(st.code().unwrap_or(-1)),
                    Some(Err(_)) | None => Some(-1),
                };
                if let Some(code) = done {
                    *phase = ProcPhase::Reaped(code);
                    break code;
                }
                drop(phase);
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let drain_deadline = Instant::now() + RELAY_DRAIN_BOUND;
        while relays.iter().any(|h| !h.is_finished()) && Instant::now() < drain_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        for h in relays {
            if h.is_finished() {
                let _ = h.join(); // best-effort: relay panic must not block exit report
            }
        }
        {
            let mut map = procs2.lock().unwrap();
            if map.get(&chan).is_some_and(|s| Arc::ptr_eq(&s.ctl, &ctl2)) {
                map.remove(&chan);
            }
        }
        let note = Notification {
            method: "proc.exit",
            params: ProcExitNote { chan, code },
        };
        write_frame(&writer, &note);
        ctl2.set(ProcPhase::Announced(code));
    });
    if let Err(e) = waiter {
        // The closure (and its relay handles) was dropped; the Child is still in
        // the shared slot, so kill and reap it here.
        let mut map = procs.lock().unwrap();
        if map.get(&chan).is_some_and(|s| Arc::ptr_eq(&s.ctl, &ctl)) {
            map.remove(&chan);
        }
        drop(map);
        if let Some(mut c) = slot.lock().unwrap().take() {
            let mut phase = ctl.phase.lock().unwrap();
            kill_and_reap(&mut c);
            *phase = ProcPhase::Reaped(-1);
        }
        return Err(e).context("spawn thegn-br-pwait thread");
    }
    Ok(())
}

/// Kill a not-yet-registered child's whole group and reap it.
fn kill_and_reap(child: &mut Child) {
    crate::plugin::proc::kill_group(child.id());
    let _ = child.wait(); // best-effort: reap-or-not is terminal here
}

/// Map the two `stdout`/`stderr` callers to fixed Linux comm-safe thread names.
fn relay_thread_name(stream: &str) -> &'static str {
    if stream == "stdout" {
        "thegn-br-pout"
    } else {
        "thegn-br-perr"
    }
}

/// Relay a child stream to the client as `proc.out` notifications until EOF.
fn spawn_stream_relay(
    mut r: impl Read + Send + 'static,
    chan: u64,
    stream: &'static str,
    writer: SharedWriter,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    thegn_core::thread_name::try_spawn_named(relay_thread_name(stream), move || {
        let mut buf = [0u8; 8192];
        loop {
            match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let data = B64.encode(&buf[..n]);
                    let note = Notification {
                        method: "proc.out",
                        params: ProcOutEmit {
                            chan,
                            stream,
                            data: data.as_str(),
                        },
                    };
                    write_frame(&writer, &note);
                }
            }
        }
    })
}

fn proc_stdin_response(req: &Request, procs: &ProcRegistry) -> Response {
    let p: ChanData = match serde_json::from_value(req.params.clone()) {
        Ok(p) => p,
        Err(e) => return resp_err(req.id, format!("bad proc.stdin params: {e}")),
    };
    let stdin_tx = procs
        .lock()
        .unwrap()
        .get(&p.chan)
        .map(|s| s.stdin_tx.clone());
    let Some(stdin_tx) = stdin_tx else {
        return resp_err(req.id, format!("no such channel {}", p.chan));
    };
    let data = match B64.decode(&p.data) {
        Ok(d) => d,
        Err(e) => return resp_err(req.id, format!("proc.stdin: invalid base64: {e}")),
    };
    // Hand off to the channel's writer thread without blocking the read loop. A
    // full queue means the child has stalled on reading its stdin — fail fast
    // (the client sees the error and can back off / kill) rather than wedging the
    // agent behind a blocked pipe write.
    match stdin_tx.try_send(data) {
        Ok(()) => resp_ok(req.id, serde_json::json!({})),
        Err(std::sync::mpsc::TrySendError::Full(_)) => {
            resp_err(req.id, "proc.stdin: channel stdin backlog full".into())
        }
        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
            resp_err(req.id, format!("proc.stdin: channel {} closed", p.chan))
        }
    }
}

fn proc_kill_response(req: &Request, procs: &ProcRegistry) -> Response {
    let p: ChanRef = match serde_json::from_value(req.params.clone()) {
        Ok(p) => p,
        Err(e) => return resp_err(req.id, format!("bad proc.kill params: {e}")),
    };
    let ctl = procs.lock().unwrap().get(&p.chan).map(|s| s.ctl.clone());
    resp_ok(req.id, kill_channel(ctl))
}

/// Request termination of one channel's tree: SIGTERM the group, wait a grace
/// for the reap + `proc.exit`, escalate to SIGKILL, wait again, and report which.
fn kill_channel(ctl: Option<Arc<ProcCtl>>) -> ProcKillOutcome {
    let Some(ctl) = ctl else {
        return ProcKillOutcome::Gone;
    };
    // One kill in flight per channel: duplicates queue here and then return the
    // first kill's outcome instead of re-signalling.
    let mut gate = ctl.kill_gate.lock().unwrap();
    if let Some(done) = *gate {
        return done;
    }
    let outcome = kill_channel_inner(&ctl);
    if outcome != ProcKillOutcome::Timeout {
        *gate = Some(outcome);
    }
    outcome
}

fn kill_channel_inner(ctl: &ProcCtl) -> ProcKillOutcome {
    if !ctl.signal(false) {
        // Already reaped: just wait for the announcement.
        return match ctl.wait_announced(Instant::now() + KILL_FORCE_WAIT) {
            Some(code) => ProcKillOutcome::Exited { code },
            None => ProcKillOutcome::Timeout,
        };
    }
    if let Some(code) = ctl.wait_announced(Instant::now() + KILL_TERM_GRACE) {
        return ProcKillOutcome::Terminated { code };
    }
    ctl.signal(true);
    match ctl.wait_announced(Instant::now() + KILL_FORCE_WAIT) {
        Some(code) => ProcKillOutcome::Killed { code },
        None => ProcKillOutcome::Timeout,
    }
}

fn resp_ok(id: u64, v: impl Serialize) -> Response {
    match serde_json::to_value(v) {
        Ok(v) => Response {
            id,
            ok: Some(v),
            err: None,
        },
        Err(e) => resp_err(id, e.to_string()),
    }
}

fn typed_resp_ok<T>(id: u64, value: T) -> TypedResponse<T> {
    TypedResponse {
        id,
        ok: Some(value),
        err: None,
    }
}

fn typed_resp_err<T>(id: u64, message: String) -> TypedResponse<T> {
    TypedResponse {
        id,
        ok: None,
        err: Some(message),
    }
}

fn resp_err(id: u64, msg: String) -> Response {
    Response {
        id,
        ok: None,
        err: Some(msg),
    }
}

/// Frame + write any serializable message (Response or a notification).
fn write_frame(w: &SharedWriter, msg: &impl Serialize) {
    let Ok(s) = serde_json::to_string(msg) else {
        return;
    };
    if let Ok(mut g) = w.lock() {
        let _ = g.write_all(&framing::encode(&s)).and_then(|_| g.flush()); // best-effort: peer may be gone; connection is dead either way
    }
}

fn exec_response(req: &Request, cancel: &Arc<AtomicBool>) -> TypedResponse<ExecResult> {
    match serde_json::from_value::<ExecParams>(req.params.clone()) {
        Ok(p) => match do_exec(&p, cancel) {
            Ok(r) => typed_resp_ok(req.id, r),
            Err(e) => typed_resp_err(req.id, e.to_string()),
        },
        Err(e) => typed_resp_err(req.id, format!("bad exec params: {e}")),
    }
}

fn cancellable_exec_response(req: &Request, cancel: &Arc<AtomicBool>) -> Response {
    let params: CancellableExecParams = match serde_json::from_value(req.params.clone()) {
        Ok(params) => params,
        Err(error) => return resp_err(req.id, format!("bad cancellable exec params: {error}")),
    };
    if params.timeout_ms == 0 {
        return resp_err(
            req.id,
            "bad cancellable exec params: timeout must be positive".into(),
        );
    }
    let timeout = Duration::from_millis(params.timeout_ms);
    if timeout > MAX_CANCELLABLE_READ_TIMEOUT {
        return resp_err(
            req.id,
            "bad cancellable exec params: timeout exceeds the bridge limit".into(),
        );
    }
    if !crate::plugin::proc::bounded_group_termination_supported() {
        return resp_ok(req.id, CancellableExecOutcome::Unavailable);
    }
    let params = ExecParams {
        argv: params.argv,
        cwd: params.cwd,
        env: params.env,
    };
    match do_exec_cancellable(&params, cancel, timeout) {
        Ok((result, cause)) => {
            let outcome = match cause {
                ExecStopCause::Canceled => CancellableExecOutcome::Canceled,
                ExecStopCause::TimedOut => CancellableExecOutcome::TimedOut,
                ExecStopCause::OutputExhausted => CancellableExecOutcome::Truncated,
                ExecStopCause::Completed if result.stdout_truncated || result.stderr_truncated => {
                    CancellableExecOutcome::Truncated
                }
                ExecStopCause::Completed => CancellableExecOutcome::Completed(result),
            };
            resp_ok(req.id, outcome)
        }
        Err(error) => resp_err(req.id, format!("cancellable bridge exec failed: {error:#}")),
    }
}

fn batch_deadline(req: &Request) -> Instant {
    let deadline_ms = match &req.params {
        serde_json::Value::Object(fields) => fields
            .get("deadline_ms")
            .and_then(serde_json::Value::as_u64),
        // serde_json also accepts a struct as a positional array: fields are
        // `[cmds, env, deadline_ms]` in declaration order.
        serde_json::Value::Array(fields) => {
            fields.get(2).and_then(serde_json::Value::as_u64)
        }
        _ => None,
    };
    let budget = deadline_ms
        .map_or(DEFAULT_BATCH_DEADLINE, Duration::from_millis)
        .min(MAX_BATCH_DEADLINE);
    Instant::now() + budget
}

fn exec_batch_response(
    req: &Request,
    cancel: &Arc<AtomicBool>,
    batch_end: Instant,
) -> TypedResponse<Vec<ExecResult>> {
    let p: BatchParams = match serde_json::from_value(req.params.clone()) {
        Ok(p) => p,
        Err(e) => return typed_resp_err(req.id, format!("bad exec.batch params: {e}")),
    };
    if p.cmds.len() > MAX_BATCH_CMDS {
        return typed_resp_err(req.id, "bad exec.batch params: too many commands".into());
    }
    if let Some(error) = p
        .cmds
        .iter()
        .find_map(|argv| check_command_shape(argv, &p.env).err())
    {
        return typed_resp_err(req.id, format!("bad exec.batch params: {error}"));
    }
    // The client stops waiting after its own deadline and never cancels us,
    // so the whole batch shares one budget: past it, remaining commands are
    // not started and a running one is killed.
    let budget = batch_end.saturating_duration_since(Instant::now());
    if budget.is_zero() {
        return typed_resp_err(req.id, "exec.batch exceeded its total deadline".into());
    }
    exec_batch_commands(req.id, p, cancel, batch_end, budget, |params, until| {
        do_exec_until(params, cancel, until)
    })
}

fn exec_batch_commands<F>(
    req_id: u64,
    p: BatchParams,
    cancel: &Arc<AtomicBool>,
    batch_end: Instant,
    budget: Duration,
    mut exec: F,
) -> TypedResponse<Vec<ExecResult>>
where
    F: FnMut(&ExecParams, Instant) -> Result<ExecResult>,
{
    let per_command = exec_deadline();
    // Each command runs independently; a spawn failure becomes a synthetic
    // exit=-1 result rather than failing the whole batch, so one bad subcommand
    // never masks its siblings' output. Reuse one params shell so the shared
    // environment is not cloned per command.
    let BatchParams { cmds, env, .. } = p;
    let mut params = ExecParams {
        argv: Vec::new(),
        cwd: None,
        env,
    };
    let mut results = Vec::with_capacity(cmds.len());
    for argv in cmds {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let remaining = batch_end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return typed_resp_err(
                req_id,
                format!(
                    "exec.batch exceeded its {} ms total deadline",
                    budget.as_millis()
                ),
            );
        }
        params.argv = argv;
        results.push(
            exec(
                &params,
                (Instant::now() + per_command.min(remaining)).min(batch_end),
            )
            .unwrap_or_else(|_error| ExecResult {
                stdout: String::new(),
                stdout_b64: Some(String::new()),
                stderr: "bridge exec failed".into(),
                exit: -1,
                stdout_truncated: false,
                stderr_truncated: false,
            }),
        );
    }
    if Instant::now() >= batch_end {
        // The last command ran into the budget (and was killed by it).
        return typed_resp_err(
            req_id,
            format!(
                "exec.batch exceeded its {} ms total deadline",
                budget.as_millis()
            ),
        );
    }
    let mut response = typed_resp_ok(req_id, results);
    shrink_batch_for_frame(&mut response);
    response
}

/// Keep an `exec.batch` reply under the host reader's frame limit. Each result
/// carries stdout twice (display `stdout` plus byte-exact `stdout_b64`) and JSON escapes control
/// bytes sixfold, so five full captures can exceed the host limit and make the
/// host drop the whole connection. Measure the complete response, including its
/// envelope, through a bounded counter that stops once the host limit is exceeded,
/// rather than allocating a throwaway copy of the whole reply. Batches that fit
/// retain their display output; the client rebuilds `stdout` from `stdout_b64` if
/// the display copy must be shed.
fn shrink_batch_for_frame(response: &mut TypedResponse<Vec<ExecResult>>) {
    let mut counter = FrameSizeCounter { len: 0 };
    let exceeds_frame = serde_json::to_writer(&mut counter, response).is_err()
        || counter.len > HOST_MAX_FRAME_LEN;
    if exceeds_frame && let Some(results) = response.ok.as_mut() {
        for result in results {
            result.stdout.clear();
        }
    }
}

/// Counts serialized frame bytes without retaining them and aborts as soon as
/// the response exceeds the host reader limit.
struct FrameSizeCounter {
    len: usize,
}

impl Write for FrameSizeCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.len = self.len.saturating_add(bytes.len());
        if self.len > HOST_MAX_FRAME_LEN {
            return Err(std::io::Error::other("bridge frame exceeds limit"));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn read_response(req: &Request) -> TypedResponse<FsChunk> {
    let params: ReadParams = match serde_json::from_value(req.params.clone()) {
        Ok(params) => params,
        Err(error) => return typed_resp_err(req.id, format!("bad fs.read params: {error}")),
    };
    if params.length == 0 || params.length > MAX_FS_READ_BYTES {
        return typed_resp_err(
            req.id,
            format!("fs.read length must be between 1 and {MAX_FS_READ_BYTES} bytes"),
        );
    }
    let result = (|| -> Result<FsChunk> {
        let mut file = thegn_core::fsperm::open_regular_file_nofollow(Path::new(&params.path))
            .with_context(|| format!("open remote file for fs.read: {}", params.path))?;
        let before = file.metadata().context("stat opened fs.read file")?;
        let total_len = before.len();
        if params.offset > total_len {
            bail!("fs.read offset exceeds file length");
        }
        let modified_ns = before
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos());
        file.seek(SeekFrom::Start(params.offset))?;
        let available = total_len.saturating_sub(params.offset);
        let count = params
            .length
            .min(usize::try_from(available).unwrap_or(usize::MAX));
        let mut bytes = vec![0; count];
        file.read_exact(&mut bytes)
            .context("read remote fs.read range")?;
        let after = file.metadata().context("restat opened fs.read file")?;
        let after_modified_ns = after
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos());
        if after.len() != total_len || after_modified_ns != modified_ns {
            bail!("fs.read file changed while its range was being read");
        }
        Ok(FsChunk {
            offset: params.offset,
            total_len,
            modified_ns,
            bytes,
        })
    })();
    match result {
        Ok(chunk) => typed_resp_ok(req.id, chunk),
        Err(error) => typed_resp_err(req.id, format!("fs.read failed: {error:#}")),
    }
}

fn proc_response(req: &Request) -> Response {
    match serde_json::from_value::<ProcParams>(req.params.clone()) {
        Ok(p) => match check_proc_paths(&p.paths) {
            Ok(()) => resp_ok(
                req.id,
                ProcResult {
                    jiffies: thegn_core::activity::cpu_jiffies_by_path(&p.paths),
                },
            ),
            Err(error) => resp_err(req.id, format!("bad proc.list params: {error}")),
        },
        // Deserializer diagnostics can contain the offending string value.
        // Keep caller paths and other parameter contents out of bridge errors.
        Err(_) => resp_err(req.id, "bad proc.list params".into()),
    }
}

/// Bound both the work requested and the largest map `proc.list` can return.
fn check_proc_paths(paths: &[String]) -> Result<()> {
    let path_bytes = paths.iter().try_fold(0usize, |total, path| {
        total.checked_add(path.len().saturating_add(1))
    });
    if paths.len() > MAX_PROC_PATHS || path_bytes.is_none_or(|bytes| bytes > MAX_PROC_PATH_BYTES) {
        bail!("paths exceed bridge limits");
    }
    Ok(())
}

fn watch_response(
    req: &Request,
    writer: &SharedWriter,
    watchers: &mut HashMap<u64, RecommendedWatcher>,
) -> Response {
    let p: WatchParams = match serde_json::from_value(req.params.clone()) {
        Ok(p) => p,
        Err(e) => return resp_err(req.id, format!("bad fs.watch params: {e}")),
    };
    if watchers.contains_key(&p.watch_id) {
        return resp_err(req.id, "fs.watch watch_id is already active".into());
    }
    if watchers.len() >= MAX_WATCHERS_PER_CONNECTION {
        return resp_err(
            req.id,
            "fs.watch capacity exhausted for this connection".into(),
        );
    }
    match start_watch(&p.path, p.watch_id, writer.clone()) {
        Ok(w) => {
            watchers.insert(p.watch_id, w);
            resp_ok(req.id, serde_json::json!({}))
        }
        Err(e) => resp_err(req.id, format!("fs.watch failed: {e}")),
    }
}

/// Stop one watcher and free its slot. Dropping the `RecommendedWatcher` ends
/// the notify backend and disconnects its flusher thread. Idempotent: an
/// unknown `watch_id` reports `removed: false`.
fn unwatch_response(req: &Request, watchers: &mut HashMap<u64, RecommendedWatcher>) -> Response {
    match serde_json::from_value::<UnwatchParams>(req.params.clone()) {
        Ok(p) => resp_ok(
            req.id,
            serde_json::json!({ "removed": watchers.remove(&p.watch_id).is_some() }),
        ),
        Err(e) => resp_err(req.id, format!("bad fs.unwatch params: {e}")),
    }
}

/// Spawn a recursive fs-watcher on `path` (the `notify` crate: inotify on
/// Linux, FSEvents on macOS) that streams `fs.event` notifications
/// (Create/Modify/Remove only, 500 ms debounce, git-internal churn filtered).
fn start_watch(
    path: &str,
    watch_id: u64,
    writer: SharedWriter,
) -> notify::Result<RecommendedWatcher> {
    let coalescer = Arc::new(Mutex::new(FsCoalescer::default()));
    let (nudge_tx, nudge_rx) = sync_channel(1);
    let flush_coalescer = coalescer.clone();
    let flush_writer = writer.clone();
    thegn_core::thread_name::try_spawn_named("thegn-br-fsflsh", move || {
        flush_watch_events(flush_coalescer, flush_writer, nudge_rx, watch_id)
    })
    .map_err(notify::Error::io)?;

    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(ev) = res else {
            return;
        };
        let kind = match ev.kind {
            EventKind::Create(_) => "create",
            EventKind::Modify(_) => "modify",
            EventKind::Remove(_) => "remove",
            _ => return,
        };
        let paths: Vec<String> = ev
            .paths
            .iter()
            .filter(|p| relevant_fs_path(p))
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if paths.is_empty() {
            return;
        }
        let now = Instant::now();
        let (emit, pending) = {
            let mut coalescer = coalescer.lock().unwrap_or_else(PoisonError::into_inner);
            let emit = coalescer.flush_due(now);
            let pending = coalescer.observe(now, kind, &paths);
            (emit, pending)
        };
        if let Some(note) = emit {
            write_fs_event(&writer, watch_id, note);
        }
        if let Some(note) = pending {
            write_fs_event(&writer, watch_id, note);
        } else {
            match nudge_tx.try_send(()) {
                Ok(()) | Err(TrySendError::Full(())) => {}
                Err(TrySendError::Disconnected(())) => {
                    tracing::debug!(target: "thegn::bridge", "filesystem event flusher has exited");
                }
            }
        }
    })?;
    watcher.watch(Path::new(path), RecursiveMode::Recursive)?;
    Ok(watcher)
}

fn flush_watch_events(
    coalescer: Arc<Mutex<FsCoalescer>>,
    writer: SharedWriter,
    nudge_rx: Receiver<()>,
    watch_id: u64,
) {
    loop {
        let deadline = coalescer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .next_deadline();
        let received = match deadline {
            Some(deadline) => {
                nudge_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            }
            None => nudge_rx
                .recv()
                .map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected),
        };
        match received {
            Ok(()) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                match nudge_rx.try_recv() {
                    Ok(()) => continue,
                    Err(TryRecvError::Disconnected) => return,
                    Err(TryRecvError::Empty) => {}
                }
                let note = coalescer
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .flush_due(Instant::now());
                if let Some(note) = note {
                    write_fs_event(&writer, watch_id, note);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn write_fs_event(writer: &SharedWriter, watch_id: u64, mut note: FsEventNote) {
    note.watch_id = watch_id;
    let frame = Notification {
        method: "fs.event",
        params: note,
    };
    write_frame(writer, &frame);
}

/// Whether a changed path should refresh the chrome — real worktree edits, plus
/// git *state* (refs/logs/rebase/merge/HEAD), but never the index/`*.lock`/object
/// churn that hydration's own git reads cause (which would self-sustain a refresh
/// loop). Mirrors `host/src/hydrate.rs::is_git_state_path`.
fn relevant_fs_path(p: &Path) -> bool {
    let s = p.to_string_lossy();
    let Some(i) = s.find("/.git/") else {
        return true; // an ordinary worktree file
    };
    let rest = &s[i + 6..];
    if rest.ends_with(".lock") || rest == "index" || rest.starts_with("objects/") {
        return false;
    }
    rest.starts_with("refs/")
        || rest.starts_with("logs/")
        || rest.starts_with("rebase")
        || rest.starts_with("MERGE")
        || rest.starts_with("HEAD")
        || rest.starts_with("ORIG_HEAD")
}

/// Strip the outer repo's git-targeting env vars (`GIT_DIR`/`GIT_WORK_TREE`/
/// `GIT_INDEX_FILE`/…) from a bridged command so a `git -C <dir>` run over the
/// bridge targets the intended repo, never whatever repo the host process was
/// launched in. Matters most locally: when the test suite runs under a git
/// pre-commit hook, git exports those vars into the environment, which would
/// otherwise retarget a bridged `git` at the outer thegn repo. Same
/// invariant (and var list) as [`thegn_core::util::git_cmd`]. Applied before
/// the caller's explicit `env`, so an intentional override still wins.
fn scrub_git_env(c: &mut Command) {
    for var in thegn_core::util::GIT_ENV_VARS {
        c.env_remove(var);
    }
}

/// Per-command `exec` deadline on the agent.
fn exec_deadline() -> Duration {
    // Bounded like the host's local `output_bounded`: a wedged git in the env (an
    // index.lock held by a crashed process, a hung NFS/SSH mount) must not pin a
    // `bridge-exec` thread + live process forever. The client abandons its RPC on
    // timeout without cancelling us, so cap it here — deadline defaults above the
    // client's read timeout so a legitimately-slow-but-live command still finishes.
    env_timeout("THEGN_BRIDGE_EXEC_DEADLINE_SECS", 90)
}

fn do_exec(p: &ExecParams, cancel: &Arc<AtomicBool>) -> Result<ExecResult> {
    do_exec_within(p, cancel, exec_deadline())
}

fn do_exec_within(
    p: &ExecParams,
    cancel: &Arc<AtomicBool>,
    deadline: Duration,
) -> Result<ExecResult> {
    do_exec_until(p, cancel, Instant::now() + deadline)
}

fn do_exec_until(
    p: &ExecParams,
    cancel: &Arc<AtomicBool>,
    deadline: Instant,
) -> Result<ExecResult> {
    check_command_shape(&p.argv, &p.env)?;
    if Instant::now() >= deadline {
        bail!("bridge exec deadline elapsed before launch");
    }
    let Some((cmd, args)) = p.argv.split_first() else {
        bail!("empty argv");
    };
    let mut c = std::process::Command::new(cmd);
    c.args(args);
    if let Some(cwd) = &p.cwd {
        c.current_dir(cwd);
    }
    scrub_git_env(&mut c);
    // Concurrent bridged git reads (the panel/sidebar fan-out now runs in
    // parallel on the agent) must not fight over `index.lock`; mirrors the
    // host-side `util::git_cmd`. Harmless for non-git argv. Applied before the
    // caller's `env` so an explicit override still wins.
    c.env("GIT_OPTIONAL_LOCKS", "0");
    for (k, v) in &p.env {
        c.env(k, v);
    }
    let mut result = output_bounded_until(c, deadline, cancel).context("bridge exec failed")?;
    // Diagnostics cross the bridge into host logs and status lines: scrub
    // secret-shaped text (THE-312). stdout is data and is never rewritten.
    result.stderr = thegn_core::ci_log::redact(&result.stderr);
    // Redaction can expand short lines into markers. Keep the wire budget tied
    // to the capture ceiling, and report the loss so the client fails closed.
    if result.stderr.len() > MAX_CAPTURE_BYTES {
        let mut end = MAX_CAPTURE_BYTES;
        while !result.stderr.is_char_boundary(end) {
            end -= 1;
        }
        result.stderr.truncate(end);
        result.stderr_truncated = true;
    }
    Ok(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExecStopCause {
    Completed,
    Canceled,
    TimedOut,
    OutputExhausted,
}

fn do_exec_cancellable(
    params: &ExecParams,
    cancel: &Arc<AtomicBool>,
    timeout: Duration,
) -> Result<(ExecResult, ExecStopCause)> {
    check_command_shape(&params.argv, &params.env)?;
    if cancel.load(Ordering::Acquire) {
        return Ok((empty_exec_result(), ExecStopCause::Canceled));
    }
    let Some((cmd, args)) = params.argv.split_first() else {
        bail!("empty argv");
    };
    let mut command = Command::new(cmd);
    command.args(args);
    if let Some(cwd) = &params.cwd {
        command.current_dir(cwd);
    }
    scrub_git_env(&mut command);
    command.env("GIT_OPTIONAL_LOCKS", "0");
    for (key, value) in &params.env {
        command.env(key, value);
    }
    let (mut result, cause) = output_bounded_cancellable(command, timeout, cancel)?;
    result.stderr = thegn_core::ci_log::redact(&result.stderr);
    if result.stderr.len() > MAX_CAPTURE_BYTES {
        let mut end = MAX_CAPTURE_BYTES;
        while !result.stderr.is_char_boundary(end) {
            end -= 1;
        }
        result.stderr.truncate(end);
        result.stderr_truncated = true;
    }
    Ok((result, cause))
}

fn empty_exec_result() -> ExecResult {
    ExecResult {
        stdout: String::new(),
        stdout_b64: Some(String::new()),
        stderr: String::new(),
        exit: -1,
        stdout_truncated: false,
        stderr_truncated: false,
    }
}

fn output_bounded_cancellable(
    mut command: Command,
    timeout: Duration,
    cancel: &Arc<AtomicBool>,
) -> Result<(ExecResult, ExecStopCause)> {
    crate::plugin::proc::set_process_group(&mut command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().context("spawn")?;
    let pid = child.id();
    let stdout = child.stdout.take().context("child stdout")?;
    let stderr = child.stderr.take().context("child stderr")?;
    let (done_tx, done_rx) = channel();
    let stdout_capture = Arc::new(Mutex::new(CapturedOutput::default()));
    let stderr_capture = Arc::new(Mutex::new(CapturedOutput::default()));
    let output_exhausted = Arc::new(AtomicBool::new(false));
    let cleanup_deadline: Instant;
    let stdout_state = stdout_capture.clone();
    let stdout_exhausted = output_exhausted.clone();
    let stdout_done = done_tx.clone();
    let stdout_thread = match thegn_core::thread_name::try_spawn_named(
        "thegn-br-stdout",
        move || {
            drain_capture_cancellable(stdout, stdout_state, stdout_exhausted);
            if let Err(error) = stdout_done.send(()) {
                tracing::debug!(%error, "stdout capture completion receiver closed");
            }
        },
    ) {
        Ok(handle) => handle,
        Err(error) => {
            let deadline = Instant::now() + CANCELLABLE_CLEANUP_BOUND;
            crate::plugin::proc::kill_group(pid);
            if let Err(wait_error) = child.wait() {
                tracing::warn!(%wait_error, "could not reap bridge child after stdout relay spawn failure");
            }
            wait_bridge_process_group(pid, deadline)
                .context("cleanup process group after stdout relay spawn failure")?;
            return Err(error).context("spawn stdout capture reader");
        }
    };
    let stderr_state = stderr_capture.clone();
    let stderr_exhausted = output_exhausted.clone();
    let stderr_done = done_tx;
    let stderr_thread = match thegn_core::thread_name::try_spawn_named(
        "thegn-br-stderr",
        move || {
            drain_capture_cancellable(stderr, stderr_state, stderr_exhausted);
            if let Err(error) = stderr_done.send(()) {
                tracing::debug!(%error, "stderr capture completion receiver closed");
            }
        },
    ) {
        Ok(handle) => handle,
        Err(error) => {
            let deadline = Instant::now() + CANCELLABLE_CLEANUP_BOUND;
            crate::plugin::proc::kill_group(pid);
            if let Err(wait_error) = child.wait() {
                tracing::warn!(%wait_error, "could not reap bridge child after stderr relay spawn failure");
            }
            if stdout_thread.join().is_err() {
                tracing::debug!("stdout capture reader panicked after stderr reader failure");
            }
            wait_bridge_process_group(pid, deadline)
                .context("cleanup process group after stderr relay spawn failure")?;
            return Err(error).context("spawn stderr capture reader");
        }
    };

    let deadline = Instant::now() + timeout;
    let (status, cause) = loop {
        // Observe an already-exited leader before cancellation/deadline. This
        // preserves its real exit code when a cancel races with process exit.
        match crate::plugin::proc::leader_exited_nowait(pid) {
            Ok(true) => {
                let cause = if output_exhausted.load(Ordering::Acquire) {
                    ExecStopCause::OutputExhausted
                } else {
                    ExecStopCause::Completed
                };
                let deadline = Instant::now() + CANCELLABLE_CLEANUP_BOUND;
                cleanup_deadline = deadline;
                crate::plugin::proc::kill_group(pid);
                let status = child.wait().context("reap completed bridge child")?;
                wait_bridge_process_group(pid, deadline)?;
                break (Some(status), cause);
            }
            Ok(false) => {}
            Err(error) => {
                // waitid can report ECHILD after ownership was lost. Never
                // signal a numeric process-group id in that state.
                let _ = child.kill();
                if let Err(wait_error) = child.wait() {
                    tracing::warn!(%wait_error, "could not reap bridge child after waitid failure");
                }
                return Err(error).context("observe bridge child without reaping");
            }
        }

        let cause = if cancel.load(Ordering::Acquire) {
            Some(ExecStopCause::Canceled)
        } else if output_exhausted.load(Ordering::Acquire) {
            Some(ExecStopCause::OutputExhausted)
        } else if Instant::now() >= deadline {
            Some(ExecStopCause::TimedOut)
        } else {
            None
        };
        if let Some(cause) = cause {
            // Recheck exit just before signaling; it may have exited after the
            // first observation, and its status must still be retained.
            let leader_exited = match crate::plugin::proc::leader_exited_nowait(pid) {
                Ok(exited) => exited,
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error).context("recheck bridge child before termination");
                }
            };
            if leader_exited {
                let deadline = Instant::now() + CANCELLABLE_CLEANUP_BOUND;
                cleanup_deadline = deadline;
                crate::plugin::proc::kill_group(pid);
                let status = child.wait().context("reap completed bridge child")?;
                wait_bridge_process_group(pid, deadline)?;
                break (Some(status), ExecStopCause::Completed);
            }
            let deadline = Instant::now() + CANCELLABLE_CLEANUP_BOUND;
            cleanup_deadline = deadline;
            crate::plugin::proc::kill_group(pid);
            let status = child
                .wait()
                .context("reap bridge child after stop request")?;
            wait_bridge_process_group(pid, deadline)?;
            // If the leader won the race with the group signal, preserve the
            // natural status and do not claim cancellation/timeout stopped it.
            if status.code().is_some() {
                break (Some(status), ExecStopCause::Completed);
            }
            break (Some(status), cause);
        }
        std::thread::sleep(Duration::from_millis(10));
    };

    let relay_deadline = cleanup_deadline;
    let mut readers_remaining = 2;
    while readers_remaining > 0 {
        let remaining = relay_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("bridge output relays did not settle after process-group cleanup");
        }
        match done_rx.recv_timeout(remaining) {
            Ok(()) => readers_remaining -= 1,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                bail!("bridge output relays did not settle after process-group cleanup")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                bail!("bridge output relay completion channel closed unexpectedly")
            }
        }
    }
    if stdout_thread.join().is_err() || stderr_thread.join().is_err() {
        bail!("bridge output relay panicked");
    }
    let stdout = stdout_capture
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let stderr = stderr_capture
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Ok((
        ExecResult {
            stdout: String::from_utf8_lossy(&stdout.bytes).into_owned(),
            stdout_b64: Some(B64.encode(&stdout.bytes)),
            stderr: String::from_utf8_lossy(&stderr.bytes).into_owned(),
            exit: status.and_then(|status| status.code()).unwrap_or(-1),
            stdout_truncated: stdout.truncated,
            stderr_truncated: stderr.truncated,
        },
        cause,
    ))
}

fn wait_bridge_process_group(pid: u32, deadline: Instant) -> Result<()> {
    loop {
        if !crate::plugin::proc::process_group_has_live_members(pid)
            .context("check bridge process-group cleanup")?
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("bridge process group remained after termination");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Reject oversized command shapes before passing them to the operating system.
/// The diagnostic is intentionally generic and never includes argv or env data.
fn check_command_shape(argv: &[String], env: &[(String, String)]) -> Result<()> {
    let argv_bytes = argv.iter().try_fold(0usize, |total, item| {
        total.checked_add(item.len().saturating_add(1))
    });
    let env_bytes = env.iter().try_fold(0usize, |total, (key, value)| {
        total.checked_add(key.len().saturating_add(value.len()).saturating_add(2))
    });
    if argv.len() > MAX_ARGV_ITEMS
        || argv_bytes.is_none_or(|bytes| bytes > MAX_ARGV_BYTES)
        || env.len() > MAX_ENV_PAIRS
        || env_bytes.is_none_or(|bytes| bytes > MAX_ENV_BYTES)
    {
        bail!("command shape exceeds bridge limits");
    }
    Ok(())
}

/// Run `c` to completion, draining stdout/stderr on threads (so a full pipe never
/// deadlocks) and killing the child if it outlives `deadline`. Mirrors the host's
/// `git::output_bounded`. A killed child yields `exit = -1`.
#[cfg(test)]
fn output_bounded(c: Command, deadline: Duration, cancel: &Arc<AtomicBool>) -> Result<ExecResult> {
    output_bounded_until(c, Instant::now() + deadline, cancel)
}

fn output_bounded_until(
    mut c: Command,
    deadline: Instant,
    cancel: &Arc<AtomicBool>,
) -> Result<ExecResult> {
    if Instant::now() >= deadline {
        bail!("bridge exec deadline elapsed before launch");
    }
    crate::plugin::proc::set_process_group(&mut c);
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().context("spawn")?;
    let stdout = child.stdout.take().context("child stdout")?;
    let stderr = child.stderr.take().context("child stderr")?;
    // Drain both pipes concurrently — a child that fills one while we block on the
    // other would otherwise deadlock, and killing on deadline needs the readers to
    // not be holding the process open.
    let (done_tx, done_rx) = channel();
    let stdout_capture = Arc::new(Mutex::new(CapturedOutput::default()));
    let stderr_capture = Arc::new(Mutex::new(CapturedOutput::default()));
    let out_state = stdout_capture.clone();
    let out_done = done_tx.clone();
    let out_h = match thegn_core::thread_name::try_spawn_named("thegn-br-stdout", move || {
        drain_capture(stdout, out_state);
        if let Err(error) = out_done.send(()) {
            tracing::debug!(%error, "stdout capture completion receiver closed");
        }
    }) {
        Ok(handle) => handle,
        Err(error) => {
            if let Err(kill_error) = child.kill() {
                tracing::debug!(%kill_error, "could not stop child after stdout reader failure");
            }
            if let Err(wait_error) = child.wait() {
                tracing::warn!(%wait_error, "could not reap child after stdout reader failure");
            }
            return Err(error).context("spawn stdout capture reader");
        }
    };
    let err_state = stderr_capture.clone();
    let err_done = done_tx;
    let err_h = match thegn_core::thread_name::try_spawn_named("thegn-br-stderr", move || {
        drain_capture(stderr, err_state);
        if let Err(error) = err_done.send(()) {
            tracing::debug!(%error, "stderr capture completion receiver closed");
        }
    }) {
        Ok(handle) => handle,
        Err(error) => {
            if let Err(kill_error) = child.kill() {
                tracing::debug!(%kill_error, "could not stop child after stderr reader failure");
            }
            if let Err(wait_error) = child.wait() {
                tracing::warn!(%wait_error, "could not reap child after stderr reader failure");
            }
            if out_h.join().is_err() {
                tracing::debug!("stdout capture reader panicked after stderr reader failure");
            }
            return Err(error).context("spawn stderr capture reader");
        }
    };
    let status = loop {
        match child.try_wait().context("wait")? {
            Some(s) => break Some(s),
            None if cancel.load(Ordering::Acquire) || Instant::now() >= deadline => {
                crate::plugin::proc::kill_group(child.id());
                if let Err(error) = child.wait() {
                    tracing::debug!(%error, "could not reap bridge child after cancellation or deadline");
                }
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let mut readers_remaining = 2;
    let mut readers_timed_out = false;
    while readers_remaining > 0 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            readers_timed_out = true;
            crate::plugin::proc::kill_group(child.id());
            break;
        }
        match done_rx.recv_timeout(remaining.min(Duration::from_secs(2))) {
            Ok(()) => readers_remaining -= 1,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                readers_timed_out = true;
                crate::plugin::proc::kill_group(child.id());
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                readers_timed_out = true;
                break;
            }
        }
    }
    if readers_timed_out {
        // Give group termination a brief bounded chance to close inherited pipes.
        while readers_remaining > 0 {
            match done_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(()) => readers_remaining -= 1,
                Err(_) => break,
            }
        }
    }
    if readers_remaining == 0 {
        if out_h.join().is_err() {
            return Err(anyhow!("stdout capture reader panicked"));
        }
        if err_h.join().is_err() {
            return Err(anyhow!("stderr capture reader panicked"));
        }
    }
    let mut stdout = stdout_capture.lock().unwrap().clone();
    let mut stderr = stderr_capture.lock().unwrap().clone();
    if readers_remaining > 0 {
        stdout.truncated = true;
        stderr.truncated = true;
    }
    Ok(ExecResult {
        stdout: String::from_utf8_lossy(&stdout.bytes).into_owned(),
        stdout_b64: Some(B64.encode(&stdout.bytes)),
        stderr: String::from_utf8_lossy(&stderr.bytes).into_owned(),
        exit: status.and_then(|s| s.code()).unwrap_or(-1),
        stdout_truncated: stdout.truncated,
        stderr_truncated: stderr.truncated,
    })
}

#[derive(Debug, Default, Clone)]
struct CapturedOutput {
    bytes: Vec<u8>,
    truncated: bool,
}

fn drain_capture(mut reader: impl Read, captured: Arc<Mutex<CapturedOutput>>) {
    drain_capture_inner(&mut reader, captured, None);
}

fn drain_capture_cancellable(
    mut reader: impl Read,
    captured: Arc<Mutex<CapturedOutput>>,
    output_exhausted: Arc<AtomicBool>,
) {
    drain_capture_inner(&mut reader, captured, Some(output_exhausted));
}

fn drain_capture_inner(
    reader: &mut impl Read,
    captured: Arc<Mutex<CapturedOutput>>,
    output_exhausted: Option<Arc<AtomicBool>>,
) {
    let mut chunk = [0_u8; 8192];
    loop {
        let count = match reader.read(&mut chunk) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if count == 0 {
            break;
        }
        let mut output = captured.lock().unwrap();
        let available = MAX_CAPTURE_BYTES - output.bytes.len();
        let kept = count.min(available);
        if kept > 0 {
            // Grow geometrically instead of exact-fitting every 8 KiB read,
            // but never reserve past the capture ceiling.
            let needed = output.bytes.len() + kept;
            if needed > output.bytes.capacity() {
                let capacity = needed
                    .max(output.bytes.capacity().saturating_mul(2))
                    .min(MAX_CAPTURE_BYTES);
                let additional = capacity - output.bytes.len();
                output.bytes.reserve_exact(additional);
            }
            output.bytes.extend_from_slice(&chunk[..kept]);
        }
        output.truncated |= kept < count;
        if output.truncated
            && let Some(output_exhausted) = &output_exhausted
        {
            output_exhausted.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    const TOKEN: &str = "ghp_aaaaaaaaaaaaaaaaaaaaaaaa";
    const SECRET_OUTPUT_SCRIPT: &str = "printf '%s\\n' 'fatal: GITHUB_TOKEN=ghp_aaaaaaaaaaaaaaaaaaaaaaaa' 'remote: https://user:hunter2pass@example.com/x.git' >&2; printf '%s\\n' 'ghp_aaaaaaaaaaaaaaaaaaaaaaaa'";

    #[test]
    fn owner_rpc_uses_the_supported_duplex_bridge_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        let client = connect();
        client
            .exec(&["git", "init", "-q"], Some(&path), &[])
            .unwrap();
        let registration = client.acquire_git_owner(&path).unwrap();
        assert_eq!(
            client
                .verify_git_owner(registration.capability.as_str())
                .unwrap(),
            registration
        );
        client
            .release_git_owner(registration.capability.as_str())
            .unwrap();
    }

    /// THE-3897: serve teardown must not wait out a contended owner acquire.
    #[test]
    fn disconnect_does_not_wait_for_a_contended_owner_acquire() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        let status = thegn_core::util::git_cmd(dir.path())
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(status.success());
        // Another thegn holder keeps the repository's mutation lock busy.
        let busy = thegn_core::util::try_lock_git_mutations(dir.path()).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (served, serve_returned) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Ok((socket, _)) = listener.accept() {
                serve_with_admission(socket.try_clone().unwrap(), socket, bridge_admission());
            }
            let _ = served.send(()); // receiver may have failed the test already
        });
        let socket = TcpStream::connect(addr).unwrap();
        let client =
            BridgeClient::new(socket.try_clone().unwrap(), socket.try_clone().unwrap()).unwrap();
        let (answered, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = answered.send(client.acquire_git_owner(&path).is_ok());
        });
        // Let the worker inspect the worktree and settle into the lock wait.
        assert!(
            answer.recv_timeout(Duration::from_millis(500)).is_err(),
            "acquire must still be waiting for the busy repository"
        );

        let disconnected = Instant::now();
        socket.shutdown(std::net::Shutdown::Both).unwrap();
        serve_returned
            .recv_timeout(Duration::from_secs(5))
            .expect("teardown must not wait out the 20 s owner lock budget");
        assert!(disconnected.elapsed() < Duration::from_secs(5));
        assert_eq!(answer.recv_timeout(Duration::from_secs(5)), Ok(false));
        drop(busy);
    }

    #[test]
    fn fs_coalescer_emits_leading_and_trailing_notes_with_bounded_paths() {
        let t0 = Instant::now();
        let mut coalescer = FsCoalescer::default();
        let first = coalescer.observe(t0, "create", &["a".into()]).unwrap();
        assert_eq!(first.paths, vec!["a"]);
        assert_eq!(first.kind, "create");
        assert!(
            coalescer
                .observe(t0 + Duration::from_millis(100), "create", &["b".into()])
                .is_none()
        );
        assert!(
            coalescer
                .flush_due(t0 + Duration::from_millis(200))
                .is_none()
        );
        let trailing = coalescer.flush_due(t0 + FS_EVENT_WINDOW).unwrap();
        assert_eq!(trailing.paths, vec!["b"]);
        assert_eq!(trailing.kind, "create");
        assert!(coalescer.flush_due(t0 + FS_EVENT_WINDOW).is_none());

        let mut coalescer = FsCoalescer::default();
        assert!(coalescer.observe(t0, "create", &["start".into()]).is_some());
        let many_paths: Vec<String> = (0..MAX_FS_EVENT_PATHS + 10)
            .map(|index| format!("path-{index}"))
            .collect();
        assert!(
            coalescer
                .observe(t0 + Duration::from_millis(10), "modify", &many_paths)
                .is_none()
        );
        assert!(
            coalescer
                .observe(
                    t0 + Duration::from_millis(20),
                    "modify",
                    &["path-0".into(), "path-0".into()],
                )
                .is_none()
        );
        assert!(
            coalescer
                .observe(t0 + Duration::from_millis(30), "remove", &["path-1".into()])
                .is_none()
        );
        let trailing = coalescer.flush_due(t0 + FS_EVENT_WINDOW).unwrap();
        assert!(trailing.paths.len() <= MAX_FS_EVENT_PATHS);
        assert_eq!(
            trailing.paths.iter().collect::<BTreeSet<_>>().len(),
            trailing.paths.len()
        );
        assert!(trailing.paths.iter().map(String::len).sum::<usize>() <= MAX_FS_EVENT_PATH_BYTES);
        assert_eq!(trailing.kind, "modify");

        let mut coalescer = FsCoalescer::default();
        assert!(coalescer.observe(t0, "modify", &["start".into()]).is_some());
        let long_paths: Vec<String> = (0..MAX_FS_EVENT_PATHS)
            .map(|index| format!("{index}-{}", "x".repeat(300)))
            .collect();
        assert!(
            coalescer
                .observe(t0 + Duration::from_millis(10), "modify", &long_paths)
                .is_none()
        );
        let trailing = coalescer.flush_due(t0 + FS_EVENT_WINDOW).unwrap();
        assert!(trailing.paths.iter().map(String::len).sum::<usize>() <= MAX_FS_EVENT_PATH_BYTES);
    }

    #[test]
    fn fs_event_flusher_exits_when_its_watcher_sender_drops() {
        let coalescer = Arc::new(Mutex::new(FsCoalescer::default()));
        let (nudge_tx, nudge_rx) = sync_channel(1);
        let output: Box<dyn Write + Send> = Box::new(Vec::<u8>::new());
        let writer: SharedWriter = Arc::new(Mutex::new(output));
        let coalescer_for_thread = coalescer.clone();
        let writer_for_thread = writer.clone();
        let flusher = std::thread::Builder::new()
            .name("bridge-fs-flush-test".into())
            .spawn(move || flush_watch_events(coalescer_for_thread, writer_for_thread, nudge_rx, 1))
            .unwrap();
        drop(nudge_tx);
        flusher
            .join()
            .expect("flusher exits after sender disconnects");
    }

    #[test]
    fn invalid_framing_closes_bridge_and_releases_all_subscribers() {
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        let pending: Pending = Arc::new(Mutex::new(HashMap::from([(7, request_tx)])));
        let (fs_tx, fs_rx) = sync_channel(FS_EVENT_DEPTH);
        let subs: Subs = Arc::new(Mutex::new(HashMap::from([(1, fs_tx)])));
        let (proc_tx, proc_rx) = sync_channel(PROC_EVENT_DEPTH);
        let procs: Procs = Arc::new(Mutex::new(HashMap::from([(1, proc_tx)])));
        let closed = Arc::new(AtomicBool::new(false));
        let mut wire = vec![b'x'; framing::MAX_HEADER_BYTES];
        wire.extend(framing::encode(r#"{"id":7,"ok":"must not dispatch"}"#));
        reader_loop(
            std::io::Cursor::new(wire),
            pending.clone(),
            subs.clone(),
            procs.clone(),
            closed.clone(),
        );
        assert!(closed.load(Ordering::SeqCst));
        assert!(matches!(request_rx.try_recv(), Ok(Err(_))));
        assert!(matches!(
            fs_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        assert!(matches!(
            proc_rx.try_recv(),
            Ok(ProcEvent::Exit { code: -1 })
        ));
        assert!(pending.lock().unwrap().is_empty());
        assert!(subs.lock().unwrap().is_empty());
        assert!(procs.lock().unwrap().is_empty());
    }

    #[test]
    fn host_reader_closes_bridge_on_frame_above_host_limit() {
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        let pending: Pending = Arc::new(Mutex::new(HashMap::from([(7, request_tx)])));
        let (fs_tx, fs_rx) = sync_channel(FS_EVENT_DEPTH);
        let subs: Subs = Arc::new(Mutex::new(HashMap::from([(1, fs_tx)])));
        let (proc_tx, proc_rx) = sync_channel(PROC_EVENT_DEPTH);
        let procs: Procs = Arc::new(Mutex::new(HashMap::from([(1, proc_tx)])));
        let closed = Arc::new(AtomicBool::new(false));
        let header = format!("Content-Length: {}\r\n\r\n", HOST_MAX_FRAME_LEN + 1);

        reader_loop(
            std::io::Cursor::new(header.into_bytes()),
            pending.clone(),
            subs.clone(),
            procs.clone(),
            closed.clone(),
        );

        assert!(closed.load(Ordering::SeqCst));
        assert!(matches!(request_rx.try_recv(), Ok(Err(_))));
        assert!(matches!(
            fs_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        assert!(matches!(proc_rx.try_recv(), Ok(ProcEvent::Exit { code: -1 })));
        assert!(pending.lock().unwrap().is_empty());
        assert!(subs.lock().unwrap().is_empty());
        assert!(procs.lock().unwrap().is_empty());
    }

    #[test]
    fn host_reader_accepts_20_mib_frame() {
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        let pending: Pending = Arc::new(Mutex::new(HashMap::from([(7, request_tx)])));
        let subs: Subs = Arc::new(Mutex::new(HashMap::new()));
        let procs: Procs = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let body = format!(r#"{{"id":7,"ok":"{}"}}"#, "x".repeat(20 * 1024 * 1024));

        reader_loop(
            std::io::Cursor::new(framing::encode(&body)),
            pending,
            subs,
            procs,
            closed.clone(),
        );

        assert_eq!(
            request_rx
                .try_recv()
                .unwrap()
                .unwrap()["ok"]
                .as_str()
                .unwrap()
                .len(),
            20 * 1024 * 1024
        );
        assert!(closed.load(Ordering::SeqCst));
    }

    #[test]
    fn host_frame_limit_covers_worst_case_batch_reply() {
        let nul = "\0".repeat(MAX_CAPTURE_BYTES);
        let b64_len = MAX_CAPTURE_BYTES.div_ceil(3) * 4;
        let b64 = "A".repeat(b64_len);
        let results = (0..MAX_BATCH_CMDS)
            .map(|_| ExecResult {
                stdout: nul.clone(),
                stdout_b64: Some(b64.clone()),
                stderr: nul.clone(),
                exit: 0,
                stdout_truncated: false,
                stderr_truncated: false,
            })
            .collect::<Vec<_>>();
        let mut response = typed_resp_ok(1, results);

        shrink_batch_for_frame(&mut response);
        let wire = serde_json::to_string(&response).unwrap();

        assert!(wire.len() <= HOST_MAX_FRAME_LEN, "{} bytes", wire.len());
    }

    #[test]
    fn fs_event_flood_is_bounded_and_never_blocks_reader() {
        let (tx, rx) = sync_channel(FS_EVENT_DEPTH);
        let subs: Subs = Arc::new(Mutex::new(HashMap::from([(1, tx)])));
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let procs: Procs = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let event = framing::encode(
            r#"{"method":"fs.event","params":{"watch_id":1,"paths":["a"],"kind":"modify"}}"#,
        );
        let mut wire = Vec::with_capacity(event.len() * 10_000);
        for _ in 0..10_000 {
            wire.extend_from_slice(&event);
        }

        reader_loop(std::io::Cursor::new(wire), pending, subs, procs, closed);

        let queued = rx.try_iter().count();
        assert!((1..=FS_EVENT_DEPTH).contains(&queued));
    }

    #[test]
    fn proc_exit_on_a_full_backlog_is_reported_as_terminal_overflow() {
        // THE-3321: a full receiver must not create a parked thread per exit.
        let (proc_tx, proc_rx) = sync_channel(2);
        for _ in 0..2 {
            proc_tx
                .try_send(ProcEvent::Out {
                    stream: "stdout".into(),
                    data: b"x".to_vec(),
                })
                .unwrap();
        }
        let procs: Procs = Arc::new(Mutex::new(HashMap::from([(1, proc_tx)])));
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let subs: Subs = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let body = serde_json::json!({
            "method": "proc.exit",
            "params": {"chan": 1, "code": 7}
        })
        .to_string();
        reader_loop(
            std::io::Cursor::new(framing::encode(&body)),
            pending,
            subs,
            procs,
            closed,
        );
        for _ in 0..2 {
            assert!(matches!(proc_rx.try_recv(), Ok(ProcEvent::Out { .. })));
        }
        assert!(matches!(
            proc_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn shutdown_delivers_exit_when_the_receiver_has_capacity() {
        let (proc_tx, proc_rx) = sync_channel(1);
        let procs: Procs = Arc::new(Mutex::new(HashMap::from([(1, proc_tx)])));
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let subs: Subs = Arc::new(Mutex::new(HashMap::new()));
        fail_all(&pending, &subs, &procs, &AtomicBool::new(false));
        assert_eq!(
            proc_rx.recv_timeout(Duration::from_secs(2)),
            Ok(ProcEvent::Exit { code: -1 })
        );
    }

    #[test]
    fn multiple_full_proc_receivers_do_not_park_exit_threads() {
        let receivers: Vec<_> = (0..MAX_PROCS_PER_CONNECTION * 2)
            .map(|chan| {
                let (tx, rx) = sync_channel(1);
                tx.try_send(ProcEvent::Out {
                    stream: "stdout".into(),
                    data: vec![chan as u8],
                })
                .unwrap();
                deliver_proc_exit(chan as u64, tx, 0);
                rx
            })
            .collect();
        for rx in receivers {
            assert!(matches!(rx.try_recv(), Ok(ProcEvent::Out { .. })));
            assert!(matches!(
                rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Disconnected)
            ));
        }
    }

    #[test]
    fn proc_out_backlog_overflow_drops_subscription_without_blocking_reader() {
        let (proc_tx, proc_rx) = sync_channel(PROC_EVENT_DEPTH);
        let procs: Procs = Arc::new(Mutex::new(HashMap::from([(1, proc_tx)])));
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let subs: Subs = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let body = serde_json::json!({
            "method": "proc.out",
            "params": {"chan": 1, "stream": "stdout", "data": B64.encode(b"x")}
        })
        .to_string();
        let frame = framing::encode(&body);
        let mut wire = Vec::new();
        for _ in 0..PROC_EVENT_DEPTH + 50 {
            wire.extend_from_slice(&frame);
        }

        reader_loop(
            std::io::Cursor::new(wire),
            pending,
            subs,
            procs.clone(),
            closed,
        );

        let mut received = 0;
        while let Ok(ProcEvent::Out { .. }) = proc_rx.try_recv() {
            received += 1;
        }
        assert_eq!(received, PROC_EVENT_DEPTH);
        assert!(matches!(
            proc_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        assert!(procs.lock().unwrap().is_empty());
    }

    #[test]
    fn invalid_framing_stops_agent_before_following_request() {
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut wire = b"Content-Length: nope\r\n\r\n".to_vec();
        wire.extend(framing::encode(
            r#"{"id":7,"method":"unknown","params":{}}"#,
        ));
        serve(std::io::Cursor::new(wire), Capture(written.clone()));
        assert!(written.lock().unwrap().is_empty());
    }

    #[test]
    fn env_timeout_uses_default_when_unset_or_invalid() {
        // A name no test sets — exercises the missing/blank fallback.
        assert_eq!(
            env_timeout("THEGN_NOPE_UNSET_TIMEOUT", 42),
            Duration::from_secs(42)
        );
    }

    #[test]
    fn read_timeout_is_shorter_than_the_write_default() {
        // The interactive read deadline must not exceed the write/default one, or
        // a stalled read would still block for the full write timeout.
        let c = connect();
        assert!(
            c.read_timeout <= c.timeout,
            "read_timeout {:?} should be <= write timeout {:?}",
            c.read_timeout,
            c.timeout
        );
    }

    /// Connect a client to a freshly-served agent over a loopback socket (a real
    /// duplex byte stream — the same shape ssh/sprite-exec stdio provides).
    fn connect() -> BridgeClient {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((sock, _)) = listener.accept() {
                serve(sock.try_clone().unwrap(), sock);
            }
        });
        let sock = TcpStream::connect(addr).unwrap();
        BridgeClient::new(sock.try_clone().unwrap(), sock).unwrap()
    }

    fn connect_with_admission(admission: Arc<AdmissionLimiter>) -> (BridgeClient, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((socket, _)) = listener.accept() {
                serve_with_admission(socket.try_clone().unwrap(), socket, admission);
            }
        });
        let socket = TcpStream::connect(addr).unwrap();
        (
            BridgeClient::new(socket.try_clone().unwrap(), socket.try_clone().unwrap()).unwrap(),
            socket,
        )
    }

    #[cfg(unix)]
    fn pid_alive(pid: i32) -> bool {
        // SAFETY: signal 0 only probes existence.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancellable_bridge_read_cleans_up_its_tree_and_allows_other_requests() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("descendant.pid");
        let pid_path = pid_file.to_string_lossy().into_owned();
        let client = Arc::new(connect());
        let cancel = BridgeCancelHandle::default();
        let worker_client = client.clone();
        let worker_cancel = cancel.clone();
        let read = std::thread::spawn(move || {
            worker_client.exec_read_cancellable(
                &[
                    "sh",
                    "-c",
                    &format!("sleep 30 & echo $! > '{pid_path}'; wait"),
                ],
                None,
                &[],
                &worker_cancel,
            )
        });
        let start = Instant::now();
        while !pid_file.exists() && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(pid_file.exists(), "descendant fixture started");
        let unrelated_client = client.clone();
        let unrelated = std::thread::spawn(move || {
            unrelated_client.exec(&["sh", "-c", "sleep 0.25; printf unrelated"], None, &[])
        });
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        cancel.cancel();
        assert_eq!(
            read.join().unwrap().unwrap(),
            CancellableExecOutcome::Canceled
        );
        assert!(
            !pid_alive(pid),
            "descendant must be gone after acknowledgement"
        );
        assert_eq!(unrelated.join().unwrap().unwrap().stdout, "unrelated");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancellable_bridge_read_reports_timeout_and_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let timeout_pid_file = dir.path().join("timeout-descendant.pid");
        let timeout_pid_path = timeout_pid_file.to_string_lossy().into_owned();
        let mut client = connect();
        client.read_timeout = Duration::from_millis(100);
        let timeout = client
            .exec_read_cancellable(
                &[
                    "sh",
                    "-c",
                    &format!("sleep 30 & echo $! > '{timeout_pid_path}'; wait"),
                ],
                None,
                &[],
                &BridgeCancelHandle::default(),
            )
            .unwrap();
        assert_eq!(timeout, CancellableExecOutcome::TimedOut);
        let timeout_pid: i32 = std::fs::read_to_string(&timeout_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            !pid_alive(timeout_pid),
            "timeout descendant is gone at reply"
        );

        let truncated_pid_file = dir.path().join("truncated-descendant.pid");
        let truncated_pid_path = truncated_pid_file.to_string_lossy().into_owned();
        client.read_timeout = Duration::from_secs(5);
        let truncated = client.exec_read_cancellable(
            &[
                "sh",
                "-c",
                &format!(
                    "sleep 30 & echo $! > '{truncated_pid_path}'; head -c 2097152 /dev/zero; wait"
                ),
            ],
            None,
            &[],
            &BridgeCancelHandle::default(),
        ).unwrap();
        assert_eq!(truncated, CancellableExecOutcome::Truncated);
        let truncated_pid: i32 = std::fs::read_to_string(&truncated_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            !pid_alive(truncated_pid),
            "truncated descendant is gone at reply"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancellable_bridge_read_applies_caller_deadline_and_capture_limit_after_cleanup() {
        let client = connect();
        let limited = client
            .exec_read_cancellable_while_with_limits(
                &["sh", "-c", "printf four"],
                None,
                &[],
                &BridgeCancelHandle::default(),
                Duration::from_secs(2),
                2,
                || false,
            )
            .unwrap();
        assert_eq!(limited, CancellableExecOutcome::Truncated);

        let timed_out = client
            .exec_read_cancellable_while_with_limits(
                &["sh", "-c", "sleep 30"],
                None,
                &[],
                &BridgeCancelHandle::default(),
                Duration::from_millis(50),
                MAX_CAPTURE_BYTES,
                || false,
            )
            .unwrap();
        assert_eq!(timed_out, CancellableExecOutcome::TimedOut);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn duplicate_cancellable_request_id_keeps_the_original_registration() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("duplicate-live.pid");
        let pid_path = pid_file.to_string_lossy().into_owned();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            serve(socket.try_clone().unwrap(), socket);
        });
        let mut socket = TcpStream::connect(addr).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let params = CancellableExecParams {
            argv: vec![
                "sh".into(),
                "-c".into(),
                format!("sleep 30 & echo $! > '{pid_path}'; wait"),
            ],
            cwd: None,
            env: Vec::new(),
            timeout_ms: 10_000,
        };
        let request = serde_json::to_string(&Request {
            id: 44,
            method: "exec.read.cancellable".into(),
            params: serde_json::to_value(params).unwrap(),
        })
        .unwrap();
        socket.write_all(&framing::encode(&request)).unwrap();
        socket.write_all(&framing::encode(&request)).unwrap();
        let started = Instant::now();
        while !pid_file.exists() && started.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(pid_file.exists(), "original request started");
        let cancel = serde_json::to_string(&Request {
            id: 45,
            method: "exec.cancel".into(),
            params: serde_json::to_value(CancelExecParams { request_id: 44 }).unwrap(),
        })
        .unwrap();
        socket.write_all(&framing::encode(&cancel)).unwrap();
        let mut frames = FramedReader::new(socket.try_clone().unwrap());
        let response = frames.read_message().unwrap().unwrap();
        let response: Response = serde_json::from_str(&response).unwrap();
        assert_eq!(response.id, 44);
        assert_eq!(
            serde_json::from_value::<CancellableExecOutcome>(response.ok.unwrap()).unwrap(),
            CancellableExecOutcome::Canceled
        );
        assert!(
            frames.read_message().is_err(),
            "duplicate id must not receive a competing terminal response"
        );
    }

    #[test]
    fn cancellable_bridge_read_is_unavailable_on_an_old_agent_and_exec_still_works() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut framed = FramedReader::new(socket.try_clone().unwrap());
            let request = framed.read_message().unwrap().unwrap();
            let request: Request = serde_json::from_str(&request).unwrap();
            let unknown = serde_json::to_string(&resp_err(
                request.id,
                "unknown method: exec.read.cancellable".into(),
            ))
            .unwrap();
            socket.write_all(&framing::encode(&unknown)).unwrap();
            let request = framed.read_message().unwrap().unwrap();
            let request: Request = serde_json::from_str(&request).unwrap();
            assert_eq!(request.method, "exec");
            let response = serde_json::to_string(&resp_ok(
                request.id,
                ExecResult {
                    stdout: "legacy".into(),
                    stdout_b64: Some(B64.encode(b"legacy")),
                    stderr: String::new(),
                    exit: 0,
                    stdout_truncated: false,
                    stderr_truncated: false,
                },
            ))
            .unwrap();
            socket.write_all(&framing::encode(&response)).unwrap();
        });
        let socket = TcpStream::connect(addr).unwrap();
        let client = BridgeClient::new(socket.try_clone().unwrap(), socket).unwrap();
        assert_eq!(
            client
                .exec_read_cancellable(
                    &["git", "status"],
                    None,
                    &[],
                    &BridgeCancelHandle::default(),
                )
                .unwrap(),
            CancellableExecOutcome::Unavailable
        );
        assert_eq!(
            client.exec(&["git", "status"], None, &[]).unwrap().stdout,
            "legacy"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancellable_bridge_read_fails_if_transport_drops_during_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("cleanup-descendant.pid");
        let pid_path = pid_file.to_string_lossy().into_owned();
        let (client, transport) = connect_with_admission(bridge_admission());
        let client = Arc::new(client);
        let worker_client = client.clone();
        let cancel = BridgeCancelHandle::default();
        let worker_cancel = cancel.clone();
        let read = std::thread::spawn(move || {
            worker_client.exec_read_cancellable(
                &[
                    "sh",
                    "-c",
                    &format!("sleep 30 & echo $! > '{pid_path}'; wait"),
                ],
                None,
                &[],
                &worker_cancel,
            )
        });
        let start = Instant::now();
        while !pid_file.exists() && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(pid_file.exists(), "cleanup fixture started");
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        cancel.cancel();
        std::thread::sleep(Duration::from_millis(10));
        transport.shutdown(std::net::Shutdown::Both).unwrap();
        assert!(read.join().unwrap().is_err());
        let reaped = Instant::now();
        while pid_alive(pid) && reaped.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !pid_alive(pid),
            "server cleans up the process tree after link loss"
        );
    }

    #[test]
    fn bridge_admission_acknowledges_cancellation_while_request_is_queued_over_wire() {
        let admission = Arc::new(AdmissionLimiter::default());
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (started_tx, started_rx) = channel();
        for _ in 0..MAX_BRIDGE_WORK {
            let gate = gate.clone();
            let started = started_tx.clone();
            admission
                .submit(Arc::new(AtomicBool::new(false)), move || {
                    started.send(()).unwrap();
                    let (lock, cv) = &*gate;
                    let open = lock.lock().unwrap();
                    drop(cv.wait_while(open, |open| !*open).unwrap());
                })
                .unwrap();
        }
        for _ in 0..MAX_BRIDGE_WORK {
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let (client, _transport) = connect_with_admission(admission.clone());
        let cancel = BridgeCancelHandle::default();
        let worker_cancel = cancel.clone();
        let read = std::thread::spawn(move || {
            client.exec_read_cancellable(
                &["sh", "-c", "printf should-not-run"],
                None,
                &[],
                &worker_cancel,
            )
        });
        let queued_at = Instant::now();
        while admission.queue.lock().unwrap().jobs.is_empty()
            && queued_at.elapsed() < Duration::from_secs(2)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(admission.queue.lock().unwrap().jobs.len(), 1);
        cancel.cancel();
        assert_eq!(
            read.join().unwrap().unwrap(),
            CancellableExecOutcome::Canceled
        );
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }

    /// Read events until the first stdout line parses as a pid.
    #[cfg(unix)]
    fn first_pid(rx: &Receiver<ProcEvent>) -> i32 {
        let mut text = String::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(5)).expect("pid line") {
                ProcEvent::Out { stream, data } if stream == "stdout" => {
                    text.push_str(&String::from_utf8_lossy(&data));
                    if let Some(l) = text.lines().next().filter(|_| text.contains('\n')) {
                        return l.trim().parse().expect("pid");
                    }
                }
                ProcEvent::Out { .. } => {}
                ProcEvent::Exit { .. } => panic!("exited before pid"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn proc_kill_terminates_a_child_that_ignores_stdin_eof() {
        let c = connect();
        let (chan, rx) = c
            .spawn_proc(&["sh", "-c", "echo $$; exec sleep 60"], None, &[])
            .unwrap();
        let pid = first_pid(&rx);
        let t = Instant::now();
        let out = c.proc_kill(chan).unwrap();
        assert!(matches!(out, ProcKillOutcome::Terminated { .. }), "{out:?}");
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(!pid_alive(pid), "sleep must be dead and reaped");
        // The terminal event was delivered before the kill ack.
        let mut saw_exit = false;
        while let Ok(ev) = rx.try_recv() {
            saw_exit |= matches!(ev, ProcEvent::Exit { .. });
        }
        assert!(saw_exit, "Exit must precede the proc.kill response");
    }

    #[cfg(unix)]
    #[test]
    fn proc_kill_escalates_to_sigkill_for_a_term_ignoring_tree() {
        let c = connect();
        let (chan, rx) = c
            .spawn_proc(
                &[
                    "sh",
                    "-c",
                    "trap '' TERM; sleep 60 & echo $$; while :; do sleep 1; done",
                ],
                None,
                &[],
            )
            .unwrap();
        let pid = first_pid(&rx);
        let out = c.proc_kill(chan).unwrap();
        assert!(matches!(out, ProcKillOutcome::Killed { .. }), "{out:?}");
        assert!(!pid_alive(pid));
    }

    #[cfg(unix)]
    #[test]
    fn natural_exit_reaps_a_pipe_holding_grandchild_and_reports_exit() {
        let c = connect();
        // The leader exits at once; the backgrounded sleep inherits the pipes.
        let (chan, rx) = c
            .spawn_proc(&["sh", "-c", "sleep 60 & echo $!"], None, &[])
            .unwrap();
        let grandchild = first_pid(&rx);
        let mut exited = false;
        while let Ok(ev) = rx.recv_timeout(Duration::from_secs(5)) {
            if matches!(ev, ProcEvent::Exit { .. }) {
                exited = true;
                break;
            }
        }
        assert!(exited, "Exit must not wait on the grandchild's pipes");
        let t = Instant::now();
        while pid_alive(grandchild) && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!pid_alive(grandchild), "descendant must be killed");
        assert_eq!(c.proc_kill(chan).unwrap(), ProcKillOutcome::Gone);
    }

    #[cfg(unix)]
    #[test]
    fn proc_kill_on_an_unknown_channel_is_gone() {
        let c = connect();
        assert_eq!(c.proc_kill(987_654).unwrap(), ProcKillOutcome::Gone);
    }

    #[cfg(unix)]
    #[test]
    fn a_live_channel_id_cannot_be_respawned() {
        let c = connect();
        let (chan, rx) = c.spawn_proc(&["cat"], None, &[]).unwrap();
        let params = serde_json::to_value(SpawnParams {
            chan,
            argv: vec!["cat".into()],
            cwd: None,
            env: vec![],
        })
        .unwrap();
        assert!(c.call("proc.spawn", params).is_err());
        // The original generation is intact and still killable.
        assert!(matches!(
            c.proc_kill(chan).unwrap(),
            ProcKillOutcome::Terminated { .. }
        ));
        drop(rx);
    }

    #[cfg(unix)]
    #[test]
    fn connection_close_kills_and_reaps_every_process_tree() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            serve(sock.try_clone().unwrap(), sock);
        });
        let sock = TcpStream::connect(addr).unwrap();
        let c = BridgeClient::new(sock.try_clone().unwrap(), sock.try_clone().unwrap()).unwrap();
        let (_chan, rx) = c
            .spawn_proc(
                &[
                    "sh",
                    "-c",
                    "trap '' TERM; echo $$; while :; do sleep 1; done",
                ],
                None,
                &[],
            )
            .unwrap();
        let pid = first_pid(&rx);
        sock.shutdown(std::net::Shutdown::Both).unwrap();
        let t = Instant::now();
        server.join().unwrap(); // serve returns only after the bounded teardown
        assert!(t.elapsed() < Duration::from_secs(6));
        assert!(!pid_alive(pid), "teardown must kill and reap the tree");
    }

    #[cfg(unix)]
    #[test]
    fn connection_close_cancels_exec_and_releases_admission() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            serve(sock.try_clone().unwrap(), sock);
        });
        let mut sock = TcpStream::connect(addr).unwrap();
        let marker =
            std::env::temp_dir().join(format!("tg-bridge-exec-pid-{}", std::process::id()));
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("could not clear exec pid marker: {error}"),
        }
        let command = format!("echo $$ > {}; exec sleep 30", marker.display());
        let req = Request {
            id: 1,
            method: "exec".into(),
            params: serde_json::json!({
                "argv": ["sh", "-c", command],
                "cwd": null,
                "env": []
            }),
        };
        let baseline = bridge_admission().active.load(Ordering::Acquire);
        let body = serde_json::to_string(&req).unwrap();
        sock.write_all(&framing::encode(&body)).unwrap();
        sock.flush().unwrap();
        let start = Instant::now();
        let mut pid = None;
        while pid.is_none() && start.elapsed() < Duration::from_secs(3) {
            pid = match std::fs::read_to_string(&marker) {
                Ok(contents) => contents.trim().parse::<i32>().ok(),
                Err(_) => None,
            };
            if pid.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            pid.is_some(),
            "exec worker must write a parseable pid before disconnect"
        );
        let pid = pid.unwrap();
        sock.shutdown(std::net::Shutdown::Both).unwrap();
        server.join().unwrap();
        let reap_start = Instant::now();
        while pid_alive(pid) && reap_start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !pid_alive(pid),
            "connection close must kill and reap exec process"
        );
        let permit_start = Instant::now();
        while bridge_admission().active.load(Ordering::Acquire) > baseline
            && permit_start.elapsed() < Duration::from_secs(3)
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            bridge_admission().active.load(Ordering::Acquire) <= baseline,
            "cancelled exec must release its admission permit"
        );
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("could not remove exec pid marker: {error}"),
        }
    }

    #[test]
    fn exec_roundtrip_success_and_failure() {
        let c = connect();
        let r = c.exec(&["echo", "hello-bridge"], None, &[]).unwrap();
        assert_eq!(r.exit, 0);
        assert_eq!(r.stdout.trim(), "hello-bridge");
        // Non-zero exit is reported (not an RPC error).
        let r2 = c.exec(&["sh", "-c", "exit 3"], None, &[]).unwrap();
        assert_eq!(r2.exit, 3);
        // Many sequential calls reuse the one connection.
        for i in 0..5 {
            let r = c
                .exec(&["sh", "-c", &format!("echo {i}")], None, &[])
                .unwrap();
            assert_eq!(r.stdout.trim(), i.to_string());
        }
    }

    #[test]
    fn exec_roundtrip_preserves_arbitrary_stdout_bytes() {
        let c = connect();
        let result = c
            .exec(&["sh", "-c", "printf '\\000\\037\\377\\n'"], None, &[])
            .unwrap();
        assert_eq!(result.stdout_bytes().unwrap(), [0x00, 0x1f, 0xff, b'\n']);
        assert_eq!(result.stdout, "\0\u{1f}\u{fffd}\n");

        let batch = c
            .exec_batch(
                &[vec![
                    "sh".into(),
                    "-c".into(),
                    "printf 'left\\037right\\000next\\n'".into(),
                ]],
                &[],
            )
            .unwrap();
        assert_eq!(batch[0].exit, 0);
        assert_eq!(batch[0].stdout.as_bytes(), b"left\x1fright\0next\n");

        let malformed_batch = c.exec_batch(
            &[vec![
                "sh".into(),
                "-c".into(),
                "printf '\\000\\037\\377\\n'".into(),
            ]],
            &[],
        );
        assert!(
            format!("{:#}", malformed_batch.unwrap_err()).contains("not valid UTF-8"),
            "invalid UTF-8 must reject the whole batch"
        );
    }

    #[test]
    fn exec_result_rejects_missing_or_malformed_byte_protocol() {
        let missing: ExecResult = serde_json::from_value(serde_json::json!({
            "stdout": "old peer", "stderr": "", "exit": 0
        }))
        .unwrap();
        assert!(
            missing
                .stdout_bytes()
                .unwrap_err()
                .to_string()
                .contains("missing byte-exact")
        );

        let malformed = ExecResult {
            stdout_b64: Some("!".into()),
            ..missing
        };
        assert!(
            malformed
                .stdout_bytes()
                .unwrap_err()
                .to_string()
                .contains("malformed base64")
        );
    }

    #[test]
    fn fs_read_range_roundtrip_preserves_binary_bytes_and_rejects_unsafe_reads() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("document.bin");
        std::fs::write(&file, [0, 255, 1, 2, 3, 4]).unwrap();
        let client = connect();
        let chunk = client.read_range(file.to_str().unwrap(), 2, 3).unwrap();
        assert_eq!(chunk.offset, 2);
        assert_eq!(chunk.total_len, 6);
        assert_eq!(chunk.bytes, [1, 2, 3]);
        assert!(chunk.modified_ns.is_some());
        assert!(client.read_range(file.to_str().unwrap(), 7, 1).is_err());
        assert!(client.read_range(file.to_str().unwrap(), 0, 0).is_err());
        assert!(
            client
                .read_range(file.to_str().unwrap(), 0, MAX_FS_READ_BYTES + 1)
                .is_err()
        );

        #[cfg(unix)]
        {
            let link = temp.path().join("link.bin");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(client.read_range(link.to_str().unwrap(), 0, 1).is_err());
        }
    }

    #[test]
    fn exec_rejects_oversized_argv_before_spawning() {
        let marker = std::env::temp_dir().join(format!("tg-bridge-shape-{}", std::process::id()));
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("could not clear argv marker: {error}"),
        }
        let touch = format!("touch {}", marker.display());
        let padding = "x".repeat(90 * 1024);
        let argv = vec![
            "sh",
            "-c",
            touch.as_str(),
            padding.as_str(),
            padding.as_str(),
            padding.as_str(),
        ];
        let client = connect();
        let error = client
            .exec(&argv, None, &[])
            .expect_err("oversized argv must be rejected");
        assert!(
            error
                .to_string()
                .contains("command shape exceeds bridge limits")
        );
        assert!(
            !marker.exists(),
            "rejected argv must never spawn the command"
        );
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("could not remove argv marker: {error}"),
        }
    }

    #[test]
    fn exec_batch_rejects_one_oversized_command_as_a_whole() {
        let marker =
            std::env::temp_dir().join(format!("tg-bridge-batch-shape-{}", std::process::id()));
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("could not clear batch marker: {error}"),
        }
        let touch = format!("touch {}", marker.display());
        let padding = "x".repeat(90 * 1024);
        let client = connect();
        let error = client
            .exec_batch(
                &[
                    vec!["sh".into(), "-c".into(), touch],
                    vec!["true".into(), padding.clone(), padding.clone(), padding],
                ],
                &[],
            )
            .expect_err("the complete batch must be rejected before its first command");
        assert!(
            error
                .to_string()
                .contains("command shape exceeds bridge limits")
        );
        assert!(!marker.exists(), "no command in a rejected batch may run");
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("could not remove batch marker: {error}"),
        }
    }

    #[test]
    fn proc_spawn_rejects_oversized_environment() {
        let client = connect();
        let error = client
            .spawn_proc(
                &["cat"],
                None,
                &[("BRIDGE_TEST".into(), "x".repeat(MAX_ENV_BYTES))],
            )
            .expect_err("oversized env must be rejected before spawning");
        assert!(
            error
                .to_string()
                .contains("command shape exceeds bridge limits")
        );
    }

    #[test]
    fn per_connection_proc_spawn_limit_rejects_overflow_and_keeps_existing_channels_live() {
        let client = connect();
        let mut channels = Vec::new();
        for _ in 0..MAX_PROCS_PER_CONNECTION {
            channels.push(client.spawn_proc(&["cat"], None, &[]).unwrap());
        }
        let error = client
            .spawn_proc(&["cat"], None, &[])
            .expect_err("the first channel beyond the cap must fail");
        assert!(error.to_string().contains("proc.spawn capacity exhausted"));
        for (chan, rx) in &channels {
            client.proc_stdin(*chan, b"still-live").unwrap();
            let event = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(event, ProcEvent::Out { data, .. } if data == b"still-live"));
        }
        for (chan, _) in channels {
            client.proc_kill(chan).unwrap();
        }
    }

    #[test]
    fn dropped_watches_free_their_agent_slots() {
        // THE-3321: re-watching must not exhaust the per-connection cap when
        // the previous watches were dropped.
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().to_str().unwrap().to_owned();
        let client = connect();
        for _ in 0..MAX_WATCHERS_PER_CONNECTION * 2 + 1 {
            drop(client.watch(&path).expect("a dropped watch frees its slot"));
        }
        let live = client.watch(&path).unwrap();
        std::fs::write(temp.path().join("observed"), b"change").unwrap();
        assert!(live.recv_timeout(Duration::from_secs(3)).is_ok());
    }

    #[test]
    fn dropping_watch_sends_unwatch_without_a_later_watch_call() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (unwatch_tx, unwatch_rx) = channel();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let writer: SharedWriter = Arc::new(Mutex::new(Box::new(stream.try_clone().unwrap())));
            let mut reader = FramedReader::new(stream);
            while let Ok(Some(body)) = reader.read_message() {
                let request: Request = serde_json::from_str(&body).unwrap();
                if request.method == "fs.unwatch" {
                    let _ = unwatch_tx.send(request.params);
                }
                write_frame(&writer, &resp_ok(request.id, serde_json::json!({})));
            }
        });
        let stream = TcpStream::connect(addr).unwrap();
        let client = BridgeClient::new(stream.try_clone().unwrap(), stream).unwrap();
        drop(client.watch("/tmp").unwrap());
        let params = unwatch_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("drop must release the watch on the still-open bridge");
        assert_eq!(params, serde_json::json!({ "watch_id": 1 }));
        client.close(Duration::from_secs(1));
    }

    #[test]
    fn fs_unwatch_is_idempotent_and_rejects_bad_params() {
        let mut watchers = HashMap::new();
        let req = Request {
            id: 3,
            method: "fs.unwatch".into(),
            params: serde_json::json!({ "watch_id": 42 }),
        };
        let response = unwatch_response(&req, &mut watchers);
        assert_eq!(response.ok, Some(serde_json::json!({ "removed": false })));
        let bad = Request {
            id: 4,
            method: "fs.unwatch".into(),
            params: serde_json::json!({}),
        };
        assert!(
            unwatch_response(&bad, &mut watchers)
                .err
                .is_some_and(|e| e.starts_with("bad fs.unwatch params"))
        );
    }

    #[test]
    fn per_connection_watch_limit_rejects_overflow_and_keeps_existing_watchers_live() {
        let dir = std::env::temp_dir().join(format!("tg-bridge-watch-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let client = connect();
        let mut watchers = Vec::new();
        for _ in 0..MAX_WATCHERS_PER_CONNECTION {
            watchers.push(client.watch(dir.to_str().unwrap()).unwrap());
        }
        let error = client
            .watch(dir.to_str().unwrap())
            .expect_err("the first watcher beyond the cap must fail");
        assert!(error.to_string().contains("fs.watch capacity exhausted"));
        std::fs::write(dir.join("observed"), b"change").unwrap();
        for watcher in &watchers {
            assert!(watcher.recv_timeout(Duration::from_secs(3)).is_ok());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn exec_git_status_parses_like_cli() {
        // Prove the git-over-bridge path: run git in a temp repo via exec, and the
        // existing CliGit porcelain parse shape works on the returned stdout.
        let dir = std::env::temp_dir().join(format!("tg-bridge-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test tmp cleanup
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_string_lossy().into_owned();
        let c = connect();
        assert_eq!(
            c.exec(&["git", "init", "-q"], Some(&d), &[]).unwrap().exit,
            0
        );
        std::fs::write(dir.join("new.rs"), b"fn main(){}").unwrap();
        let r = c
            .exec(
                &["git", "-C", &d, "status", "--porcelain=v1", "-z"],
                None,
                &[],
            )
            .unwrap();
        assert_eq!(r.exit, 0);
        // Untracked file shows as "?? new.rs" in porcelain.
        assert!(r.stdout.contains("?? new.rs"), "porcelain: {:?}", r.stdout);
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test tmp cleanup
    }

    #[test]
    fn is_on_loop_thread_is_false_off_the_recorded_loop() {
        // A freshly spawned thread was never recorded as the event loop, so the
        // guard reads false there regardless of global `LOOP_THREAD` state — the
        // property the blocking-I/O seams rely on. (No `note_loop_thread` here,
        // to avoid polluting the process-global for parallel tests.)
        assert!(!std::thread::spawn(is_on_loop_thread).join().unwrap());
    }

    #[test]
    fn exec_batch_runs_all_in_one_round_trip_and_preserves_order() {
        let c = connect();
        let r = c
            .exec_batch(
                &[
                    vec!["echo".into(), "first".into()],
                    vec!["sh".into(), "-c".into(), "exit 7".into()],
                    vec!["echo".into(), "third".into()],
                ],
                &[],
            )
            .unwrap();
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].stdout.trim(), "first");
        assert_eq!(r[0].exit, 0);
        // A non-zero exit is data, not an error — the batch still returns it.
        assert_eq!(r[1].exit, 7);
        assert_eq!(r[2].stdout.trim(), "third");
    }

    #[test]
    fn exec_batch_keeps_empty_argv_as_a_per_command_failure() {
        let c = connect();
        let results = c
            .exec_batch(
                &[
                    vec!["echo".into(), "first".into()],
                    Vec::new(),
                    vec!["echo".into(), "third".into()],
                ],
                &[],
            )
            .unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].stdout.trim(), "first");
        assert_eq!(results[1].exit, -1);
        assert_eq!(results[2].stdout.trim(), "third");
    }

    #[test]
    fn exec_batch_stops_at_its_total_deadline() {
        // THE-3321: the client gives up after its read timeout; the agent must
        // not keep running up to 5 × 90 s of commands after that.
        let req = Request {
            id: 1,
            method: "exec.batch".into(),
            params: serde_json::json!({
                "cmds": vec![vec!["sleep".to_string(), "5".to_string()]; 3],
                "env": [],
                "deadline_ms": 300,
            }),
        };
        let started = Instant::now();
        let response = exec_batch_response(
            &req,
            &Arc::new(AtomicBool::new(false)),
            batch_deadline(&req),
        );
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "batch ran {:?} past a 300 ms budget",
            started.elapsed()
        );
        assert!(
            response
                .err
                .as_deref()
                .is_some_and(|e| e.contains("total deadline")),
            "unexpected response error: {:?}",
            response.err.as_deref()
        );
    }

    #[test]
    fn queued_exec_batch_does_not_launch_after_its_deadline() {
        let limiter = Arc::new(AdmissionLimiter::with_queue_wait(Duration::from_secs(2)));
        // Fill every worker slot with a job that blocks until released: queued
        // work is drained by a finishing worker, not by a bare permit drop.
        let (release_tx, release_rx) = channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        for _ in 0..MAX_BRIDGE_WORK {
            let release_rx = release_rx.clone();
            limiter
                .submit(Arc::new(AtomicBool::new(false)), move || {
                    let _ = release_rx
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .recv();
                })
                .unwrap();
        }
        let marker = std::env::temp_dir().join(format!("tg-batch-deadline-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let req = Request {
            id: 1,
            method: "exec.batch".into(),
            params: serde_json::json!({
                "cmds": [["touch", marker.to_string_lossy()]],
                "deadline_ms": 40,
            }),
        };
        let deadline = batch_deadline(&req);
        let (done_tx, done_rx) = channel();
        limiter
            .submit(Arc::new(AtomicBool::new(false)), move || {
                let response =
                    exec_batch_response(&req, &Arc::new(AtomicBool::new(false)), deadline);
                let _ = done_tx.send(response);
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        drop(release_tx);
        let response = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            response
                .err
                .as_deref()
                .is_some_and(|e| e.contains("deadline"))
        );
        assert!(
            !marker.exists(),
            "queued command launched after its deadline"
        );
    }

    #[test]
    fn typed_response_is_serialized_only_when_written() {
        use std::sync::atomic::AtomicUsize;

        struct Counted(Arc<AtomicUsize>);
        impl Serialize for Counted {
            fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                self.0.fetch_add(1, Ordering::SeqCst);
                serializer.serialize_str("payload")
            }
        }
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let count = Arc::new(AtomicUsize::new(0));
        let response = typed_resp_ok(7, Counted(count.clone()));
        assert_eq!(count.load(Ordering::SeqCst), 0);
        let captured = Arc::new(Mutex::new(Vec::new()));
        let writer: SharedWriter = Arc::new(Mutex::new(Box::new(Capture(captured.clone()))));
        write_frame(&writer, &response);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let bytes = captured.lock().unwrap().clone();
        let mut framed = FramedReader::new(std::io::Cursor::new(bytes));
        assert_eq!(
            framed.read_message().unwrap().as_deref(),
            Some(r#"{"id":7,"ok":"payload"}"#)
        );
    }

    #[test]
    fn positional_batch_params_preserve_zero_deadline() {
        let marker = std::env::temp_dir().join(format!(
            "tg-batch-positional-deadline-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&marker);
        let req = Request {
            id: 1,
            method: "exec.batch".into(),
            params: serde_json::json!([
                [["touch", marker.to_string_lossy()]],
                [],
                0
            ]),
        };
        let started = Instant::now();
        let deadline = batch_deadline(&req);
        assert!(
            deadline.duration_since(started) < Duration::from_secs(2),
            "positional deadline_ms fell back to the 20s default"
        );
        let response = exec_batch_response(
            &req,
            &Arc::new(AtomicBool::new(false)),
            deadline,
        );
        assert!(
            response
                .err
                .as_deref()
                .is_some_and(|e| e.contains("total deadline")),
            "unexpected response error: {:?}",
            response.err.as_deref()
        );
        assert!(
            !marker.exists(),
            "command started despite a zero batch deadline"
        );
    }

    #[test]
    fn batch_deadline_reads_the_field_without_cloning_valid_params() {
        use super::test_alloc::measure;
        let env: Vec<(String, String)> = (0..4)
            .map(|index| (format!("K{index}"), "e".repeat(15_000)))
            .collect();
        let long_arg = "a".repeat(2_000);
        let cmds: Vec<Vec<String>> = (0..MAX_BATCH_CMDS)
            .map(|_| vec!["true".to_string(), long_arg.clone()])
            .collect();
        let payload_bytes = (env.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>()
            + cmds.iter().flatten().map(String::len).sum::<usize>())
            as u64;
        let req = Request {
            id: 1,
            method: "exec.batch".into(),
            params: serde_json::json!({
                "cmds": cmds,
                "env": env,
                "deadline_ms": 25,
            }),
        };
        let started = Instant::now();
        let (deadline, counts) = measure(|| batch_deadline(&req));
        assert!(
            deadline.duration_since(started) < Duration::from_secs(2),
            "batch_deadline fell back to the 20s default"
        );
        assert!(
            counts.requested_bytes < payload_bytes,
            "batch_deadline allocated {} bytes for {} bytes of valid params",
            counts.requested_bytes,
            payload_bytes
        );
    }

    #[test]
    fn exec_batch_within_its_deadline_returns_every_result() {
        let req = Request {
            id: 1,
            method: "exec.batch".into(),
            params: serde_json::json!({
                "cmds": [["true"], ["false"]],
                "deadline_ms": 10_000,
            }),
        };
        let response = exec_batch_response(
            &req,
            &Arc::new(AtomicBool::new(false)),
            batch_deadline(&req),
        );
        let results = response.ok.unwrap();
        assert_eq!(
            results.iter().map(|r| r.exit).collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    #[test]
    fn exec_batch_reuses_the_shared_env_instead_of_cloning_it_per_command() {
        use super::test_alloc::measure;
        let env: Vec<(String, String)> = (0..4)
            .map(|index| (format!("K{index}"), "x".repeat(15_000)))
            .collect();
        let env_bytes = (env.len() * 15_000) as u64;
        let params = BatchParams {
            cmds: vec![vec!["true".to_string()]; MAX_BATCH_CMDS],
            env,
            deadline_ms: Some(10_000),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let batch_end = Instant::now() + Duration::from_secs(10);
        let (response, counts) = measure(|| {
            exec_batch_commands(
                1,
                params,
                &cancel,
                batch_end,
                Duration::from_secs(10),
                |_params, _until| {
                    Ok(ExecResult {
                        stdout: String::new(),
                        stdout_b64: Some(String::new()),
                        stderr: String::new(),
                        exit: 0,
                        stdout_truncated: false,
                        stderr_truncated: false,
                    })
                },
            )
        });
        assert!(response.err.is_none(), "{:?}", response.err);
        let results = response.ok.unwrap();
        assert_eq!(results.len(), MAX_BATCH_CMDS);
        assert!(results.iter().all(|result| result.exit == 0));
        // The loop reuses one ExecParams shell; cloning the shared env per
        // command would allocate one extra env copy for each of the five commands.
        assert!(
            counts.requested_bytes < env_bytes,
            "batch loop allocated {} bytes for {} env bytes across {} commands",
            counts.requested_bytes,
            env_bytes,
            MAX_BATCH_CMDS
        );
    }

    #[test]
    fn exec_batch_reply_preserves_display_stdout_when_the_full_frame_fits() {
        // Two NUL-heavy results stay below the host limit and retain display stdout.
        let cmd = vec![
            "sh".to_string(),
            "-c".into(),
            "head -c 1048576 /dev/zero; head -c 1048576 /dev/zero >&2".into(),
        ];
        let req = Request {
            id: 1,
            method: "exec.batch".into(),
            params: serde_json::json!({"cmds": vec![cmd; 2], "env": []}),
        };
        let response = exec_batch_response(
            &req,
            &Arc::new(AtomicBool::new(false)),
            batch_deadline(&req),
        );
        assert!(response.err.is_none(), "{:?}", response.err);
        let wire = serde_json::to_string(&response).unwrap();
        assert!(wire.len() > 16 * 1024 * 1024);
        assert!(wire.len() <= HOST_MAX_FRAME_LEN, "{} bytes", wire.len());
        let results = response.ok.unwrap();
        assert_eq!(results.len(), 2);
        for result in results {
            assert_eq!(result.stdout.len(), 1_048_576);
            assert!(result.stdout.chars().all(|byte| byte == '\0'));
        }
    }

    #[test]
    fn shrink_batch_for_frame_measures_oversized_reply_with_bounded_allocations() {
        use super::test_alloc::measure;
        let nul = "\0".repeat(MAX_CAPTURE_BYTES);
        let b64_len = MAX_CAPTURE_BYTES.div_ceil(3) * 4;
        let b64 = "A".repeat(b64_len);
        let results = (0..MAX_BATCH_CMDS)
            .map(|_| ExecResult {
                stdout: nul.clone(),
                stdout_b64: Some(b64.clone()),
                stderr: nul.clone(),
                exit: 0,
                stdout_truncated: false,
                stderr_truncated: false,
            })
            .collect::<Vec<_>>();
        let mut response = typed_resp_ok(1, results);
        let ((), counts) = measure(|| shrink_batch_for_frame(&mut response));
        assert!(
            counts.requested_bytes < 64 * 1024,
            "shrinking allocated {} bytes for an oversized reply",
            counts.requested_bytes
        );
        let results = response.ok.take().expect("ok results");
        assert_eq!(results.len(), MAX_BATCH_CMDS);
        for result in results {
            assert!(result.stdout.is_empty());
            assert_eq!(result.stderr.len(), MAX_CAPTURE_BYTES);
            assert_eq!(result.stdout_b64.as_deref().map(str::len), Some(b64_len));
        }
    }

    #[test]
    fn exec_batch_worst_case_output_recovers_through_client_and_keeps_connection() {
        // 1 MiB of NULs per stream per command: JSON escapes each as \u0000.
        let cmd = vec![
            "sh".to_string(),
            "-c".into(),
            "head -c 1048576 /dev/zero; head -c 1048576 /dev/zero >&2".into(),
        ];
        let c = connect();
        let results = c.exec_batch(&vec![cmd; MAX_BATCH_CMDS], &[]).unwrap();
        assert_eq!(results.len(), MAX_BATCH_CMDS);
        for result in &results {
            assert_eq!(result.exit, 0);
            let stdout = result.stdout_bytes().unwrap();
            assert_eq!(stdout.len(), 1_048_576);
            assert!(stdout.iter().all(|byte| *byte == 0));
            assert_eq!(result.stderr.len(), 1_048_576);
            assert!(result.stderr.chars().all(|byte| byte == '\0'));
        }
        let subsequent = c.exec(&["printf", "after"], None, &[]).unwrap();
        assert_eq!(subsequent.stdout, "after");
    }

    #[test]
    fn request_without_params_gets_an_error_reply_not_silence() {
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let written = Arc::new(Mutex::new(Vec::new()));
        let wire = framing::encode(r#"{"id":9,"method":"proc.stdin"}"#);
        serve(std::io::Cursor::new(wire), Capture(written.clone()));
        let out = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        assert!(
            out.contains(r#""id":9"#) && out.contains("bad proc.stdin params"),
            "{out}"
        );
    }

    #[test]
    fn exec_batch_rejects_more_than_the_frame_safe_command_count() {
        let req = Request {
            id: 1,
            method: "exec.batch".into(),
            params: serde_json::json!({
                "cmds": vec![vec!["true".to_string()]; MAX_BATCH_CMDS + 1],
                "env": []
            }),
        };
        let response = exec_batch_response(
            &req,
            &Arc::new(AtomicBool::new(false)),
            batch_deadline(&req),
        );
        assert_eq!(
            response.err.as_deref(),
            Some("bad exec.batch params: too many commands")
        );
    }

    #[test]
    fn proc_list_rejects_path_vectors_that_could_exceed_response_budget() {
        let too_many = Request {
            id: 1,
            method: "proc.list".into(),
            params: serde_json::json!({
                "paths": vec!["/worktree".to_string(); MAX_PROC_PATHS + 1],
            }),
        };
        assert_eq!(
            proc_response(&too_many).err.as_deref(),
            Some("bad proc.list params: paths exceed bridge limits")
        );

        let too_many_bytes = Request {
            id: 2,
            method: "proc.list".into(),
            params: serde_json::json!({
                "paths": vec!["x".repeat(MAX_PROC_PATH_BYTES / 2); 3],
            }),
        };
        assert_eq!(
            proc_response(&too_many_bytes).err.as_deref(),
            Some("bad proc.list params: paths exceed bridge limits")
        );
    }

    #[test]
    fn proc_list_parameter_errors_do_not_echo_supplied_values() {
        let req = Request {
            id: 1,
            method: "proc.list".into(),
            params: serde_json::json!({"paths": "sensitive-path"}),
        };
        assert_eq!(
            proc_response(&req).err.as_deref(),
            Some("bad proc.list params")
        );
    }

    #[test]
    fn proc_list_path_bounds_accept_exact_limits() {
        let count_limit = vec![String::new(); MAX_PROC_PATHS];
        assert!(check_proc_paths(&count_limit).is_ok());

        let byte_limit = vec!["x".repeat(MAX_PROC_PATH_BYTES - 1)];
        assert!(check_proc_paths(&byte_limit).is_ok());
    }

    /// THE-3876: the client writes typed params straight into the request
    /// envelope. The frame must stay byte-identical to the old
    /// params-through-`Value` form, and still decode as a server `Request`.
    #[test]
    fn typed_request_envelope_matches_the_value_round_trip_on_the_wire() {
        let exec = ExecParams {
            argv: vec!["git".into(), "-C".into(), "/w t".into(), "status".into()],
            cwd: Some("/work".into()),
            env: vec![("GIT_OPTIONAL_LOCKS".into(), "0".into())],
        };
        let batch = BatchParams {
            cmds: vec![vec!["git".into(), "status".into()], vec![]],
            env: vec![("K".into(), "v \"q\"".into())],
            deadline_ms: Some(1500),
        };
        let no_deadline = BatchParams {
            cmds: vec![],
            env: vec![],
            deadline_ms: None,
        };
        fn via_value(id: u64, method: &str, params: &impl Serialize) -> String {
            serde_json::to_string(&Request {
                id,
                method: method.to_string(),
                params: serde_json::to_value(params).unwrap(),
            })
            .unwrap()
        }
        assert_eq!(
            encode_request(7, "exec", &exec).unwrap(),
            via_value(7, "exec", &exec)
        );
        assert_eq!(
            encode_request(8, "exec.batch", &batch).unwrap(),
            via_value(8, "exec.batch", &batch)
        );
        assert_eq!(
            encode_request(9, "exec.batch", &no_deadline).unwrap(),
            via_value(9, "exec.batch", &no_deadline)
        );
        // An already-built `Value` (fs.watch, tests) passes through unchanged.
        let value = serde_json::json!({ "path": "/p", "watch_id": 3 });
        assert_eq!(
            encode_request(10, "fs.watch", &value).unwrap(),
            via_value(10, "fs.watch", &value)
        );

        let decoded: Request =
            serde_json::from_str(&encode_request(8, "exec.batch", &batch).unwrap()).unwrap();
        assert_eq!((decoded.id, decoded.method.as_str()), (8, "exec.batch"));
        let params: BatchParams = serde_json::from_value(decoded.params).unwrap();
        assert_eq!(params.cmds, batch.cmds);
        assert_eq!(params.env, batch.env);
        assert_eq!(params.deadline_ms, Some(1500));
    }

    /// THE-3876: `exec`/`exec_batch` must not copy argv/env/batch commands into
    /// an intermediate `Value`. The reference below runs the old pipeline
    /// (typed params → `Value` → envelope string → frame) on the same payload;
    /// the real client call, which also builds the typed params, must allocate at
    /// least half a payload less. Only the calling thread is counted, so the
    /// in-process server and reader threads do not skew either side.
    #[test]
    fn exec_and_exec_batch_do_not_round_trip_params_through_value() {
        use super::test_alloc::measure;
        fn old_pipeline(id: u64, method: &str, params: impl Serialize) -> usize {
            let value = serde_json::to_value(&params).unwrap();
            drop(params);
            let request = serde_json::to_string(&Request {
                id,
                method: method.to_string(),
                params: value,
            })
            .unwrap();
            framing::encode(&request).len()
        }

        let c = connect();
        let env: Vec<(String, String)> = (0..4)
            .map(|index| (format!("K{index}"), "e".repeat(15_000)))
            .collect();
        let env_bytes: usize = env.iter().map(|(k, v)| k.len() + v.len()).sum();

        // exec: ~190 KB of argv plus the env.
        let args: Vec<String> = std::iter::once("true".to_string())
            .chain((0..24).map(|_| "a".repeat(8_000)))
            .collect();
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let payload = (args.iter().map(String::len).sum::<usize>() + env_bytes) as u64;
        let (result, client) = measure(|| c.exec(&argv, Some("/"), &env));
        assert_eq!(result.unwrap().exit, 0);
        let ((), reference) = measure(|| {
            let params = ExecParams {
                argv: argv.iter().map(|s| s.to_string()).collect(),
                cwd: Some("/".to_string()),
                env: env.to_vec(),
            };
            old_pipeline(1, "exec", params);
        });
        assert!(
            client.requested_bytes + payload / 2 < reference.requested_bytes,
            "exec allocated {} bytes; the Value round trip allocates {} (payload {payload})",
            client.requested_bytes,
            reference.requested_bytes
        );

        // exec.batch: five commands of ~56 KB each plus the shared env.
        let cmds: Vec<Vec<String>> = (0..MAX_BATCH_CMDS)
            .map(|_| {
                std::iter::once("true".to_string())
                    .chain((0..8).map(|_| "b".repeat(7_000)))
                    .collect()
            })
            .collect();
        let payload = (cmds.iter().flatten().map(String::len).sum::<usize>() + env_bytes) as u64;
        let (result, client) = measure(|| c.exec_batch(&cmds, &env));
        assert_eq!(result.unwrap().len(), MAX_BATCH_CMDS);
        let ((), reference) = measure(|| {
            let params = BatchParams {
                cmds: cmds.to_vec(),
                env: env.to_vec(),
                deadline_ms: Some(u64::try_from(c.read_timeout.as_millis()).unwrap_or(u64::MAX)),
            };
            old_pipeline(1, "exec.batch", params);
        });
        assert!(
            client.requested_bytes + payload / 2 < reference.requested_bytes,
            "exec_batch allocated {} bytes; the Value round trip allocates {} (payload {payload})",
            client.requested_bytes,
            reference.requested_bytes
        );
    }

    /// Params that cannot be encoded fail the call up front and leave no
    /// waiter registered, and the connection keeps serving later calls.
    #[test]
    fn unserializable_params_fail_without_leaking_a_pending_waiter() {
        let c = connect();
        let bad: BTreeMap<(u8, u8), u8> = BTreeMap::from([((1, 2), 3)]);
        assert!(c.call("exec", bad).is_err());
        assert!(c.pending.lock().unwrap().is_empty());
        let out = c.exec(&["echo", "ok"], None, &[]).unwrap();
        assert_eq!(out.stdout.trim(), "ok");
    }

    #[test]
    fn unknown_method_is_an_error_not_a_hang() {
        let c = connect();
        let e = c.call("nope", serde_json::Value::Null).unwrap_err();
        assert!(e.to_string().contains("unknown method"));
    }

    /// End-to-end: a registered bridge serves `GixGit::status` for a `Provider`
    /// loc — registry lookup → `run()`-routing → bridge `exec` → CliGit parse.
    /// Proves the whole git-through-the-bridge wiring with no sprite.
    #[test]
    fn gix_status_routes_through_registered_bridge() {
        use crate::git::{GitBackend, GixGit};
        use thegn_core::remote::GitLoc;

        let dir = std::env::temp_dir().join(format!("tg-bridge-route-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test tmp cleanup
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_string_lossy().into_owned();

        let client = Arc::new(connect());
        client.exec(&["git", "init", "-q"], Some(&d), &[]).unwrap();
        std::fs::write(dir.join("a.rs"), b"x").unwrap();

        // A provider loc whose key we register; path = the (here local) repo dir.
        let loc = GitLoc::provider(vec!["test-bridge".into(), d.clone()], d.clone());
        let key = bridge_key(&loc).unwrap();
        register(&key, client);

        // GixGit (remote → CliGit → run → bridge) returns the repo's real status.
        let st = GixGit::new().status(&loc).unwrap();
        assert!(
            st.iter().any(|f| f.path == "a.rs"),
            "expected a.rs in {st:?}"
        );

        drop_key(&key);
        assert!(for_loc(&loc).is_none());
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test tmp cleanup
    }

    #[test]
    fn panel_reads_use_registered_provider_authority_and_workdir_with_typed_cancellation() {
        use crate::git::{
            PanelGitRead, panel_hunks, panel_submodule_preview, panel_submodule_scan,
        };
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;
        use thegn_core::{git_run::GitPolicy, remote::GitLoc};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        let client = Arc::new(connect());
        client
            .exec(&["git", "init", "-q", "-b", "main"], Some(&path), &[])
            .unwrap();
        client
            .exec(
                &["git", "config", "user.name", "Panel Fixture"],
                Some(&path),
                &[],
            )
            .unwrap();
        client
            .exec(
                &["git", "config", "user.email", "panel@example.invalid"],
                Some(&path),
                &[],
            )
            .unwrap();
        std::fs::write(dir.path().join("a.rs"), "before\n").unwrap();
        std::fs::write(dir.path().join(".gitmodules"), "").unwrap();
        client
            .exec(&["git", "add", "a.rs", ".gitmodules"], Some(&path), &[])
            .unwrap();
        client
            .exec(&["git", "commit", "-qm", "first"], Some(&path), &[])
            .unwrap();
        let old = client
            .exec(&["git", "rev-parse", "HEAD"], Some(&path), &[])
            .unwrap()
            .stdout
            .trim()
            .to_owned();
        std::fs::write(dir.path().join("a.rs"), "middle\n").unwrap();
        client
            .exec(&["git", "add", "a.rs"], Some(&path), &[])
            .unwrap();
        client
            .exec(&["git", "commit", "-qm", "second"], Some(&path), &[])
            .unwrap();
        let new = client
            .exec(&["git", "rev-parse", "HEAD"], Some(&path), &[])
            .unwrap()
            .stdout
            .trim()
            .to_owned();
        std::fs::write(dir.path().join("a.rs"), "after\n").unwrap();

        let loc = GitLoc::provider(vec!["panel-test".into(), path.clone()], path.clone());
        let key = bridge_key(&loc).unwrap();
        assert!(!client.supports_verified_panel_process_tree_cleanup());
        register(&key, client);
        let policy = GitPolicy::read(Duration::from_secs(5));
        let cancel = AtomicBool::new(false);
        assert!(matches!(
            panel_hunks(&loc, "HEAD", "a.rs", 16, &policy, &cancel),
            PanelGitRead::Unavailable
        ));
        assert!(matches!(
            panel_submodule_preview(&loc, &old, &new, 8, &policy, &cancel),
            PanelGitRead::Unavailable
        ));
        assert!(matches!(
            panel_submodule_scan(&loc, "HEAD", &policy, &cancel),
            PanelGitRead::Unavailable
        ));

        let wrong_authority =
            GitLoc::provider(vec!["unregistered-panel-test".into()], path.clone());
        assert!(matches!(
            panel_hunks(&wrong_authority, "HEAD", "a.rs", 16, &policy, &cancel),
            PanelGitRead::Unavailable
        ));
        let wrong_workdir =
            GitLoc::provider(vec!["panel-test".into(), path.clone()], "/missing/workdir");
        assert!(!matches!(
            panel_hunks(&wrong_workdir, "HEAD", "a.rs", 16, &policy, &cancel),
            PanelGitRead::Ready(_)
        ));
        cancel.store(true, Ordering::Release);
        assert!(matches!(
            panel_hunks(&loc, "HEAD", "a.rs", 16, &policy, &cancel),
            PanelGitRead::Unavailable
        ));
        assert!(matches!(
            panel_submodule_preview(&loc, &old, &new, 8, &policy, &cancel),
            PanelGitRead::Unavailable
        ));
        assert!(matches!(
            panel_submodule_scan(&loc, "HEAD", &policy, &cancel),
            PanelGitRead::Unavailable
        ));
        drop_key(&key);
    }

    #[test]
    fn log_graph_routes_through_provider_with_signature_and_color_configured() {
        use crate::git::{GitBackend, GixGit};
        use thegn_core::remote::GitLoc;

        let dir = std::env::temp_dir().join(format!("tg-bridge-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test tmp cleanup
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.to_string_lossy().into_owned();

        let client = Arc::new(connect());
        client
            .exec(&["git", "init", "-q", "-b", "main"], Some(&path), &[])
            .unwrap();
        client
            .exec(
                &["git", "config", "user.name", "Bridge Test"],
                Some(&path),
                &[],
            )
            .unwrap();
        client
            .exec(
                &["git", "config", "user.email", "bridge@example.invalid"],
                Some(&path),
                &[],
            )
            .unwrap();
        client
            .exec(
                &["git", "config", "log.showSignature", "true"],
                Some(&path),
                &[],
            )
            .unwrap();
        client
            .exec(&["git", "config", "color.ui", "always"], Some(&path), &[])
            .unwrap();
        client
            .exec(
                &[
                    "git",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "--allow-empty",
                    "-q",
                    "-m",
                    "provider graph row",
                ],
                Some(&path),
                &[
                    ("GIT_AUTHOR_NAME".into(), "Bridge Test".into()),
                    ("GIT_AUTHOR_EMAIL".into(), "bridge@example.invalid".into()),
                    ("GIT_COMMITTER_NAME".into(), "Bridge Test".into()),
                    (
                        "GIT_COMMITTER_EMAIL".into(),
                        "bridge@example.invalid".into(),
                    ),
                ],
            )
            .unwrap();

        let loc = GitLoc::provider(vec!["test-bridge".into(), path.clone()], path);
        let key = bridge_key(&loc).unwrap();
        register(&key, client);

        let rows = GixGit::new().log_graph(&loc, 6).unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].subject, "provider graph row");
        assert!(!rows[0].subject.contains('\u{1b}'));
        drop_key(&key);
        assert!(for_loc(&loc).is_none());
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test tmp cleanup
    }

    #[test]
    fn proc_list_includes_this_process_cwd() {
        let c = connect();
        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let map = c.proc_list(std::slice::from_ref(&cwd)).unwrap();
        // The test process's own cwd is under the requested path → it's counted.
        assert!(map.contains_key(&cwd), "expected {cwd} in {map:?}");
    }

    #[test]
    fn fs_watch_streams_create_events_and_filters_git_churn() {
        let c = connect();
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let rx = c.watch(&dir.to_string_lossy()).unwrap();
        // Let the fs-watch initialize before mutating.
        std::thread::sleep(Duration::from_millis(200));

        std::fs::write(dir.join("hello.rs"), b"fn main(){}").unwrap();
        // FSEvents (macOS) can replay setup events (the temp dir, `.git/`) ahead of the
        // write, so skip events until the one naming the new file arrives.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen: Vec<Vec<String>> = Vec::new();
        loop {
            let ev = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("an fs.event for the new file; saw {seen:?}"));
            if ev.paths.iter().any(|p| p.ends_with("hello.rs")) {
                break;
            }
            seen.push(ev.paths);
        }
    }

    #[test]
    fn fs_watch_delivers_trailing_change_from_a_burst() {
        let c = connect();
        let temp = tempfile::tempdir().unwrap();
        let rx = c.watch(&temp.path().to_string_lossy()).unwrap();
        std::thread::sleep(Duration::from_millis(200));

        std::fs::write(temp.path().join("a.rs"), b"a").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(temp.path().join("b.rs"), b"b").unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_trailing = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(event) if event.paths.iter().any(|path| path.ends_with("b.rs")) => {
                    saw_trailing = true;
                    break;
                }
                Ok(_) => {}
                Err(error) => panic!("expected trailing fs.event before timeout: {error}"),
            }
        }
        assert!(
            saw_trailing,
            "the final burst change b.rs must be delivered"
        );
    }

    #[test]
    fn spawn_proc_streams_stdin_to_stdout_then_exits() {
        // `cat` echoes stdin to stdout — the canonical bidirectional stream test.
        let c = connect();
        let (chan, rx) = c.spawn_proc(&["cat"], None, &[]).unwrap();
        c.proc_stdin(chan, b"ping\n").unwrap();
        // The echoed bytes come back as a proc.out(stdout) event — the first
        // event is either that (the happy path) or an early Exit (a failure),
        // so a single recv suffices.
        let got = match rx
            .recv_timeout(Duration::from_secs(5))
            .expect("a proc event")
        {
            ProcEvent::Out { stream, data } => {
                assert_eq!(stream, "stdout");
                data
            }
            ProcEvent::Exit { .. } => panic!("exited before echo"),
        };
        assert_eq!(&got, b"ping\n");
        // Killing the channel closes cat's stdin (EOF) → it exits → Exit event.
        c.proc_kill(chan).unwrap();
        // Drain until the Exit (the kill-removed client sub may drop it, so accept
        // either an Exit or the channel closing).
        let mut saw_end = false;
        while let Ok(ev) = rx.recv_timeout(Duration::from_secs(5)) {
            if matches!(ev, ProcEvent::Exit { .. }) {
                saw_end = true;
                break;
            }
        }
        // The receiver ending (sender dropped) is also acceptance; a bare
        // timeout with a live sender is not.
        if !saw_end {
            assert!(
                matches!(
                    rx.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Disconnected)
                ),
                "no Exit event and the sender is still alive"
            );
        }
    }

    #[test]
    fn spawn_proc_reports_exit_code() {
        let c = connect();
        // Exits 0 immediately; stdin EOF isn't needed.
        let (_chan, rx) = c.spawn_proc(&["sh", "-c", "exit 0"], None, &[]).unwrap();
        let mut code = None;
        while let Ok(ev) = rx.recv_timeout(Duration::from_secs(5)) {
            if let ProcEvent::Exit { code: c } = ev {
                code = Some(c);
                break;
            }
        }
        assert_eq!(code, Some(0));
    }

    #[test]
    fn bridge_notification_emitters_serialize_typed_frames_without_json_values() {
        let source = include_str!("mod.rs");
        let marker = "#[cfg(test)]\nmod tests";
        let test_start = source
            .find(marker)
            .expect("test module marker must be present");
        let production = &source[..test_start];
        for method in ["proc.out", "proc.exit", "fs.event"] {
            let legacy_shape = format!("\"method\": \"{method}\"");
            assert!(
                !production.contains(&legacy_shape),
                "{method} notification regressed to a serde_json::Value frame"
            );
            let typed_shape = format!("method: \"{method}\"");
            assert!(
                production.contains(&typed_shape),
                "{method} notification must build the typed Notification envelope"
            );
        }
        assert!(
            !production.contains("stream.to_string()"),
            "proc.out must borrow its static stream label, not clone it into a String"
        );
    }

    #[test]
    fn bridge_notification_frames_keep_wire_compatibility() {
        let data = B64.encode(b"chunk");
        let out = Notification {
            method: "proc.out",
            params: ProcOutEmit {
                chan: 7,
                stream: "stderr",
                data: data.as_str(),
            },
        };
        assert_eq!(
            serde_json::to_value(&out).unwrap(),
            serde_json::json!({
                "method": "proc.out",
                "params": { "chan": 7, "stream": "stderr", "data": data.as_str() },
            })
        );
        let exit = Notification {
            method: "proc.exit",
            params: ProcExitNote { chan: 7, code: -9 },
        };
        assert_eq!(
            serde_json::to_value(&exit).unwrap(),
            serde_json::json!({
                "method": "proc.exit",
                "params": { "chan": 7, "code": -9 },
            })
        );
        let event = Notification {
            method: "fs.event",
            params: FsEventNote {
                watch_id: 42,
                paths: vec!["/w/a.rs".into()],
                kind: "modify".into(),
            },
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::json!({
                "method": "fs.event",
                "params": {
                    "watch_id": 42,
                    "paths": ["/w/a.rs"],
                    "kind": "modify",
                },
            })
        );
    }

    #[test]
    fn proc_stdin_rejects_invalid_base64() {
        let c = connect();
        let (chan, rx) = c.spawn_proc(&["cat"], None, &[]).unwrap();
        // A corrupt payload must be rejected, not silently written as empty.
        let e = c
            .call(
                "proc.stdin",
                serde_json::json!({ "chan": chan, "data": "%%%" }),
            )
            .unwrap_err();
        assert!(e.to_string().contains("invalid base64"), "err: {e}");
        // The channel survives the rejected write: valid stdin still round-trips.
        c.proc_stdin(chan, b"still-alive\n").unwrap();
        match rx
            .recv_timeout(Duration::from_secs(5))
            .expect("a proc event")
        {
            ProcEvent::Out { data, .. } => assert_eq!(&data, b"still-alive\n"),
            ProcEvent::Exit { .. } => panic!("exited before echo"),
        }
        c.proc_kill(chan).unwrap();
    }

    #[test]
    fn proc_out_notification_moves_large_payload_without_cloning() {
        use super::test_alloc::measure;
        const PAYLOAD_LEN: usize = 3_000_000;
        let payload = vec![b'x'; PAYLOAD_LEN];
        let body = serde_json::json!({
            "method": "proc.out",
            "params": { "chan": 1, "stream": "stdout", "data": B64.encode(&payload) }
        })
        .to_string();
        let wire = framing::encode(&body);
        drop(body);
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let subs: Subs = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = sync_channel(PROC_EVENT_DEPTH);
        let procs: Procs = Arc::new(Mutex::new(HashMap::from([(1, tx)])));
        let closed = Arc::new(AtomicBool::new(false));
        let ((), counts) = measure(|| {
            reader_loop(
                std::io::Cursor::new(wire),
                pending,
                subs,
                procs,
                closed,
            );
        });
        match rx.recv_timeout(Duration::from_secs(2)).expect("proc.out event") {
            ProcEvent::Out { data, .. } => assert_eq!(data.len(), PAYLOAD_LEN),
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(
            counts.requested_bytes < PAYLOAD_LEN as u64 * 7,
            "reader allocated {} bytes for a {PAYLOAD_LEN} byte proc.out payload",
            counts.requested_bytes
        );
    }

    #[test]
    fn proc_out_with_invalid_base64_is_dropped_not_emptied() {
        // Hand-roll the server side so a corrupt proc.out frame can be injected:
        // the client must drop it (never deliver a silently-empty chunk) and keep
        // the stream alive for the next valid frame.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (go_tx, go_rx) = channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            // Wait until the client has registered chan 1, so neither frame
            // races the subscription.
            go_rx.recv().unwrap();
            for data in ["%%%not-base64%%%".to_string(), B64.encode(b"ok")] {
                let note = serde_json::json!({
                    "method": "proc.out",
                    "params": { "chan": 1, "stream": "stdout", "data": data }
                });
                sock.write_all(&framing::encode(&note.to_string())).unwrap();
            }
            sock.flush().unwrap();
            sock // keep the connection open until the client has read both frames
        });
        let sock = TcpStream::connect(addr).unwrap();
        let c = BridgeClient::new(sock.try_clone().unwrap(), sock).unwrap();
        let (tx, rx) = sync_channel(PROC_EVENT_DEPTH);
        c.procs.lock().unwrap().insert(1, tx);
        go_tx.send(()).unwrap();
        // Only the valid frame arrives; the corrupt one was dropped.
        match rx
            .recv_timeout(Duration::from_secs(5))
            .expect("a proc event")
        {
            ProcEvent::Out { data, .. } => assert_eq!(&data, b"ok"),
            other => panic!("unexpected event: {other:?}"),
        }
        drop(server.join());
    }

    #[test]
    fn git_churn_paths_are_filtered() {
        // Pure predicate: index/lock/objects churn never refreshes; refs/logs do.
        assert!(!relevant_fs_path(Path::new("/w/.git/index")));
        assert!(!relevant_fs_path(Path::new("/w/.git/index.lock")));
        assert!(!relevant_fs_path(Path::new("/w/.git/objects/ab/cd")));
        assert!(relevant_fs_path(Path::new("/w/.git/refs/heads/main")));
        assert!(relevant_fs_path(Path::new("/w/.git/logs/HEAD")));
        assert!(relevant_fs_path(Path::new("/w/src/main.rs")));
    }

    /// Drive the client's reader with a hand-rolled server: run `body(sock)` to
    /// push frames once the client has registered chan 1, and return a
    /// `ProcEvent` receiver for that channel.
    fn scripted_server(
        body: impl FnOnce(&mut TcpStream) + Send + 'static,
    ) -> (BridgeClient, Receiver<ProcEvent>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (go_tx, go_rx) = channel::<()>();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            go_rx.recv().unwrap();
            body(&mut sock);
            sock.flush().unwrap();
            // Hold the connection open until the client has consumed the frames.
            std::thread::sleep(Duration::from_millis(500));
        });
        let sock = TcpStream::connect(addr).unwrap();
        let c = BridgeClient::new(sock.try_clone().unwrap(), sock).unwrap();
        let (tx, rx) = sync_channel(PROC_EVENT_DEPTH);
        c.procs.lock().unwrap().insert(1, tx);
        go_tx.send(()).unwrap();
        (c, rx)
    }

    fn proc_out_frame(chan: u64, data: &[u8]) -> Vec<u8> {
        let note = serde_json::json!({
            "method": "proc.out",
            "params": { "chan": chan, "stream": "stdout", "data": B64.encode(data) }
        });
        framing::encode(&note.to_string())
    }

    #[test]
    fn malformed_frame_is_skipped_and_loop_survives() {
        // A non-JSON frame must not kill the reader; a following valid frame is
        // still delivered.
        let (_c, rx) = scripted_server(|sock| {
            sock.write_all(&framing::encode("this is not json {"))
                .unwrap();
            sock.write_all(&proc_out_frame(1, b"after-garbage"))
                .unwrap();
        });
        match rx
            .recv_timeout(Duration::from_secs(5))
            .expect("a proc event")
        {
            ProcEvent::Out { data, .. } => assert_eq!(&data, b"after-garbage"),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn unknown_response_id_is_ignored() {
        // A response correlating to no pending request is dropped silently; the
        // reader keeps running and delivers the next notification.
        let (_c, rx) = scripted_server(|sock| {
            let resp = serde_json::json!({ "id": 99999, "ok": {} });
            sock.write_all(&framing::encode(&resp.to_string())).unwrap();
            sock.write_all(&proc_out_frame(1, b"still-here")).unwrap();
        });
        match rx
            .recv_timeout(Duration::from_secs(5))
            .expect("a proc event")
        {
            ProcEvent::Out { data, .. } => assert_eq!(&data, b"still-here"),
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn connection_close_delivers_exit_to_proc_subscribers() {
        // A live proc.spawn subscriber must observe a terminal Exit when the
        // connection dies (reader_loop close), not hang on recv forever — the
        // production `bridge-fswatch`/proc forwarder threads rely on this.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            // Hold briefly so the client registers its sub, then hang up.
            std::thread::sleep(Duration::from_millis(100));
            drop(sock);
        });
        let sock = TcpStream::connect(addr).unwrap();
        let c = BridgeClient::new(sock.try_clone().unwrap(), sock).unwrap();
        // Register a proc subscriber directly (no real proc.spawn round-trip; the
        // server here never answers).
        let (tx, rx) = sync_channel(PROC_EVENT_DEPTH);
        c.procs.lock().unwrap().insert(7, tx);
        let start = Instant::now();
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(ProcEvent::Exit { code }) => assert_eq!(code, -1),
            other => panic!("expected a synthetic Exit on close, got {other:?}"),
        }
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn connection_close_disconnects_fs_watch_subscribers() {
        // An fs.watch receiver must disconnect (recv errs) when the connection
        // dies, rather than blocking the forwarder thread for the process lifetime.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(100));
            drop(sock);
        });
        let sock = TcpStream::connect(addr).unwrap();
        let c = BridgeClient::new(sock.try_clone().unwrap(), sock).unwrap();
        let (tx, rx) = sync_channel::<FsEvent>(FS_EVENT_DEPTH);
        c.subs.lock().unwrap().insert(3, tx);
        // recv must err (sender dropped by reader_loop close), not time out.
        match rx.recv_timeout(Duration::from_secs(10)) {
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
            other => panic!("expected the fs.watch receiver to disconnect, got {other:?}"),
        }
    }

    #[test]
    fn proc_stdin_does_not_block_read_loop_when_child_ignores_stdin() {
        // A child that never reads its stdin must not wedge the serve loop: once
        // the OS pipe buffer fills, further proc.stdin either queue-fails fast or
        // succeed, and crucially a subsequent proc.kill on the SAME connection is
        // still processed (the read loop was never blocked in write_all).
        let c = connect();
        // `sleep` never reads stdin; feed it far more than a pipe buffer (~64KB).
        let (chan, _rx) = c.spawn_proc(&["sh", "-c", "sleep 30"], None, &[]).unwrap();
        let chunk = vec![b'x'; 16 * 1024];
        // Push enough to overflow both the pipe and the bounded queue; some sends
        // may error (backlog full) — that's the fast-fail, not a hang.
        for _ in 0..256 {
            let _ = c.proc_stdin(chan, &chunk); // best-effort: overflow is the fast-fail under test, not a hang
        }
        // The read loop is still alive: proc.kill returns promptly instead of
        // sitting behind a blocked pipe write.
        let start = Instant::now();
        c.proc_kill(chan).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "proc.kill was serviced (read loop not wedged): {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn output_bounded_kills_a_wedged_command_at_the_deadline() {
        // A command that outlives the deadline is killed and reported as exit -1,
        // rather than pinning the exec thread + process forever (a wedged git in
        // the env). Uses a short local deadline — no process-global env needed.
        let mut c = Command::new("sh");
        c.args(["-c", "sleep 30"]);
        let start = Instant::now();
        let r = output_bounded(
            c,
            Duration::from_millis(300),
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(r.exit, -1, "killed child reports -1");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "killed at the deadline, not after the full sleep: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn output_bounded_kills_a_command_when_cancel_is_already_set() {
        let mut c = Command::new("sh");
        c.args(["-c", "sleep 30"]);
        let cancel = Arc::new(AtomicBool::new(true));
        let start = Instant::now();
        let result = output_bounded(c, Duration::from_secs(30), &cancel).unwrap();
        assert_eq!(result.exit, -1, "cancelled child reports exit -1");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "cancel is observed promptly"
        );
    }

    #[test]
    fn output_bounded_kills_pipe_holding_descendants_and_releases_admission() {
        let limiter = Arc::new(AdmissionLimiter::default());
        let permit = limiter.try_acquire().expect("capacity is available");
        let mut c = Command::new("sh");
        c.args(["-c", "sleep 30 & echo hi"]);
        let start = Instant::now();
        let work = std::thread::spawn(move || {
            let _permit = permit;
            output_bounded(c, Duration::from_secs(1), &Arc::new(AtomicBool::new(false))).unwrap()
        });
        let result = work.join().unwrap();
        assert_eq!(result.stdout, "hi\n");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "inherited pipes are bounded: {:?}",
            start.elapsed()
        );
        assert!(
            limiter.try_acquire().is_some(),
            "the timed-out bridge work releases admission capacity"
        );
    }

    #[test]
    fn output_bounded_kills_pipe_holding_descendant_at_short_deadline() {
        let mut c = Command::new("sh");
        c.args(["-c", "sleep 30 & echo hi"]);
        let start = Instant::now();
        let result = output_bounded(
            c,
            Duration::from_millis(300),
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(result.stdout, "hi\n");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn output_bounded_returns_output_for_a_fast_command() {
        // The happy path still captures stdout/exit for a command that finishes
        // well within the deadline.
        let mut c = Command::new("sh");
        c.args(["-c", "printf hi; exit 4"]);
        let r = output_bounded(
            c,
            Duration::from_secs(10),
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(r.stdout, "hi");
        assert_eq!(r.exit, 4);
    }

    #[test]
    fn bridge_admission_queues_work_and_releases_capacity() {
        let limiter = Arc::new(AdmissionLimiter::default());
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (started_tx, started_rx) = channel();
        for _ in 0..MAX_BRIDGE_WORK {
            let gate = gate.clone();
            let started = started_tx.clone();
            limiter
                .submit(Arc::new(AtomicBool::new(false)), move || {
                    started.send(()).unwrap();
                    let (lock, cv) = &*gate;
                    let open = lock.lock().unwrap();
                    drop(cv.wait_while(open, |open| !*open).unwrap());
                })
                .unwrap();
        }
        for _ in 0..MAX_BRIDGE_WORK {
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let (queued_tx, queued_rx) = channel();
        limiter
            .submit(Arc::new(AtomicBool::new(false)), move || {
                queued_tx.send(()).unwrap();
            })
            .unwrap();
        assert_eq!(limiter.active.load(Ordering::Acquire), MAX_BRIDGE_WORK);
        assert_eq!(
            limiter.queue.lock().unwrap().jobs.len(),
            1,
            "the extra request waits in the queue"
        );
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
        queued_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let start = Instant::now();
        while limiter.active.load(Ordering::Acquire) != 0
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(limiter.active.load(Ordering::Acquire), 0);
    }

    #[test]
    fn bridge_admission_expires_stale_queued_work_and_runs_fresh_work() {
        let limiter = Arc::new(AdmissionLimiter::with_queue_wait(Duration::from_millis(50)));
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (started_tx, started_rx) = channel();
        for _ in 0..MAX_BRIDGE_WORK {
            let gate = gate.clone();
            let started = started_tx.clone();
            limiter
                .submit(Arc::new(AtomicBool::new(false)), move || {
                    started.send(()).unwrap();
                    let (lock, cv) = &*gate;
                    let open = lock.lock().unwrap();
                    drop(cv.wait_while(open, |open| !*open).unwrap());
                })
                .unwrap();
        }
        for _ in 0..MAX_BRIDGE_WORK {
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let ran = Arc::new(AtomicBool::new(false));
        let ran_job = ran.clone();
        let (expired_tx, expired_rx) = channel();
        limiter
            .submit_expiring(
                Arc::new(AtomicBool::new(false)),
                move || ran_job.store(true, Ordering::Release),
                move || expired_tx.send(()).unwrap(),
            )
            .unwrap();
        std::thread::sleep(Duration::from_millis(150));
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
        expired_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let start = Instant::now();
        while limiter.active.load(Ordering::Acquire) != 0
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!ran.load(Ordering::Acquire));
        assert_eq!(limiter.active.load(Ordering::Acquire), 0);

        let limiter = Arc::new(AdmissionLimiter::with_queue_wait(Duration::from_secs(30)));
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (started_tx, started_rx) = channel();
        for _ in 0..MAX_BRIDGE_WORK {
            let gate = gate.clone();
            let started = started_tx.clone();
            limiter
                .submit(Arc::new(AtomicBool::new(false)), move || {
                    started.send(()).unwrap();
                    let (lock, cv) = &*gate;
                    let open = lock.lock().unwrap();
                    drop(cv.wait_while(open, |open| !*open).unwrap());
                })
                .unwrap();
        }
        for _ in 0..MAX_BRIDGE_WORK {
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let (ran_tx, ran_rx) = channel();
        let expired = Arc::new(AtomicBool::new(false));
        let expired_job = expired.clone();
        limiter
            .submit_expiring(
                Arc::new(AtomicBool::new(false)),
                move || ran_tx.send(()).unwrap(),
                move || expired_job.store(true, Ordering::Release),
            )
            .unwrap();
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
        ran_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let start = Instant::now();
        while limiter.active.load(Ordering::Acquire) != 0
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!expired.load(Ordering::Acquire));
        assert_eq!(limiter.active.load(Ordering::Acquire), 0);
    }

    #[test]
    fn bridge_admission_rejects_only_after_active_and_queue_are_full() {
        let limiter = Arc::new(AdmissionLimiter::default());
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let high_water = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (started_tx, started_rx) = channel();
        for _ in 0..MAX_BRIDGE_WORK + MAX_QUEUED_BRIDGE_WORK {
            let gate = gate.clone();
            let running = running.clone();
            let high_water = high_water.clone();
            let completed = completed.clone();
            let started = started_tx.clone();
            limiter
                .submit(Arc::new(AtomicBool::new(false)), move || {
                    let active = running.fetch_add(1, Ordering::AcqRel) + 1;
                    high_water.fetch_max(active, Ordering::AcqRel);
                    started.send(()).unwrap();
                    let (lock, cv) = &*gate;
                    let open = lock.lock().unwrap();
                    drop(cv.wait_while(open, |open| !*open).unwrap());
                    running.fetch_sub(1, Ordering::AcqRel);
                    completed.fetch_add(1, Ordering::AcqRel);
                })
                .unwrap();
        }
        for _ in 0..MAX_BRIDGE_WORK {
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        assert!(matches!(
            limiter.submit(Arc::new(AtomicBool::new(false)), || {}),
            Err(AdmissionError::Busy)
        ));
        assert_eq!(limiter.active.load(Ordering::Acquire), MAX_BRIDGE_WORK);
        assert_eq!(
            limiter.queue.lock().unwrap().jobs.len(),
            MAX_QUEUED_BRIDGE_WORK
        );
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
        let start = Instant::now();
        while limiter.active.load(Ordering::Acquire) != 0
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            completed.load(Ordering::Acquire),
            MAX_BRIDGE_WORK + MAX_QUEUED_BRIDGE_WORK
        );
        assert_eq!(high_water.load(Ordering::Acquire), MAX_BRIDGE_WORK);
        assert_eq!(limiter.active.load(Ordering::Acquire), 0);
    }

    #[test]
    fn bridge_admission_starts_queued_jobs_in_submission_order() {
        let limiter = Arc::new(AdmissionLimiter::default());
        let gates: Vec<_> = (0..MAX_BRIDGE_WORK)
            .map(|_| Arc::new((Mutex::new(false), std::sync::Condvar::new())))
            .collect();
        let (started_tx, started_rx) = channel();
        for (index, gate) in gates.iter().enumerate() {
            let gate = gate.clone();
            let started = started_tx.clone();
            limiter
                .submit(Arc::new(AtomicBool::new(false)), move || {
                    started.send(index).unwrap();
                    let (lock, cv) = &*gate;
                    let open = lock.lock().unwrap();
                    drop(cv.wait_while(open, |open| !*open).unwrap());
                })
                .unwrap();
        }
        let mut initial_workers = Vec::new();
        for _ in 0..MAX_BRIDGE_WORK {
            initial_workers.push(started_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        let (order_tx, order_rx) = channel();
        for index in 0..12 {
            let order = order_tx.clone();
            limiter
                .submit(Arc::new(AtomicBool::new(false)), move || {
                    order.send(Some(index)).unwrap();
                })
                .unwrap();
        }
        let (lock, cv) = &*gates[initial_workers[0]];
        *lock.lock().unwrap() = true;
        cv.notify_all();
        let observed: Vec<_> = (0..12)
            .map(|_| order_rx.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        for index in initial_workers.into_iter().skip(1) {
            let (lock, cv) = &*gates[index];
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let start = Instant::now();
        while limiter.active.load(Ordering::Acquire) != 0
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(observed, (0..12).map(Some).collect::<Vec<_>>());
        assert_eq!(limiter.active.load(Ordering::Acquire), 0);
    }

    #[test]
    fn bridge_admission_runs_queued_jobs_concurrently() {
        let limiter = Arc::new(AdmissionLimiter::default());
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (started_tx, started_rx) = channel();
        for _ in 0..MAX_BRIDGE_WORK {
            let gate = gate.clone();
            let started = started_tx.clone();
            limiter
                .submit(Arc::new(AtomicBool::new(false)), move || {
                    started.send(()).unwrap();
                    let (lock, cv) = &*gate;
                    let open = lock.lock().unwrap();
                    drop(cv.wait_while(open, |open| !*open).unwrap());
                })
                .unwrap();
        }
        for _ in 0..MAX_BRIDGE_WORK {
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }

        let (first_tx, first_rx) = channel();
        let (second_tx, second_rx) = channel();
        let (done_tx, done_rx) = channel();
        let first_done = done_tx.clone();
        limiter
            .submit(Arc::new(AtomicBool::new(false)), move || {
                first_tx.send(()).unwrap();
                second_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                first_done.send(()).unwrap();
            })
            .unwrap();
        limiter
            .submit(Arc::new(AtomicBool::new(false)), move || {
                second_tx.send(()).unwrap();
                first_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                done_tx.send(()).unwrap();
            })
            .unwrap();

        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
        for _ in 0..2 {
            done_rx.recv_timeout(Duration::from_secs(6)).unwrap();
        }
        let start = Instant::now();
        while limiter.active.load(Ordering::Acquire) != 0
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(limiter.active.load(Ordering::Acquire), 0);
    }

    #[test]
    fn bridge_admission_skips_queued_work_cancelled_before_dequeue() {
        let limiter = Arc::new(AdmissionLimiter::default());
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (started_tx, started_rx) = channel();
        for _ in 0..MAX_BRIDGE_WORK {
            let gate = gate.clone();
            let started = started_tx.clone();
            limiter
                .submit(Arc::new(AtomicBool::new(false)), move || {
                    started.send(()).unwrap();
                    let (lock, cv) = &*gate;
                    let open = lock.lock().unwrap();
                    drop(cv.wait_while(open, |open| !*open).unwrap());
                })
                .unwrap();
        }
        for _ in 0..MAX_BRIDGE_WORK {
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let ran = Arc::new(AtomicBool::new(false));
        let ran_job = ran.clone();
        limiter
            .submit(cancel.clone(), move || {
                ran_job.store(true, Ordering::Release)
            })
            .unwrap();
        cancel.store(true, Ordering::Release);
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
        let start = Instant::now();
        while limiter.active.load(Ordering::Acquire) != 0
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!ran.load(Ordering::Acquire));
        assert_eq!(limiter.active.load(Ordering::Acquire), 0);
    }

    #[test]
    fn output_bounded_caps_each_stream_and_drains_excess_bytes() {
        let mut c = Command::new("sh");
        c.args([
            "-c",
            "head -c 1048577 /dev/zero; head -c 1048577 /dev/zero >&2",
        ]);
        let result = output_bounded(
            c,
            Duration::from_secs(10),
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(result.stdout.len(), MAX_CAPTURE_BYTES);
        assert_eq!(result.stderr.len(), MAX_CAPTURE_BYTES);
        assert!(result.stdout_truncated);
        assert!(result.stderr_truncated);
        assert_eq!(result.exit, 0, "readers drain excess output so child exits");
    }

    #[test]
    fn drain_capture_grows_amortized_instead_of_exact_fit_each_chunk() {
        let captured = Arc::new(Mutex::new(CapturedOutput::default()));
        drain_capture(
            std::io::Cursor::new(vec![b'x'; 3 * 8192]),
            captured.clone(),
        );
        let output = captured.lock().unwrap();
        assert_eq!(output.bytes.len(), 3 * 8192);
        assert!(!output.truncated);
        assert!(
            output.bytes.capacity() > output.bytes.len(),
            "capture capacity {} equals len {}; exact-fit growth copies every chunk",
            output.bytes.capacity(),
            output.bytes.len()
        );
    }

    #[test]
    fn drain_capture_clamps_uneven_growth_to_the_capture_ceiling() {
        struct UnevenReader {
            first: usize,
            remaining: usize,
        }
        impl Read for UnevenReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.remaining == 0 {
                    return Ok(0);
                }
                let size = if self.first > 0 {
                    self.first
                } else {
                    buf.len()
                };
                let count = size.min(buf.len()).min(self.remaining);
                if self.first > 0 {
                    self.first -= count;
                }
                buf[..count].fill(b'x');
                self.remaining -= count;
                Ok(count)
            }
        }
        let captured = Arc::new(Mutex::new(CapturedOutput::default()));
        drain_capture(
            UnevenReader {
                first: 8191,
                remaining: MAX_CAPTURE_BYTES + 8192,
            },
            captured.clone(),
        );
        let output = captured.lock().unwrap();
        assert_eq!(output.bytes.len(), MAX_CAPTURE_BYTES);
        assert!(output.truncated);
        assert!(
            output.bytes.capacity() <= MAX_CAPTURE_BYTES,
            "capture capacity {} exceeds the {} byte ceiling",
            output.bytes.capacity(),
            MAX_CAPTURE_BYTES
        );
    }

    #[test]
    fn do_exec_redacts_secret_shaped_stderr() {
        let result = do_exec(
            &ExecParams {
                argv: vec!["sh".into(), "-c".into(), SECRET_OUTPUT_SCRIPT.into()],
                cwd: None,
                env: vec![],
            },
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        assert!(!result.stderr.contains(TOKEN));
        assert!(!result.stderr.contains("hunter2pass"));
        assert!(result.stderr.contains(thegn_core::ci_log::REDACTION_MARKER));
        assert_eq!(result.stdout, format!("{TOKEN}\n"));
    }

    #[test]
    fn do_exec_caps_redaction_expansion_and_marks_stderr_truncated() {
        let result = do_exec(
            &ExecParams {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    "printf '%s\\n' '-----BEGIN PRIVATE KEY-----' >&2; yes '' | head -c 90000 >&2"
                        .into(),
                ],
                cwd: None,
                env: vec![],
            },
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        assert!(
            result.stderr.len() <= MAX_CAPTURE_BYTES,
            "redacted stderr must remain within the capture and frame budget"
        );
        assert!(result.stderr_truncated, "expanded stderr was clipped");
    }

    #[test]
    fn do_exec_keeps_ordinary_stderr_verbatim() {
        // Positive control: this assertion also passes at the base because the
        // ordinary diagnostic has no secret-shaped text to redact.
        let stderr = "fatal: not a git repository (or any of the parent directories): .git";
        let result = do_exec(
            &ExecParams {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    format!("printf '%s\\n' '{stderr}' >&2"),
                ],
                cwd: None,
                env: vec![],
            },
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();

        assert_eq!(result.stderr, format!("{stderr}\n"));
    }

    #[test]
    fn client_exec_returns_redacted_stderr() {
        let client = connect();
        let result = client
            .exec(&["sh", "-c", SECRET_OUTPUT_SCRIPT], None, &[])
            .unwrap();

        assert!(!result.stderr.contains(TOKEN));
        assert!(!result.stderr.contains("hunter2pass"));
        assert!(result.stderr.contains(thegn_core::ci_log::REDACTION_MARKER));
        assert_eq!(result.stdout, format!("{TOKEN}\n"));
    }

    #[test]
    fn client_exec_rejects_truncated_capture() {
        let client = connect();
        let error = client
            .exec(&["sh", "-c", "head -c 1048577 /dev/zero"], None, &[])
            .expect_err("truncated output must not be returned as complete");
        assert!(
            error
                .to_string()
                .contains("sh output exceeded the 1048576-byte capture limit")
        );
    }

    #[test]
    fn client_exec_batch_rejects_truncated_entries() {
        // The server marks the truncated entry failed; the client refuses to
        // return a partial batch (a Git-mutation bridge must not act on it).
        let client = connect();
        let error = client
            .exec_batch(
                &[vec![
                    "sh".into(),
                    "-c".into(),
                    "head -c 1048577 /dev/zero".into(),
                ]],
                &[],
            )
            .expect_err("a truncated batch entry must not be returned as complete");
        assert!(
            error
                .to_string()
                .contains("exec.batch output exceeded the 1048576-byte capture limit"),
            "{error}"
        );
    }

    #[test]
    fn connection_close_fails_pending_calls_fast() {
        // A server that accepts then hangs up must wake any in-flight call with an
        // error immediately, not leave it blocked until the 120s RPC deadline.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            // Drop the connection without answering.
            drop(sock);
        });
        let sock = TcpStream::connect(addr).unwrap();
        let c = BridgeClient::new(sock.try_clone().unwrap(), sock).unwrap();
        let start = Instant::now();
        let r = c.exec(&["echo", "hi"], None, &[]);
        assert!(r.is_err(), "closed transport ⇒ the call errors");
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "call woke fast, not at the 120s deadline: {:?}",
            start.elapsed()
        );
    }

    // ---- THE-313: fallible construction + bounded close/drop ----

    #[test]
    fn construction_reports_reader_thread_failure_and_reaps_child() {
        fn failing(_f: Box<dyn FnOnce() + Send>) -> std::io::Result<std::thread::JoinHandle<()>> {
            Err(std::io::Error::other("no threads"))
        }
        let (r, w) = (std::io::empty(), std::io::sink());
        let err = BridgeClient::build(r, w, None, failing).err().unwrap();
        assert!(matches!(err, BridgeError::ReaderThread(_)), "{err}");
        // With an owned child it must be killed + reaped, not leaked.
        let child = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = child.id();
        let err = BridgeClient::build(std::io::empty(), std::io::sink(), Some(child), failing)
            .err()
            .unwrap();
        assert!(matches!(err, BridgeError::ReaderThread(_)));
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "child must be reaped on construction failure"
        );
    }

    #[test]
    fn spawn_failure_is_typed() {
        let err = BridgeClient::spawn_typed(Command::new("/nonexistent/thegn-bridge-xyz"))
            .err()
            .unwrap();
        assert!(matches!(err, BridgeError::Spawn(_)));
    }

    #[test]
    fn close_is_bounded_idempotent_and_reaps_child_and_reader() {
        // close() now lets the child's EOF handler run before any kill, so use a
        // child that exits on stdin EOF (`cat`); a stdin-ignoring child only
        // ends at the caller's deadline plus the reap fallback.
        let cmd = Command::new("cat");
        let c = BridgeClient::spawn_typed(cmd).unwrap();
        let t = Instant::now();
        let r = c.close(Duration::from_secs(5));
        assert!(t.elapsed() < Duration::from_secs(5));
        assert_eq!(
            r,
            CloseReport {
                reader_finished: true,
                child_reaped: true
            }
        );
        let t = Instant::now();
        let r2 = c.close(Duration::from_secs(5));
        assert!(r2.reader_finished && r2.child_reaped);
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "repeat close is immediate"
        );
        assert!(
            c.exec(&["true"], None, &[]).is_err(),
            "calls fail after close"
        );
    }

    #[test]
    fn close_with_blocked_reader_returns_at_deadline() {
        // A reader that never yields data nor EOF: close must not hang.
        struct Stuck(std::sync::mpsc::Receiver<()>);
        impl Read for Stuck {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                let _ = self.0.recv(); // best-effort: blocks until the test drops tx
                Ok(0)
            }
        }
        let (tx, rx) = channel();
        let c = BridgeClient::new(Stuck(rx), std::io::sink()).unwrap();
        let t = Instant::now();
        let r = c.close(Duration::from_millis(100));
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(!r.reader_finished);
        drop(tx); // unblock the reader; a later close observes completion
        let r = c.close(Duration::from_secs(2));
        assert!(r.reader_finished);
    }

    #[test]
    fn pending_calls_fail_on_close_and_drop_does_not_block() {
        struct Stuck(std::sync::mpsc::Receiver<()>);
        impl Read for Stuck {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                let _ = self.0.recv(); // best-effort: blocks until the test drops tx
                Ok(0)
            }
        }
        let (tx, rx) = channel::<()>();
        let c = Arc::new(BridgeClient::new(Stuck(rx), std::io::sink()).unwrap());
        let c2 = c.clone();
        let waiter = std::thread::spawn(move || c2.exec(&["true"], None, &[]));
        std::thread::sleep(Duration::from_millis(100));
        let t = Instant::now();
        c.close(Duration::from_millis(100));
        let res = waiter.join().unwrap();
        assert!(res.is_err());
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "waiter woken by close, not RPC timeout"
        );
        // Drop with a stuck reader must return promptly.
        let t = Instant::now();
        drop(c);
        assert!(t.elapsed() < Duration::from_millis(500));
        drop(tx);
    }

    #[test]
    fn relay_thread_names_fit_the_comm_limit() {
        let stdout = relay_thread_name("stdout");
        let stderr = relay_thread_name("stderr");
        assert_eq!(stdout, "thegn-br-pout");
        assert_eq!(stderr, "thegn-br-perr");
        assert!(stdout.len() <= 15);
        assert!(stderr.len() <= 15);
        assert_ne!(stdout, stderr);
    }
}
