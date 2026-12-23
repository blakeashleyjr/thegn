//! Background DB-writer: a dedicated thread owning one long-lived [`Db`]
//! connection that drains fire-and-forget write jobs off an mpsc channel.
//!
//! That connection is also the one the terminal UI's in-process control
//! service uses ([`shared_connection`]): the process holds ONE long-lived
//! state-database connection (three descriptors: db, WAL, shm), not one per
//! consumer. The writer holds the connection's mutex only while a job runs,
//! and the service reaches it from `spawn_blocking`, so neither side makes the
//! event loop wait; a job that panics is caught under the lock so it cannot
//! poison the connection for the service.
//!
//! The compositor's hard invariant is that the event loop never blocks on I/O
//! (git, DB, subprocess). Yet many loop-side *best-effort cache* persists —
//! yank registers, `ui_state` toggles, pin state — used to call
//! `thegn_core::db::Db::open()` inline, and each open re-runs the WAL pragmas
//! plus the `user_version` migration check (with a 5s `busy_timeout` ceiling if
//! the write lock is contended). Routing those writes through this thread keeps
//! the loop non-blocking: [`persist`] queues a closure and returns immediately.
//!
//! Git is the source of truth and the DB is a cache (see CLAUDE.md). Best-effort
//! writes may be dropped at the cap; required layout/removal writes use a
//! critical class accepted beyond the cap and retained across failed DB opens.
//! A write remains queued across a failed DB open and is retried when another
//! run or flush message arrives. The session-layout persist is routed through this thread
//! (`run::persist_session_layout` captures rows on the loop and queues the
//! transaction): main.rs performs a bounded shutdown flush, and the cold
//! workspace-switch path calls `flush` before resurrecting a session whose
//! rows may still be queued. Queue overflow and critical loss are counted and
//! reported both in-session and during shutdown.
//!
//! The thread blocks on `recv()` (no polling, no `TerminalWaker` pulse). After a
//! burst it wakes once, `IDLE_CLOSE` later, to close its connection so an idle
//! process holds no writer `thegn.db` descriptors, then blocks again — zero
//! steady idle wakes, and the 0%-idle contract is untouched.
//!
//! The shared best-effort reservation limit counts jobs retained across failed
//! DB opens together with jobs still in the channel; critical jobs bypass this
//! cap. A best-effort channel append is dropped when it cannot reserve a slot.
//! In the retained queue, a best-effort append evicts the oldest retained
//! best-effort job when it leaves the retained length at or above the cap; a
//! critical append evicts an oldest retained best-effort job only when the
//! retained length was already at or above the cap. Critical jobs are never
//! evicted. Overflow drops and retained evictions are counted, and
//! [`shutdown_flush`] exposes the total for shutdown reporting and in-session
//! notices.
//! Replaceable writes retain one pending job per key, regardless of how often
//! a caller updates that key.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use termwiz::terminal::TerminalWaker;
use thegn_core::db::Db;

/// A unit of best-effort work run against the writer's connection.
type Job = Box<dyn FnOnce(&Db) + Send>;

/// The production cap bounds memory while allowing ordinary bursts to drain.
#[cfg(not(test))]
const MAX_QUEUED_JOBS: usize = 4096;
#[cfg(test)]
const MAX_QUEUED_JOBS: usize = 8;

/// How long the writer keeps its connection open with nothing to do. Kept well
/// under the idle bench's 3.5 s sample: startup writes trail into the settle,
/// and a longer close could leave the writer's main/WAL/shm handles (3 fds) open
/// at the sample (THE-2630: 18 > 16). A reopen costs one pragma pass, so one
/// second is cheap against the descriptor budget.
const PRODUCTION_IDLE_CLOSE: std::time::Duration = std::time::Duration::from_secs(1);
#[cfg(not(test))]
const IDLE_CLOSE: std::time::Duration = PRODUCTION_IDLE_CLOSE;
#[cfg(test)]
const IDLE_CLOSE: std::time::Duration = std::time::Duration::from_secs(3600);

enum Msg {
    Run(QueuedJob),
    RunCritical(QueuedJob),
    RunLatest {
        key: String,
    },
    /// A barrier: the writer acks once every earlier job has run or been retained.
    Flush(SyncSender<()>),
    /// Test-only barrier that also closes the cached connection before acking.
    #[cfg(test)]
    ResetForTest(SyncSender<bool>),
}

struct QueuedJob {
    job: Job,
    critical: bool,
}

struct Writer {
    tx: Sender<Msg>,
    state: Arc<QueueState>,
}

#[derive(Default)]
struct QueueState {
    latest: Mutex<HashMap<String, Job>>,
    depth: AtomicUsize,
    in_flight: AtomicUsize,
    dropped: AtomicU64,
    critical_lost: AtomicU64,
    overflow_warned: AtomicBool,
}

struct InFlightGuard<'a> {
    state: &'a QueueState,
}

impl<'a> InFlightGuard<'a> {
    fn new(state: &'a QueueState) -> Self {
        state.in_flight.fetch_add(1, Ordering::AcqRel);
        Self { state }
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let previous = self.state.in_flight.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(
            previous > 0,
            "finished a job without an in-flight reservation"
        );
    }
}

/// A connection shared between the writer thread and the in-process service.
type Shared = Arc<Mutex<Db>>;

/// The process's one long-lived state-database connection, opened on first use
/// by whichever of the writer thread or the in-process control service needs
/// it first. Blocking (it opens the database): never call it from the event
/// loop. A failed open is not remembered, so the next caller retries.
///
/// Keyed by the state database's path, because `Db::open` deliberately is not
/// memoized (one test process opens many isolated state dirs, and a state dir
/// removed under a running thegn must be recreated): a changed path opens a
/// fresh connection instead of handing back one to a stale file.
pub(crate) fn shared_connection() -> anyhow::Result<Shared> {
    static SLOT: Mutex<Option<(std::path::PathBuf, Shared)>> = Mutex::new(None);
    let path = thegn_core::util::xdg_state_home().join("thegn/thegn.db");
    let mut slot = SLOT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((cached, db)) = slot.as_ref()
        && *cached == path
    {
        return Ok(Arc::clone(db));
    }
    let db = Arc::new(Mutex::new(Db::open()?));
    *slot = Some((path, Arc::clone(&db)));
    Ok(db)
}

fn writer() -> MutexGuard<'static, Writer> {
    static W: OnceLock<Mutex<Writer>> = OnceLock::new();
    let writer = W
        .get_or_init(|| Mutex::new(spawn_writer_shared(shared_connection)))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    #[cfg(test)]
    let mut writer = writer;
    #[cfg(test)]
    {
        static STATE_HOME: OnceLock<Mutex<std::path::PathBuf>> = OnceLock::new();
        let current = thegn_core::util::xdg_state_home();
        let mut previous = STATE_HOME
            .get_or_init(|| Mutex::new(current.clone()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *previous != current {
            *writer = spawn_writer_shared(shared_connection);
            *previous = current;
        }
    }
    writer
}

/// [`spawn_writer`] over a connection the writer shares with other holders.
fn spawn_writer_shared(open: impl Fn() -> anyhow::Result<Shared> + Send + 'static) -> Writer {
    let (tx, rx) = channel::<Msg>();
    let state = Arc::new(QueueState::default());
    let worker_state = Arc::clone(&state);
    if let Err(error) = thegn_core::thread_name::try_spawn_named("thegn-db-writer", move || {
        run(rx, open, worker_state)
    }) {
        tracing::error!(
            target: "thegn::db",
            %error,
            "could not start the database writer thread; writes will be reported lost"
        );
    }
    Writer { tx, state }
}

/// Spawn a replacement writer for a disconnected channel, preserving the
/// session's accumulated loss totals while keeping the new writer's queue
/// reservations and pending slots scoped to its own state.
fn spawn_writer_replacing(
    previous: &Writer,
    open: impl Fn() -> anyhow::Result<Shared> + Send + 'static,
) -> Writer {
    let replacement = spawn_writer_shared(open);
    replacement
        .state
        .dropped
        .store(previous.state.dropped.load(Ordering::Relaxed), Ordering::Relaxed);
    replacement.state.critical_lost.store(
        previous.state.critical_lost.load(Ordering::Relaxed),
        Ordering::Relaxed,
    );
    replacement
}

/// Spawn the writer thread with a connection opener and return its send handle.
/// Split from [`writer`] so tests can drive [`run`] with an isolated DB.
#[cfg(test)]
fn spawn_writer(open: impl Fn() -> anyhow::Result<Db> + Send + 'static) -> Writer {
    spawn_writer_shared(move || open().map(|db| Arc::new(Mutex::new(db))))
}

/// Drain jobs in FIFO order against a lazily-opened connection. Failed opens
/// retain their jobs and retry only when another message arrives. Returns when
/// the channel closes.
fn run(rx: Receiver<Msg>, open: impl Fn() -> anyhow::Result<Shared>, state: Arc<QueueState>) {
    let mut db: Option<Shared> = None;
    let mut warned = false;
    let mut retained = VecDeque::new();
    loop {
        // While a connection is open, wait at most `IDLE_CLOSE` for the next
        // job and then close it (a single wakeup after a burst, not a poll):
        // an idle host keeps no `thegn.db` main/WAL/shm descriptors for the
        // writer. The next job reopens lazily. Retained jobs keep it open.
        let received = if db.is_some() && retained.is_empty() {
            match rx.recv_timeout(IDLE_CLOSE) {
                Ok(msg) => Ok(msg),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    db = None;
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            rx.recv().map_err(|_| ())
        };
        let Ok(msg) = received else { break };
        match msg {
            Msg::Run(job) => {
                retain_job(&mut retained, job, &state);
                drain_retained(&mut db, &mut warned, &open, &mut retained, &state);
            }
            Msg::RunCritical(job) => {
                retain_job(&mut retained, job, &state);
                drain_retained(&mut db, &mut warned, &open, &mut retained, &state);
            }
            Msg::RunLatest { key } => {
                let job = state
                    .latest
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&key);
                if let Some(job) = job {
                    retain_job(
                        &mut retained,
                        QueuedJob {
                            job,
                            critical: false,
                        },
                        &state,
                    );
                    drain_retained(&mut db, &mut warned, &open, &mut retained, &state);
                } else {
                    dequeue(&state);
                }
            }
            // FIFO: acking means every prior job has run or remains retained.
            Msg::Flush(ack) => {
                drain_retained(&mut db, &mut warned, &open, &mut retained, &state);
                let _ = ack.send(()); // best-effort: send: the consumer may be gone; a closed channel is the consumer going away
            }
            #[cfg(test)]
            Msg::ResetForTest(ack) => {
                drain_retained(&mut db, &mut warned, &open, &mut retained, &state);
                let drained = retained.is_empty();
                while retained.pop_front().is_some() {
                    dequeue(&state);
                }
                db = None;
                let _ = ack.send(drained);
            }
        }
    }
}

fn reserve(state: &QueueState) -> bool {
    let mut depth = state.depth.load(Ordering::Relaxed);
    loop {
        if depth >= MAX_QUEUED_JOBS {
            return false;
        }
        match state.depth.compare_exchange_weak(
            depth,
            depth + 1,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(actual) => depth = actual,
        }
    }
}

fn dequeue(state: &QueueState) {
    let previous = state.depth.fetch_sub(1, Ordering::AcqRel);
    debug_assert!(previous > 0, "dequeued a job without a queue reservation");
    if previous.saturating_sub(1) <= MAX_QUEUED_JOBS / 2 {
        state.overflow_warned.store(false, Ordering::Release);
    }
}

fn retain_job(retained: &mut VecDeque<QueuedJob>, job: QueuedJob, state: &QueueState) {
    if job.critical {
        if retained.len() >= MAX_QUEUED_JOBS
            && let Some(oldest_best_effort) = retained.iter().position(|queued| !queued.critical)
        {
            retained.remove(oldest_best_effort);
            dequeue(state);
            note_drop(state);
        }
        retained.push_back(job);
    } else {
        retained.push_back(job);
        if retained.len() >= MAX_QUEUED_JOBS
            && let Some(oldest_best_effort) = retained.iter().position(|queued| !queued.critical)
        {
            retained.remove(oldest_best_effort);
            dequeue(state);
            note_drop(state);
        }
    }
}

fn note_drop(state: &QueueState) -> bool {
    state.dropped.fetch_add(1, Ordering::Relaxed);
    let first = !state.overflow_warned.swap(true, Ordering::AcqRel);
    if first {
        tracing::warn!(
            dropped = state.dropped.load(Ordering::Relaxed),
            "db-writer dropped a best-effort write"
        );
    }
    if first {
        notify_drop_target("Database writes are being dropped while the database is busy");
    }
    first
}

struct DropNoticeTarget {
    tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: TerminalWaker,
}

fn drop_notice_target() -> &'static Mutex<Option<DropNoticeTarget>> {
    static TARGET: OnceLock<Mutex<Option<DropNoticeTarget>>> = OnceLock::new();
    TARGET.get_or_init(|| Mutex::new(None))
}

pub(crate) fn install_drop_notice(
    tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: TerminalWaker,
) {
    if let Ok(mut target) = drop_notice_target().lock() {
        *target = Some(DropNoticeTarget { tx, waker });
    }
}

fn notify_drop_target(message: &str) {
    if let Ok(target) = drop_notice_target().lock()
        && let Some(target) = target.as_ref()
    {
        if let Err(error) = target.tx.send(crate::hydrate::RefreshKind::Toast {
            message: message.to_owned(),
            priority: thegn_core::notification::Priority::Alert,
        }) {
            tracing::debug!(%error, "failed to send database write-loss toast");
        }
        if let Err(error) = target.waker.wake() {
            tracing::debug!(%error, "failed to wake after database write-loss toast");
        }
    }
}

/// Raise an Alert toast from a DB-writer job; no-op when no UI target is installed.
pub(crate) fn alert(message: &str) {
    notify_drop_target(message);
}

/// Deliver a bounded asynchronous status-line update from a DB-writer job.
pub(crate) fn status(message: &str) {
    if let Ok(target) = drop_notice_target().lock()
        && let Some(target) = target.as_ref()
    {
        if let Err(error) = target.tx.send(crate::hydrate::RefreshKind::PrActionStatus(
            message.to_owned(),
        )) {
            tracing::debug!(%error, "failed to send database status update");
        }
        if let Err(error) = target.waker.wake() {
            tracing::debug!(%error, "failed to wake after database status update");
        }
    }
}

fn enqueue_job(writer: &Writer, job: Job) -> Result<bool, Job> {
    if !reserve(&writer.state) {
        note_drop(&writer.state);
        return Ok(false);
    }
    if let Err(error) = writer.tx.send(Msg::Run(QueuedJob {
        job,
        critical: false,
    })) {
        dequeue(&writer.state);
        tracing::debug!(%error, "db-writer stopped before write could be queued");
        return match error.0 {
            Msg::Run(queued) => Err(queued.job),
            _ => unreachable!("enqueue sent a Run message"),
        };
    }
    Ok(true)
}

#[cfg(test)]
fn enqueue(writer: &Writer, job: impl FnOnce(&Db) + Send + 'static) -> bool {
    match enqueue_job(writer, Box::new(job)) {
        Ok(accepted) => accepted,
        Err(_job) => {
            note_drop(&writer.state);
            false
        }
    }
}

fn enqueue_recovering(
    writer: &mut Writer,
    job: Job,
    open: impl Fn() -> anyhow::Result<Shared> + Send + 'static,
) -> bool {
    let job = match enqueue_job(writer, job) {
        Ok(accepted) => return accepted,
        Err(job) => job,
    };
    let replacement = spawn_writer_replacing(writer, open);
    *writer = replacement;
    match enqueue_job(writer, job) {
        Ok(accepted) => accepted,
        Err(_job) => {
            note_drop(&writer.state);
            tracing::debug!("db-writer stopped before recovered write could be queued");
            false
        }
    }
}

/// A remote client owns no workspace state, so every write to the local store
/// is dropped before it can start the writer (which would open the database).
fn skipped_in_remote_mode() -> bool {
    let remote = crate::remote_mode::active();
    if remote {
        tracing::debug!(target: "thegn::remote", "persist skipped in remote mode");
    }
    remote
}

/// Queue required resurrection/removal state. Critical jobs bypass the
/// best-effort cap and are never evicted while a DB open is unavailable.
/// Like `persist`, a disconnected writer is restarted and the write retried
/// before the write is counted as lost.
pub(crate) fn persist_critical(job: impl FnOnce(&Db) + Send + 'static) {
    persist_critical_reported(job);
}

/// Queue a critical job and report whether the writer accepted it.
pub(crate) fn persist_critical_reported(job: impl FnOnce(&Db) + Send + 'static) -> bool {
    if skipped_in_remote_mode() {
        return false;
    }
    let mut writer = writer();
    persist_critical_recovering(&mut writer, Box::new(job), shared_connection)
}

#[cfg(test)]
pub(crate) fn persist_critical_to_closed_writer_for_test(
    job: impl FnOnce(&Db) + Send + 'static,
) -> bool {
    let (tx, rx) = channel();
    drop(rx);
    let writer = Writer {
        tx,
        state: Arc::new(QueueState::default()),
    };
    persist_critical_for(&writer, job)
}

fn persist_critical_for(writer: &Writer, job: impl FnOnce(&Db) + Send + 'static) -> bool {
    match send_critical(writer, Box::new(job)) {
        Ok(()) => true,
        Err(_job) => {
            writer.state.critical_lost.fetch_add(1, Ordering::Relaxed);
            tracing::warn!("db-writer stopped before critical write could be queued");
            notify_drop_target("A required database write was lost");
            false
        }
    }
}

/// Send a critical job, handing it back if the writer thread is gone.
fn send_critical(writer: &Writer, job: Job) -> Result<(), Job> {
    writer.state.depth.fetch_add(1, Ordering::AcqRel);
    if let Err(error) = writer.tx.send(Msg::RunCritical(QueuedJob {
        job,
        critical: true,
    })) {
        writer.state.depth.fetch_sub(1, Ordering::AcqRel);
        return match error.0 {
            Msg::RunCritical(queued) => Err(queued.job),
            _ => unreachable!("send_critical sent a RunCritical message"),
        };
    }
    Ok(())
}

/// `enqueue_recovering` for critical jobs: a stopped writer is restarted
/// once and the job resent before it is counted as a required-write loss.
fn persist_critical_recovering(
    writer: &mut Writer,
    job: Job,
    open: impl Fn() -> anyhow::Result<Shared> + Send + 'static,
) -> bool {
    let job = match send_critical(writer, job) {
        Ok(()) => return true,
        Err(job) => job,
    };
    let replacement = spawn_writer_replacing(writer, open);
    *writer = replacement;
    persist_critical_for(writer, job)
}

fn drain_retained(
    db: &mut Option<Shared>,
    warned: &mut bool,
    open: &impl Fn() -> anyhow::Result<Shared>,
    retained: &mut VecDeque<QueuedJob>,
    state: &QueueState,
) {
    loop {
        if db.is_none() && !retained.is_empty() {
            match open() {
                Ok(d) => {
                    *db = Some(d);
                    *warned = false;
                }
                Err(e) => {
                    if !*warned {
                        tracing::warn!("db-writer: open failed, retaining writes for retry: {e}");
                        *warned = true;
                    }
                    return;
                }
            }
        }
        let Some(shared) = db.as_ref().map(Arc::clone) else {
            return;
        };
        let mut panicked = false;
        while let Some(job) = retained.pop_front() {
            let _in_flight = InFlightGuard::new(state);
            dequeue(state);
            // A panicking job must not unwind out of `run`: that would end the
            // writer thread, silently lose every retained (even critical)
            // write, and turn every later persist into a reported drop for
            // the rest of the session. The panic hook already logs it.
            // Hold the connection only for this job. A panic is caught while the
            // guard is held so the mutex is never poisoned for the other holder.
            let QueuedJob { job, critical } = job;
            let guard = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&guard)));
            drop(guard);
            if outcome.is_err() {
                tracing::error!(target: "thegn::db", "db-writer job panicked; continuing");
                if critical {
                    state.critical_lost.fetch_add(1, Ordering::Relaxed);
                    notify_drop_target("A required database write was lost");
                } else {
                    note_drop(state);
                }
                panicked = true;
                break;
            }
        }
        if !panicked {
            return;
        }
        // Re-acquire the connection before running the rest of the queue. It
        // is the shared one, so this re-reads it rather than opening anew; the
        // `Db` transaction guards roll back as a panicking job unwinds.
        *db = None;
    }
}

/// Queue a best-effort DB write to run on the writer thread, in send order.
/// Fire-and-forget: returns immediately and never blocks the caller, so it is
/// safe to call from the event loop. A disconnected writer is restarted and
/// the write is retried; a full queue increments the drop counter and emits
/// one warning per overflow episode.
pub(crate) fn persist(job: impl FnOnce(&Db) + Send + 'static) {
    if skipped_in_remote_mode() {
        return;
    }
    let mut writer = writer();
    enqueue_recovering(&mut writer, Box::new(job), shared_connection);
}

/// Queue a replaceable write. A queued write is skipped if a newer value for
/// the same key arrived before the writer began it. Replacements keep the FIFO
/// position of the key's first pending enqueue, so the newest value can run
/// ahead of `persist` jobs queued after that first `persist_latest` call.
pub(crate) fn persist_latest(key: String, job: impl FnOnce(&Db) + Send + 'static) {
    if skipped_in_remote_mode() {
        return;
    }
    let writer = writer();
    enqueue_latest(&writer, key, job);
}

fn enqueue_latest(writer: &Writer, key: String, job: impl FnOnce(&Db) + Send + 'static) -> bool {
    // Keys must come from a small fixed set so the pending-slot map stays bounded.
    let mut latest = writer
        .state
        .latest
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(slot) = latest.get_mut(&key) {
        *slot = Box::new(job);
        return true;
    }
    if !reserve(&writer.state) {
        note_drop(&writer.state);
        return false;
    }
    latest.insert(key.clone(), Box::new(job));
    if let Err(error) = writer.tx.send(Msg::RunLatest { key: key.clone() }) {
        latest.remove(&key);
        dequeue(&writer.state);
        note_drop(&writer.state);
        tracing::debug!(%error, "db-writer stopped before replaceable write could be queued");
        return false;
    }
    true
}

/// Wait until every earlier channel message has been handled, or `timeout`
/// elapses. A retained job whose DB open still fails remains pending even when
/// this barrier acks. Test-only: production switches order their writes on the
/// writer itself (workspace_switch_prep).
#[cfg(test)]
pub(crate) fn flush(timeout: Duration) -> bool {
    let (ack_tx, ack_rx) = sync_channel(0);
    if writer().tx.send(Msg::Flush(ack_tx)).is_err() {
        return false;
    }
    ack_rx.recv_timeout(timeout).is_ok()
}

/// Drain queued writes and close the cached connection so the next test can
/// open the shared writer against its own isolated state root.
#[cfg(test)]
pub(crate) fn reset_for_test(timeout: Duration) -> bool {
    let (ack_tx, ack_rx) = sync_channel(0);
    if writer().tx.send(Msg::ResetForTest(ack_tx)).is_err() {
        return false;
    }
    matches!(ack_rx.recv_timeout(timeout), Ok(true))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShutdownFlush {
    pub(crate) drained: bool,
    /// The writer thread could not take the flush barrier (it never started or
    /// has exited), so nothing queued will run; `pending` is not a backlog.
    pub(crate) writer_gone: bool,
    pub(crate) pending: usize,
    pub(crate) dropped: u64,
    pub(crate) critical_lost: u64,
}

/// Bounded shutdown barrier with enough detail to report writes still queued or lost.
pub(crate) fn shutdown_flush(timeout: Duration) -> ShutdownFlush {
    let writer = writer();
    let snapshot = Writer {
        tx: writer.tx.clone(),
        state: Arc::clone(&writer.state),
    };
    drop(writer);
    shutdown_flush_for(&snapshot, timeout)
}

fn shutdown_flush_for(writer: &Writer, timeout: Duration) -> ShutdownFlush {
    let (ack_tx, ack_rx) = sync_channel(0);
    let (acked, writer_gone) = if writer.tx.send(Msg::Flush(ack_tx)).is_err() {
        (false, true)
    } else {
        match ack_rx.recv_timeout(timeout) {
            Ok(()) => (true, false),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (false, false),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => (false, true),
        }
    };
    let pending =
        writer.state.depth.load(Ordering::Acquire) + writer.state.in_flight.load(Ordering::Acquire);
    ShutdownFlush {
        drained: acked && pending == 0,
        writer_gone,
        pending,
        dropped: writer.state.dropped.load(Ordering::Relaxed),
        critical_lost: writer.state.critical_lost.load(Ordering::Relaxed),
    }
}

pub(crate) fn shutdown_notice(flush: &ShutdownFlush) -> Option<String> {
    if flush.drained && flush.dropped == 0 && flush.critical_lost == 0 {
        return None;
    }
    if flush.drained && flush.critical_lost == 0 {
        return Some(format!(
            "thegn: {} best-effort database write(s) were dropped this session",
            flush.dropped
        ));
    }
    let mut details = Vec::new();
    // A drained flush has nothing pending; only earlier losses remain.
    if !flush.drained {
        if !flush.writer_gone {
            details.push(format!("{} write(s) still pending", flush.pending));
        } else if flush.pending > 0 {
            details.push(format!("{} queued write(s) not written", flush.pending));
        }
    }
    if flush.dropped > 0 {
        details.push(format!("{} write(s) dropped", flush.dropped));
    }
    if flush.critical_lost > 0 {
        details.push(format!("{} required write(s) lost", flush.critical_lost));
    }
    let headline = if flush.drained {
        "thegn: database writes were lost this session"
    } else if flush.writer_gone {
        "thegn: database writer unavailable at shutdown"
    } else {
        "thegn: database shutdown flush incomplete"
    };
    if details.is_empty() {
        return Some(headline.to_string());
    }
    Some(format!("{headline} ({})", details.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::store::WorkspaceStore;

    type TempWriter = (Writer, std::path::PathBuf, tempfile::TempDir);

    /// A writer over a private throwaway on-disk DB.
    fn temp_writer() -> TempWriter {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let p = path.clone();
        (spawn_writer(move || Db::open_at(&p)), path, dir)
    }

    fn barrier(writer: &Writer) {
        let (ack_tx, ack_rx) = sync_channel(0);
        writer.tx.send(Msg::Flush(ack_tx)).unwrap();
        ack_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn production_idle_close_is_under_the_idle_bench_sample() {
        // The idle bench samples db fds 3.5 s after launch; the writer must
        // have closed its connection by then once startup writes stop.
        assert!(PRODUCTION_IDLE_CLOSE <= Duration::from_secs(2));
    }

    #[test]
    fn writes_run_in_fifo_order_last_wins() {
        let (writer, path, _dir) = temp_writer();
        for v in ["first", "second", "third"] {
            let v = v.to_string();
            assert!(enqueue(&writer, move |db| {
                let _ = db.set_ui_state("t", "k", &v); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
            }));
        }
        barrier(&writer);
        // Reopen independently: the last queued write wins (FIFO).
        let db = Db::open_at(&path).unwrap();
        assert_eq!(db.get_ui_state("t", "k").unwrap().as_deref(), Some("third"));
    }

    #[test]
    fn flush_barrier_waits_for_queued_work() {
        let (writer, path, _dir) = temp_writer();
        assert!(enqueue(&writer, |db| {
            let _ = db.set_ui_state("t", "flushed", "yes"); // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
        }));
        barrier(&writer); // must not return before the write above ran
        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.get_ui_state("t", "flushed").unwrap().as_deref(),
            Some("yes")
        );
    }

    #[test]
    fn best_effort_write_restarts_a_closed_writer_channel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recovered.db");
        let (tx, rx) = channel();
        drop(rx);
        let mut writer = Writer {
            tx,
            state: Arc::new(QueueState::default()),
        };
        let open_path = path.clone();
        assert!(!enqueue(&writer, |_db| {}));
        assert_eq!(writer.state.dropped.load(Ordering::Relaxed), 1);

        assert!(enqueue_recovering(
            &mut writer,
            Box::new(|db| {
                let _ = db.set_ui_state("t", "recovered", "yes");
            }),
            move || Db::open_at(&open_path).map(|db| Arc::new(Mutex::new(db))),
        ));
        barrier(&writer);

        assert_eq!(writer.state.dropped.load(Ordering::Relaxed), 1);
        let shutdown = shutdown_flush_for(&writer, Duration::from_secs(5));
        assert!(shutdown.drained);
        assert_eq!(shutdown.dropped, 1);
        assert_eq!(
            shutdown_notice(&shutdown).as_deref(),
            Some("thegn: 1 best-effort database write(s) were dropped this session")
        );

        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.get_ui_state("t", "recovered").unwrap().as_deref(),
            Some("yes")
        );
    }

    /// A critical write to a stopped writer thread restarts it, exactly as a
    /// best-effort `persist` does, instead of being reported lost while the
    /// next best-effort write would have recovered.
    #[test]
    fn critical_write_restarts_a_closed_writer_channel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("critical-recovered.db");
        let (tx, rx) = channel();
        drop(rx);
        let mut writer = Writer {
            tx,
            state: Arc::new(QueueState::default()),
        };
        let open_path = path.clone();
        assert!(!persist_critical_for(&writer, |_db| {}));
        assert_eq!(writer.state.critical_lost.load(Ordering::Relaxed), 1);

        assert!(persist_critical_recovering(
            &mut writer,
            Box::new(|db| {
                db.set_ui_state("t", "critical-recovered", "yes").unwrap();
            }),
            move || Db::open_at(&open_path).map(|db| Arc::new(Mutex::new(db))),
        ));
        barrier(&writer);

        assert_eq!(writer.state.critical_lost.load(Ordering::Relaxed), 1);
        let shutdown = shutdown_flush_for(&writer, Duration::from_secs(5));
        assert!(shutdown.drained);
        assert_eq!(shutdown.critical_lost, 1);
        assert!(
            shutdown_notice(&shutdown)
                .unwrap()
                .contains("1 required write(s) lost")
        );
        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.get_ui_state("t", "critical-recovered")
                .unwrap()
                .as_deref(),
            Some("yes")
        );
    }

    #[test]
    fn sidebar_writer_rebinds_between_isolated_state_roots() {
        for value in ["first-root", "second-root"] {
            let _state = crate::testenv::IsolatedState::new();
            let value = value.to_string();
            let written = value.clone();
            persist(move |db| {
                db.set_ui_state("sidebar", "writer_isolation", &written)
                    .unwrap();
            });
            let flushed = shutdown_flush(Duration::from_secs(5));
            assert!(flushed.drained, "sidebar state write was not drained");

            let db = Db::open().unwrap();
            let stored = db.get_ui_state("sidebar", "writer_isolation").unwrap();
            assert_eq!(stored.as_deref(), Some(value.as_str()));
        }
    }

    #[test]
    fn persist_latest_coalesces_queued_values_by_key() {
        let (writer, path, _dir) = temp_writer();
        let (started_tx, started_rx) = channel();
        let (release_tx, release_rx) = channel();
        assert!(enqueue(&writer, move |_db| {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        }));
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for value in ["first", "second", "third"] {
            let value = value.to_string();
            let ran = Arc::clone(&ran);
            assert!(enqueue_latest(
                &writer,
                "replaceable".to_string(),
                move |db| {
                    ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    db.set_ui_state("t", "latest", &value).unwrap();
                }
            ));
        }
        release_tx.send(()).unwrap();
        barrier(&writer);

        assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);
        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.get_ui_state("t", "latest").unwrap().as_deref(),
            Some("third")
        );
    }

    #[test]
    fn lock_contention_does_not_block_enqueue_and_recovers_after_commit() {
        let (writer, path, _dir) = temp_writer();
        assert!(enqueue(&writer, |db| {
            db.set_ui_state("t", "ready", "yes").unwrap();
        }));
        barrier(&writer);
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();

        let started = std::time::Instant::now();
        assert!(enqueue(&writer, |db| {
            db.set_ui_state("t", "locked", "written").unwrap();
        }));
        assert!(started.elapsed() < Duration::from_millis(50));

        let (ack_tx, ack_rx) = sync_channel(0);
        writer.tx.send(Msg::Flush(ack_tx)).unwrap();
        assert!(ack_rx.recv_timeout(Duration::from_millis(100)).is_err());

        lock.execute_batch("COMMIT").unwrap();
        ack_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.get_ui_state("t", "locked").unwrap().as_deref(),
            Some("written")
        );
    }

    #[test]
    fn open_failure_is_survived_without_panic() {
        // An opener that always fails: jobs remain retained, the thread stays
        // alive, and the flush barrier still acks.
        let writer = spawn_writer(|| anyhow::bail!("no db for you"));
        assert!(enqueue(&writer, |_db| {
            unreachable!("open never succeeds")
        }));
        let (ack_tx, ack_rx) = sync_channel(0);
        writer.tx.send(Msg::Flush(ack_tx)).unwrap();
        assert!(ack_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        assert_eq!(writer.state.dropped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn open_failure_retains_writes_until_open_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recovery.db");
        let opener_path = path.clone();
        let opens = Arc::new(AtomicUsize::new(0));
        let opener_count = Arc::clone(&opens);
        let writer = spawn_writer(move || {
            if opener_count.fetch_add(1, Ordering::SeqCst) == 0 {
                anyhow::bail!("transient open failure")
            }
            Db::open_at(&opener_path)
        });
        let order = Arc::new(Mutex::new(Vec::new()));
        for value in ["a", "b"] {
            let order = Arc::clone(&order);
            let value = value.to_string();
            assert!(enqueue(&writer, move |db| {
                order.lock().unwrap().push(value.clone());
                db.set_ui_state("t", "k", &value).unwrap();
            }));
        }
        barrier(&writer);

        assert_eq!(
            *order.lock().unwrap(),
            vec!["a".to_string(), "b".to_string()]
        );
        let db = Db::open_at(&path).unwrap();
        assert_eq!(db.get_ui_state("t", "k").unwrap().as_deref(), Some("b"));
        assert_eq!(writer.state.dropped.load(Ordering::Relaxed), 0);
        assert!(opens.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn persistently_failing_open_counts_overflow_and_retained_evictions() {
        let writer = spawn_writer(|| anyhow::bail!("database stays unavailable"));
        let mut accepted = 0usize;
        let mut overflows = 0usize;
        for _ in 0..(MAX_QUEUED_JOBS + 3) {
            if enqueue(&writer, |_db| {}) {
                accepted += 1;
            } else {
                overflows += 1;
            }
        }
        barrier(&writer);

        let retained = MAX_QUEUED_JOBS - 1;
        let evictions = accepted - retained;
        assert_eq!(
            writer.state.dropped.load(Ordering::Relaxed),
            (overflows + evictions) as u64
        );
        assert_eq!(writer.state.depth.load(Ordering::Relaxed), retained);
        let (ack_tx, ack_rx) = sync_channel(0);
        writer.tx.send(Msg::Flush(ack_tx)).unwrap();
        assert!(ack_rx.recv_timeout(Duration::from_secs(5)).is_ok());
    }

    #[test]
    fn writer_with_a_dead_receiver_reports_drops() {
        let (tx, rx) = channel();
        drop(rx);
        let writer = Writer {
            tx,
            state: Arc::new(QueueState::default()),
        };

        assert!(!enqueue(&writer, |_db| {}));
        assert!(!persist_critical_for(&writer, |_db| {}));
        assert_eq!(writer.state.dropped.load(Ordering::Relaxed), 1);
        assert_eq!(writer.state.critical_lost.load(Ordering::Relaxed), 1);
        assert_eq!(writer.state.depth.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn critical_send_to_stopped_writer_has_separate_loss_accounting() {
        let (tx, rx) = channel();
        drop(rx);
        let writer = Writer {
            tx,
            state: Arc::new(QueueState::default()),
        };

        assert!(!persist_critical_for(&writer, |_db| {}));
        assert_eq!(writer.state.dropped.load(Ordering::Relaxed), 0);
        assert_eq!(writer.state.critical_lost.load(Ordering::Relaxed), 1);
        assert_eq!(writer.state.depth.load(Ordering::Relaxed), 0);
        let notice = shutdown_notice(&ShutdownFlush {
            drained: false,
            writer_gone: true,
            pending: 0,
            dropped: 0,
            critical_lost: 1,
        })
        .unwrap();
        assert!(notice.contains("1 required write(s) lost"));
        assert!(notice.contains("database writer unavailable"));
        assert!(!notice.contains("still pending"));
    }

    /// A writer whose thread is gone must not report a contradictory
    /// "0 write(s) still pending" flush; it reports the writer as unavailable.
    #[test]
    fn shutdown_flush_with_dead_writer_reports_writer_unavailable() {
        let (tx, rx) = channel();
        drop(rx);
        let writer = Writer {
            tx,
            state: Arc::new(QueueState::default()),
        };

        let flush = shutdown_flush_for(&writer, Duration::from_millis(10));
        assert!(!flush.drained);
        assert!(flush.writer_gone);
        assert_eq!(flush.pending, 0);
        let notice = shutdown_notice(&flush).unwrap();
        assert_eq!(notice, "thegn: database writer unavailable at shutdown");
        assert!(!notice.contains("0 write(s) still pending"));
    }

    #[test]
    fn shutdown_notice_reports_pending_and_dropped_writes() {
        assert_eq!(
            shutdown_notice(&ShutdownFlush {
                drained: true,
                writer_gone: false,
                pending: 0,
                dropped: 0,
                critical_lost: 0,
            }),
            None
        );
        let timed_out = shutdown_notice(&ShutdownFlush {
            drained: false,
            writer_gone: false,
            pending: 3,
            dropped: 0,
            critical_lost: 0,
        })
        .unwrap();
        assert!(timed_out.contains("3 write(s) still pending"));
        let dropped = shutdown_notice(&ShutdownFlush {
            drained: true,
            writer_gone: false,
            pending: 0,
            dropped: 2,
            critical_lost: 0,
        })
        .unwrap();
        assert_eq!(
            dropped,
            "thegn: 2 best-effort database write(s) were dropped this session"
        );
    }

    /// A flush that fully drained must not call itself incomplete or claim
    /// "0 write(s) still pending" just because a required write was lost
    /// earlier in the session (e.g. a critical job panicked).
    #[test]
    fn drained_flush_with_critical_loss_is_not_reported_incomplete() {
        let notice = shutdown_notice(&ShutdownFlush {
            drained: true,
            writer_gone: false,
            pending: 0,
            dropped: 2,
            critical_lost: 1,
        })
        .unwrap();
        assert_eq!(
            notice,
            "thegn: database writes were lost this session \
             (2 write(s) dropped, 1 required write(s) lost)"
        );
        assert!(!notice.contains("still pending"));
        assert!(!notice.contains("incomplete"));
    }

    #[test]
    fn shutdown_flush_reports_a_blocked_job_as_pending() {
        let (writer, _path, _dir) = temp_writer();
        let (started_tx, started_rx) = channel();
        let (release_tx, release_rx) = channel();
        assert!(enqueue(&writer, move |_db| {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        }));
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let result = shutdown_flush_for(&writer, Duration::from_millis(10));
        assert!(!result.drained);
        assert!(!result.writer_gone);
        assert!(result.pending >= 1);

        release_tx.send(()).unwrap();
        barrier(&writer);
    }

    #[test]
    fn panicking_job_does_not_stop_the_writer() {
        let (writer, path, _dir) = temp_writer();
        let (started_tx, started_rx) = channel();
        let (release_tx, release_rx) = channel::<()>();
        // Hold the writer so the panicking job and the critical write are
        // both queued behind it.
        assert!(enqueue(&writer, move |_db| {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
        }));
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(persist_critical_for(&writer, |_db| {
            panic!("injected critical db job panic before write")
        }));
        assert!(persist_critical_for(&writer, |db| {
            db.set_ui_state("t", "after-panic", "queued").unwrap();
        }));
        drop(release_tx);
        barrier(&writer);
        let shutdown = shutdown_flush_for(&writer, Duration::from_secs(5));
        assert!(shutdown.drained);
        assert_eq!(shutdown.pending, 0);
        assert_eq!(shutdown.dropped, 0);
        assert_eq!(shutdown.critical_lost, 1);
        assert!(
            shutdown_notice(&shutdown)
                .unwrap()
                .contains("1 required write(s) lost")
        );
        // A later write still reaches a live writer.
        assert!(enqueue(&writer, |db| {
            db.set_ui_state("t", "later", "yes").unwrap();
        }));
        barrier(&writer);

        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.get_ui_state("t", "after-panic").unwrap().as_deref(),
            Some("queued")
        );
        assert_eq!(
            db.get_ui_state("t", "later").unwrap().as_deref(),
            Some("yes")
        );
        assert_eq!(writer.state.depth.load(Ordering::Acquire), 0);
        assert_eq!(writer.state.in_flight.load(Ordering::Acquire), 0);
        assert_eq!(writer.state.dropped.load(Ordering::Relaxed), 0);
        assert_eq!(writer.state.critical_lost.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn in_flight_guard_releases_count_during_unwind() {
        let state = QueueState::default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _in_flight = InFlightGuard::new(&state);
            panic!("job panic");
        }));

        assert!(result.is_err());
        assert_eq!(state.in_flight.load(Ordering::Acquire), 0);
    }

    #[test]
    fn bounded_queue_drops_overflow_without_blocking() {
        let (writer, _path, _dir) = temp_writer();
        let (started_tx, started_rx) = channel();
        let (release_tx, release_rx) = channel();
        assert!(enqueue(&writer, move |_db| {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        }));
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let ran = Arc::new(AtomicUsize::new(0));
        let mut accepted = 0;
        let mut dropped = 0;
        for _ in 0..(MAX_QUEUED_JOBS + 5) {
            let ran = Arc::clone(&ran);
            let started = std::time::Instant::now();
            if enqueue(&writer, move |_db| {
                ran.fetch_add(1, Ordering::SeqCst);
            }) {
                accepted += 1;
            } else {
                dropped += 1;
            }
            assert!(started.elapsed() < Duration::from_millis(50));
        }
        assert_eq!(accepted, MAX_QUEUED_JOBS);
        assert_eq!(dropped, 5);
        assert_eq!(writer.state.dropped.load(Ordering::Relaxed), 5);

        release_tx.send(()).unwrap();
        barrier(&writer);
        assert_eq!(ran.load(Ordering::SeqCst), MAX_QUEUED_JOBS);
        assert_eq!(writer.state.depth.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn overflow_warning_rearms_after_queue_drains_below_half() {
        let state = QueueState::default();
        for _ in 0..MAX_QUEUED_JOBS {
            assert!(reserve(&state));
        }

        assert!(note_drop(&state));
        dequeue(&state);
        assert!(state.overflow_warned.load(Ordering::Acquire));
        assert!(!note_drop(&state));
        assert_eq!(state.dropped.load(Ordering::Relaxed), 2);
        assert!(state.overflow_warned.load(Ordering::Acquire));

        while state.depth.load(Ordering::Relaxed) > MAX_QUEUED_JOBS / 2 {
            dequeue(&state);
        }
        assert!(!state.overflow_warned.load(Ordering::Acquire));
        assert!(note_drop(&state));
    }

    #[test]
    fn critical_write_evicts_best_effort_and_runs_after_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("critical-recovery.db");
        let opener_path = path.clone();
        let recover = Arc::new(AtomicBool::new(false));
        let should_recover = Arc::clone(&recover);
        let writer = spawn_writer(move || {
            if !should_recover.load(Ordering::SeqCst) {
                anyhow::bail!("database remains unavailable until recovery")
            }
            Db::open_at(&opener_path)
        });
        let order = Arc::new(Mutex::new(Vec::new()));
        let initial_critical_order = Arc::clone(&order);
        assert!(persist_critical_for(&writer, move |_db| {
            initial_critical_order.lock().unwrap().push(usize::MIN);
        }));
        for value in 0..(MAX_QUEUED_JOBS - 1) {
            let order = Arc::clone(&order);
            assert!(enqueue(&writer, move |_db| {
                order.lock().unwrap().push(value);
            }));
        }
        barrier(&writer);

        let critical_ran = Arc::new(AtomicBool::new(false));
        let critical_ran_job = Arc::clone(&critical_ran);
        let critical_order = Arc::clone(&order);
        persist_critical_for(&writer, move |db| {
            db.set_ui_state("t", "required", "saved").unwrap();
            critical_ran_job.store(true, Ordering::SeqCst);
            critical_order.lock().unwrap().push(usize::MAX);
        });
        recover.store(true, Ordering::SeqCst);
        barrier(&writer);

        assert!(critical_ran.load(Ordering::SeqCst));
        assert_eq!(writer.state.dropped.load(Ordering::Relaxed), 1);
        assert_eq!(
            *order.lock().unwrap(),
            std::iter::once(usize::MIN)
                .chain(1..(MAX_QUEUED_JOBS - 1))
                .chain(std::iter::once(usize::MAX))
                .collect::<Vec<_>>()
        );
        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.get_ui_state("t", "required").unwrap().as_deref(),
            Some("saved")
        );
    }

    #[test]
    fn critical_writes_are_accepted_past_the_queue_cap() {
        let writer = spawn_writer(|| anyhow::bail!("database stays unavailable"));
        let ran = Arc::new(AtomicUsize::new(0));
        for _ in 0..(MAX_QUEUED_JOBS + 3) {
            let ran = Arc::clone(&ran);
            assert!(persist_critical_for(&writer, move |_db| {
                ran.fetch_add(1, Ordering::SeqCst);
            }));
        }
        barrier(&writer);
        assert_eq!(
            writer.state.depth.load(Ordering::Relaxed),
            MAX_QUEUED_JOBS + 3
        );
        assert_eq!(writer.state.dropped.load(Ordering::Relaxed), 0);
        assert_eq!(writer.state.critical_lost.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn latest_slot_holds_one_job_per_key_under_contention() {
        let (writer, path, _dir) = temp_writer();
        let (started_tx, started_rx) = channel();
        let (release_tx, release_rx) = channel();
        assert!(enqueue(&writer, move |_db| {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        }));
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let ran = Arc::new(AtomicUsize::new(0));
        for value in 0..10_000 {
            let ran = Arc::clone(&ran);
            assert!(enqueue_latest(
                &writer,
                "replaceable".to_string(),
                move |db| {
                    ran.fetch_add(1, Ordering::SeqCst);
                    db.set_ui_state("t", "latest-many", &value.to_string())
                        .unwrap();
                }
            ));
        }
        assert_eq!(writer.state.latest.lock().unwrap().len(), 1);
        assert!(writer.state.depth.load(Ordering::Relaxed) <= 1);

        release_tx.send(()).unwrap();
        barrier(&writer);
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.get_ui_state("t", "latest-many").unwrap().as_deref(),
            Some("9999")
        );
    }

    #[test]
    fn the_writer_and_the_service_share_one_connection_per_state_path() {
        let first = crate::testenv::IsolatedState::new();
        let a = shared_connection().unwrap();
        let b = shared_connection().unwrap();
        assert!(
            Arc::ptr_eq(&a, &b),
            "one state path is one long-lived connection, not one per consumer"
        );
        drop(first);
        let _second = crate::testenv::IsolatedState::new();
        let c = shared_connection().unwrap();
        assert!(
            !Arc::ptr_eq(&a, &c),
            "a different state path must not be served the old connection"
        );
    }

    #[test]
    fn a_panicking_job_does_not_poison_the_shared_connection_or_stop_the_writer() {
        let shared = Arc::new(Mutex::new(Db::open_memory().unwrap()));
        let handed = Arc::clone(&shared);
        let writer = spawn_writer_shared(move || Ok(Arc::clone(&handed)));
        assert!(enqueue(&writer, |_db| panic!("job failure under test")));
        assert!(enqueue(&writer, |db| {
            db.set_ui_state("t", "after", "ran").unwrap();
        }));
        barrier(&writer);
        let db = shared.lock().expect("a caught panic leaves the lock clean");
        assert_eq!(
            db.get_ui_state("t", "after").unwrap().as_deref(),
            Some("ran")
        );
    }
}
