//! Attach and event streams with reconnect.
//!
//! A [`LiveStream`] owns one WebSocket at a time and a
//! `StreamState` that enforces the stream contract across reconnects. All
//! work happens inside [`LiveStream::next`]: it reads frames, flushes queued
//! input from [`StreamSender`]s, and on a lost transport yields
//! [`StreamItem::Reconnecting`], sleeps the backoff on the next call, and
//! reattaches without scrollback history (the client already holds it).

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use futures::StreamExt as _;
use futures::channel::mpsc;
use futures::future::{Either, select};
use thegn_proto::attach_stream::{Admitted, StreamPhase, StreamState};
use thegn_proto::caps;
use thegn_proto::control_wire::{EventFrame, FeedFilter, Hello, HelloLimits};
use thegn_proto::view::{TopicId, ViewCommand};

use crate::backoff::{AttemptCounter, ReconnectPolicy};
use crate::dto::AttachKind;
use crate::error::ClientError;
use crate::http::escape;
use crate::platform::{input_clock_ms, jitter_unit, monotonic_ms};
use crate::transport::{BoxFuture, Transport, WsConnection, WsIncoming, WsOutgoing};

const MAX_QUEUED_OUTGOING_BYTES: usize = 256 * 1024;
const DEFAULT_INPUT_TTL: Duration = Duration::from_secs(3);

/// What a stream is attached to.
#[derive(Debug, Clone)]
pub(crate) enum StreamTarget {
    Attach {
        session: String,
        client_id: String,
        kind: AttachKind,
        rows: u16,
        cols: u16,
    },
    Events {
        filter: FeedFilter,
    },
    /// The view stream. `topics` is what to (re)subscribe on every connection;
    /// it follows the subscribe and unsubscribe commands sent on the stream.
    Views {
        topics: Vec<TopicId>,
    },
}

impl StreamTarget {
    /// The WebSocket path. `history` asks the daemon for the scrollback tail
    /// in the snapshot: wanted on first attach, never on a reconnect.
    pub(crate) fn path(&self, history: bool) -> String {
        let path = match self {
            Self::Attach {
                session,
                client_id,
                kind,
                rows,
                cols,
            } => format!(
                "/v1/sessions/{}/attach?client_id={}&rows={rows}&cols={cols}&observer={}&history={history}{}",
                escape(session),
                escape(client_id),
                *kind == AttachKind::Observer,
                // A reconnect (`history=false`) must not resize the shared
                // terminal to this client's size (feature `attach-keep-size`;
                // an older daemon ignores the parameter).
                if history { "" } else { "&resize=keep" },
            ),
            Self::Events { filter } => events_path(filter),
            Self::Views { .. } => "/v1/views".into(),
        };
        let separator = if path.contains('?') { '&' } else { '?' };
        format!("{path}{separator}caps={}", caps::CLIENT.join(","))
    }

    fn state(&self) -> StreamState {
        match self {
            Self::Attach { session, .. } => StreamState::attach(session.clone()),
            Self::Events { .. } => StreamState::events(),
            Self::Views { .. } => StreamState::views(),
        }
    }
}

fn events_path(filter: &FeedFilter) -> String {
    let mut params = Vec::new();
    if let Some(kinds) = &filter.kinds {
        params.push(format!("kinds={}", escape(&kinds.join(","))));
    }
    if let Some(session) = &filter.session {
        params.push(format!("session={}", escape(session)));
    }
    if filter.signal_lag {
        params.push("signal_lag=1".into());
    }
    if params.is_empty() {
        "/v1/events".into()
    } else {
        format!("/v1/events?{}", params.join("&"))
    }
}

/// One item from [`LiveStream::next`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamItem {
    /// A frame that passed the stream contract. After a reconnect the next
    /// frames are a fresh `Hello` and (for an attach) a fresh snapshot.
    Frame(EventFrame),
    /// The connection was lost; the next call waits `delay` and reconnects.
    /// `cause` is never a session exit.
    Reconnecting {
        attempt: u32,
        delay: Duration,
        cause: ClientError,
    },
    /// The daemon refused one message on an otherwise healthy stream (for
    /// example input or a resize from an observer) with a JSON text frame
    /// `{"error", "code"}`. Not fatal: the stream stays open.
    Notice {
        code: Option<String>,
        message: String,
    },
}

#[derive(Debug, Clone)]
enum Outgoing {
    Input { seq: u64, bytes: Vec<u8> },
    Paste(String),
    Resize { rows: u16, cols: u16 },
    View(ViewCommand),
}

struct QueuedOutgoing {
    message: Outgoing,
    enqueued_at_ms: Option<u64>,
    queued_bytes: usize,
}

#[derive(Default)]
struct OutgoingQueue {
    entries: VecDeque<QueuedOutgoing>,
    queued_bytes: usize,
}

/// A cloneable handle for sending typed input, paste and resizes on an attach.
/// Messages queue and are written by the stream's next `next()` call, before it
/// reads further frames; only typed input queued while reconnecting is replayed.
#[derive(Clone)]
pub struct StreamSender {
    tx: mpsc::UnboundedSender<()>,
    wake_pending: Arc<AtomicBool>,
    queue: Arc<Mutex<OutgoingQueue>>,
    latest_resize: Arc<Mutex<Option<(u16, u16)>>>,
    input_ttl_ms: Arc<AtomicU64>,
    next_input_seq: Arc<AtomicU64>,
    /// The connected daemon's `limits.paste_bytes`; `u64::MAX` when absent.
    paste_limit: Arc<AtomicU64>,
    attach: bool,
    views: bool,
    /// An observer attach: nothing it sends may reach the PTY.
    read_only: bool,
}

impl StreamSender {
    fn push(&self, msg: Outgoing) -> Result<(), ClientError> {
        if self.read_only {
            return Err(ClientError::ReadOnly);
        }
        if !self.attach {
            return Err(ClientError::Unsupported(
                "input and resize on the event feed",
            ));
        }
        self.enqueue(msg)
    }

    fn push_at(&self, msg: Outgoing, enqueued_at_ms: u64) -> Result<(), ClientError> {
        if self.read_only {
            return Err(ClientError::ReadOnly);
        }
        if !self.attach {
            return Err(ClientError::Unsupported(
                "input and resize on the event feed",
            ));
        }
        self.enqueue_at(msg, Some(enqueued_at_ms))
    }

    fn enqueue(&self, msg: Outgoing) -> Result<(), ClientError> {
        self.enqueue_at(msg, None)
    }

    fn enqueue_at(&self, mut msg: Outgoing, input_time: Option<u64>) -> Result<(), ClientError> {
        let (enqueued_at, queued_bytes) = match &msg {
            Outgoing::Input { bytes, .. } => (
                Some(input_time.unwrap_or_else(input_clock_ms)),
                bytes.len().max(1),
            ),
            Outgoing::Paste(text) => (None, text.len().max(1)),
            Outgoing::Resize { rows, cols } => (None, resize_text(*rows, *cols).len()),
            Outgoing::View(command) => (None, view_command_text(command).len().max(1)),
        };
        {
            let mut queue = self.queue.lock().expect("outgoing queue lock poisoned");
            if queue.queued_bytes.saturating_add(queued_bytes) > MAX_QUEUED_OUTGOING_BYTES {
                return Err(ClientError::Unsupported("outgoing queue limit exceeded"));
            }
            // The sequence number is taken under the queue lock, after the
            // capacity check: queue order IS sequence order however many
            // threads type (a later number can never be queued first, which
            // the daemon would read as the earlier input being a duplicate),
            // and a refused enqueue never burns a number.
            if let Outgoing::Input { seq, .. } = &mut msg {
                *seq = self
                    .next_input_seq
                    .fetch_add(1, Ordering::Relaxed)
                    .saturating_add(1);
            }
            queue.queued_bytes += queued_bytes;
            queue.entries.push_back(QueuedOutgoing {
                message: msg,
                enqueued_at_ms: enqueued_at,
                queued_bytes,
            });
        }
        if self
            .wake_pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            && self.tx.unbounded_send(()).is_err()
        {
            self.wake_pending.store(false, Ordering::Release);
            return Err(ClientError::Closed);
        }
        Ok(())
    }

    /// Queue a view subscribe or unsubscribe (view streams only). Written by
    /// the stream's next `next()` call; a subscribe for a topic already held
    /// makes the daemon resend its snapshot.
    pub fn view_command(&self, command: ViewCommand) -> Result<(), ClientError> {
        if !self.views {
            return Err(ClientError::Unsupported(
                "view commands outside the view stream",
            ));
        }
        self.enqueue(Outgoing::View(command))
    }

    /// Queue sequenced typed bytes for the PTY.
    pub fn send_input(&self, bytes: impl Into<Vec<u8>>) -> Result<(), ClientError> {
        // `seq` is assigned at enqueue, under the queue lock.
        self.push(Outgoing::Input {
            seq: 0,
            bytes: bytes.into(),
        })
    }

    /// Queue typed input with its original enqueue time, preserving freshness
    /// when a GUI parked it while the initial attach was starting. `enqueued_at_ms`
    /// is on [`crate::platform::input_clock_ms`].
    pub fn send_input_at(
        &self,
        bytes: impl Into<Vec<u8>>,
        enqueued_at_ms: u64,
    ) -> Result<(), ClientError> {
        self.push_at(
            Outgoing::Input {
                seq: 0,
                bytes: bytes.into(),
            },
            enqueued_at_ms,
        )
    }

    /// Queue one paste frame. Paste is transient and is never replayed after a reconnect.
    /// A paste over the daemon's advertised limit is refused here, unsent.
    pub fn send_paste(&self, text: impl Into<String>) -> Result<(), ClientError> {
        let text = text.into();
        let limit = self.paste_limit.load(Ordering::Relaxed);
        if self.attach && !self.read_only && limit != u64::MAX && text.len() as u64 > limit {
            return Err(ClientError::Oversized(format!(
                "paste of {} bytes exceeds the daemon's {limit} byte limit",
                text.len()
            )));
        }
        self.push(Outgoing::Paste(text))
    }

    /// Queue a resize. If the connection is lost before the daemon is known to
    /// have received it, the latest size is sent once after the reconnect.
    pub fn resize(&self, rows: u16, cols: u16) -> Result<(), ClientError> {
        // Held across the push: a reconnect that discards the queued message
        // then always sees the size it carried.
        let mut latest = self
            .latest_resize
            .lock()
            .expect("latest resize lock poisoned");
        self.push(Outgoing::Resize { rows, cols })?;
        *latest = Some((rows, cols));
        Ok(())
    }

    /// Set how long queued terminal input remains eligible for replay after
    /// a reconnect. The default is three seconds.
    pub fn set_input_ttl(&self, ttl: Duration) {
        let millis = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
        self.input_ttl_ms.store(millis, Ordering::Relaxed);
    }
}

/// A live attach or event subscription. See the module docs.
pub struct LiveStream {
    transport: Arc<dyn Transport>,
    target: StreamTarget,
    policy: ReconnectPolicy,
    state: StreamState,
    conn: Option<Box<dyn WsConnection>>,
    pending: VecDeque<StreamItem>,
    sender: StreamSender,
    outgoing: mpsc::UnboundedReceiver<()>,
    wake_pending: Arc<AtomicBool>,
    outgoing_queue: Arc<Mutex<OutgoingQueue>>,
    latest_resize: Arc<Mutex<Option<(u16, u16)>>>,
    server_size: ServerSize,
    input_ttl_ms: Arc<AtomicU64>,
    unacked_input: VecDeque<QueuedInput>,
    input_ack_enabled: bool,
    /// Consecutive failed connections. A greeting alone never resets it: a
    /// peer that greets then drops is a storm, not a recovery.
    counter: AttemptCounter,
    reconnect_deadline_ms: Option<u64>,
    /// The greeting of a connection whose topic subscribe is not yet written
    /// (view streams). Delivered, in that order, only once the subscribe has
    /// been sent, so a caller that sees the `Hello` knows the subscribe is out;
    /// kept as state so a cancelled `next()` loses neither.
    greeting_due: Option<Hello>,
    ended: bool,
    discarded: u64,
}

/// What this client knows about the PTY size the daemon took from it. A resize
/// has no acknowledgement of its own and a write to a dying socket succeeds, so
/// a written resize counts as received only once the acknowledgement of later
/// input proves it. A snapshot at the same size proves nothing: the daemon may
/// have taken it before it read the resize.
struct ServerSize {
    /// `None` while a written resize is unproven: it may or may not have
    /// reached the daemon.
    known: Option<(u16, u16)>,
    /// The unproven resize written on the current connection.
    sent: Option<SentResize>,
}

struct SentResize {
    size: (u16, u16),
    /// The first sequenced input written after it. The daemon reads messages in
    /// order, so that input's acknowledgement proves the resize arrived.
    followed_by: Option<u64>,
}

impl ServerSize {
    fn resize_written(&mut self, size: (u16, u16)) {
        // Repeating the size already known, or already waiting for its proof,
        // leaves the daemon's last size from this client the same.
        if self.known == Some(size) || self.sent.as_ref().is_some_and(|sent| sent.size == size) {
            return;
        }
        self.known = None;
        self.sent = Some(SentResize {
            size,
            followed_by: None,
        });
    }

    fn input_written(&mut self, seq: u64) {
        if let Some(sent) = &mut self.sent {
            sent.followed_by.get_or_insert(seq);
        }
    }

    fn input_acknowledged(&mut self, seq: u64) {
        if let Some(sent) = &self.sent
            && sent.followed_by.is_some_and(|after| after <= seq)
        {
            self.known = Some(sent.size);
            self.sent = None;
        }
    }
}

struct QueuedInput {
    seq: u64,
    bytes: Vec<u8>,
    enqueued_at_ms: u64,
    queued_bytes: usize,
}

enum Event {
    Out(Option<()>),
    In(WsIncoming),
    /// The caller's wake-up time passed while the stream sat idle.
    Deadline,
}

#[cfg(test)]
thread_local! {
    /// Runs once inside this thread's next `restage_outgoing`, after the old
    /// messages are discarded and before the latest size is staged.
    pub(crate) static MID_RESTAGE: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// What `LiveStream::next_until` produced.
pub(crate) enum Waited {
    Item(StreamItem),
    /// The stream has ended (see [`LiveStream::next`]).
    Ended,
    /// The deadline passed while the connection was idle. Nothing was lost:
    /// the deadline is only observed at the idle wait, never in the middle of
    /// a send, a reconnect or a greeting.
    Deadline,
}

impl LiveStream {
    pub(crate) async fn open(
        transport: Arc<dyn Transport>,
        target: StreamTarget,
        policy: ReconnectPolicy,
    ) -> Result<Self, ClientError> {
        let (tx, outgoing) = mpsc::unbounded();
        let outgoing_queue = Arc::new(Mutex::new(OutgoingQueue::default()));
        let latest_resize = Arc::new(Mutex::new(None));
        let wake_pending = Arc::new(AtomicBool::new(false));
        let input_ttl_ms = Arc::new(AtomicU64::new(
            u64::try_from(DEFAULT_INPUT_TTL.as_millis()).unwrap_or(u64::MAX),
        ));
        let next_input_seq = Arc::new(AtomicU64::new(0));
        let mut stream = Self {
            state: target.state(),
            sender: StreamSender {
                tx,
                wake_pending: wake_pending.clone(),
                queue: outgoing_queue.clone(),
                latest_resize: latest_resize.clone(),
                input_ttl_ms: input_ttl_ms.clone(),
                next_input_seq,
                paste_limit: Arc::new(AtomicU64::new(0)),
                attach: matches!(target, StreamTarget::Attach { .. }),
                views: matches!(target, StreamTarget::Views { .. }),
                read_only: matches!(
                    target,
                    StreamTarget::Attach {
                        kind: AttachKind::Observer,
                        ..
                    }
                ),
            },
            transport,
            target,
            policy,
            conn: None,
            pending: VecDeque::new(),
            outgoing,
            wake_pending,
            outgoing_queue,
            latest_resize,
            server_size: ServerSize {
                known: None,
                sent: None,
            },
            input_ttl_ms,
            unacked_input: VecDeque::new(),
            input_ack_enabled: false,
            counter: AttemptCounter::default(),
            reconnect_deadline_ms: None,
            greeting_due: None,
            ended: false,
            discarded: 0,
        };
        let hello = stream.connect(true).await?;
        // The first attach carries its size in the request the daemon just
        // answered.
        stream.server_size.known = stream.wanted_size();
        stream.apply_hello(&hello);
        stream.counter.greeted(monotonic_ms());
        stream.resubscribe().await?;
        stream
            .pending
            .push_back(StreamItem::Frame(EventFrame::Hello(hello)));
        Ok(stream)
    }

    /// A handle for input and resizes (attach streams only).
    pub fn sender(&self) -> StreamSender {
        self.sender.clone()
    }

    /// The current connection's greeting.
    pub fn hello(&self) -> Option<&Hello> {
        self.state.hello()
    }

    /// The caps the current connection's daemon advertised. An absent field was
    /// not advertised; it does not mean unlimited.
    pub fn limits(&self) -> Option<&HelloLimits> {
        self.hello().map(|hello| &*hello.limits)
    }

    /// Adopt what a new connection's daemon supports and allows.
    fn apply_hello(&mut self, hello: &Hello) {
        self.input_ack_enabled = hello.supports(thegn_proto::features::FEATURE_INPUT_ACK_V1);
        self.sender
            .paste_limit
            .store(hello.limits.paste_bytes.unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// Whether the current connection's daemon advertised `feature`. Check
    /// again after every `Hello`: a reconnect may land on another daemon.
    pub fn supports(&self, feature: &str) -> bool {
        self.state.supports(feature)
    }

    pub fn phase(&self) -> StreamPhase {
        self.state.phase()
    }

    /// The attach's client id (`None` for the event feed).
    pub fn client_id(&self) -> Option<&str> {
        match &self.target {
            StreamTarget::Attach { client_id, .. } => Some(client_id),
            StreamTarget::Events { .. } | StreamTarget::Views { .. } => None,
        }
    }

    /// Subscribe to every topic a view stream holds. Run after each
    /// connection's greeting, so a reconnect lands on fresh snapshots.
    async fn resubscribe(&mut self) -> Result<(), ClientError> {
        let StreamTarget::Views { topics } = &self.target else {
            return Ok(());
        };
        if topics.is_empty() {
            return Ok(());
        }
        let text = view_command_text(&ViewCommand::Subscribe {
            topics: topics.clone(),
        });
        match self.conn.as_mut() {
            Some(conn) => conn.send(WsOutgoing::Text(text)).await,
            None => Ok(()),
        }
    }

    /// The sequence of the last applied pane frame.
    pub fn last_seq(&self) -> Option<u64> {
        self.state.last_seq()
    }

    /// How many stale or post-lag deltas were dropped.
    pub fn discarded(&self) -> u64 {
        self.discarded
    }

    /// Open a WebSocket and read through its greeting.
    async fn connect(&mut self, history: bool) -> Result<Hello, ClientError> {
        let mut conn = self.transport.websocket(self.target.path(history)).await?;
        // Ping/pong never surfaces, so the first message is the greeting.
        let hello = match conn.recv().await {
            WsIncoming::Binary(bytes) => match self.state.on_message(&bytes)? {
                Admitted::Deliver(EventFrame::Hello(hello)) => hello,
                // The state machine only admits Hello first.
                other => {
                    return Err(ClientError::InvalidResponse(format!(
                        "greeting admitted as {other:?}"
                    )));
                }
            },
            WsIncoming::Text(text) => return Err(ClientError::Refused(refusal(&text))),
            WsIncoming::Oversized(m) => return Err(ClientError::Oversized(m)),
            WsIncoming::Closed { reason, .. } => {
                return Err(ClientError::Transport(format!(
                    "closed before the daemon's greeting: {reason}"
                )));
            }
        };
        self.conn = Some(conn);
        Ok(hello)
    }

    /// The next frame or reconnect notice. `Ok(None)` once the stream has
    /// ended: the session exited and the daemon closed, or the stream was
    /// failed earlier. Errors are fatal and typed; see [`ClientError`].
    pub async fn next(&mut self) -> Result<Option<StreamItem>, ClientError> {
        match self.next_until(None).await? {
            Waited::Item(item) => Ok(Some(item)),
            Waited::Ended | Waited::Deadline => Ok(None),
        }
    }

    /// [`Self::next`] that also returns a deadline result once
    /// `deadline_ms` (on [`monotonic_ms`]) passes while the connected stream is
    /// idle. This is how a view stream paces its own retries without a timer
    /// task and without cancelling a half-done send: only the idle wait is
    /// raced against the clock.
    pub(crate) async fn next_until(
        &mut self,
        deadline_ms: Option<u64>,
    ) -> Result<Waited, ClientError> {
        loop {
            if self.greeting_due.is_some() && self.conn.is_some() {
                if let Err(e) = self.resubscribe().await {
                    return self.fail(e);
                }
                if let Some(hello) = self.greeting_due.take() {
                    return Ok(Waited::Item(StreamItem::Frame(EventFrame::Hello(hello))));
                }
            }
            if let Some(item) = self.pending.pop_front() {
                return Ok(Waited::Item(item));
            }
            if self.ended {
                return Ok(Waited::Ended);
            }
            if self.conn.is_none() {
                if let Some(retry_at_ms) = self.reconnect_deadline_ms {
                    let remaining_ms = retry_at_ms.saturating_sub(monotonic_ms());
                    if remaining_ms > 0 {
                        self.transport
                            .sleep(Duration::from_millis(remaining_ms))
                            .await;
                    }
                    self.reconnect_deadline_ms = None;
                }
                self.state.reconnect();
                self.apply_latest_resize();
                match self.connect(false).await {
                    Ok(hello) => {
                        self.counter.greeted(monotonic_ms());
                        self.apply_hello(&hello);
                        let dropped = self.drop_stale_input();
                        let unacked_dropped = self.restore_unacked_input();
                        if dropped + unacked_dropped > 0 {
                            self.pending
                                .push_back(input_dropped_notice(dropped + unacked_dropped));
                        }
                        self.restage_outgoing();
                        // The subscribe and the greeting's delivery are the top
                        // of the loop's job, driven by state: a caller that
                        // cancels this future after the greeting loses neither.
                        self.greeting_due = Some(hello);
                        continue;
                    }
                    Err(e) => return self.fail(e),
                }
            }
            let event = {
                if self.peek_outgoing().is_some() {
                    Event::Out(Some(()))
                } else {
                    let unacked_expiry = self.next_unacked_expiry_in_ms();
                    let Some(conn) = self.conn.as_mut() else {
                        continue;
                    };
                    let deadline_in = deadline_ms.map(|at| at.saturating_sub(monotonic_ms()));
                    let wait_in = match (deadline_in, unacked_expiry) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (Some(a), None) | (None, Some(a)) => Some(a),
                        (None, None) => None,
                    };
                    let timer: BoxFuture<'_, ()> = match wait_in {
                        Some(wait) => self.transport.sleep(Duration::from_millis(wait)),
                        None => Box::pin(std::future::pending()),
                    };
                    // Outgoing first, so queued input is never starved by a
                    // daemon that always has output ready.
                    match select(select(self.outgoing.next(), conn.recv()), timer).await {
                        Either::Left((Either::Left((out, _)), _)) => Event::Out(out),
                        Either::Left((Either::Right((incoming, _)), _)) => Event::In(incoming),
                        Either::Right(((), _)) => Event::Deadline,
                    }
                }
            };
            match event {
                Event::Out(Some(())) => {
                    self.wake_pending.store(false, Ordering::Release);
                    // Input older than its TTL on the suspend-inclusive input
                    // clock is never typed into the program, reconnect or not.
                    let dropped = self.drop_stale_prefix();
                    if dropped > 0 {
                        return Ok(Waited::Item(input_dropped_notice(dropped)));
                    }
                    let Some(out) = self.peek_outgoing() else {
                        continue;
                    };
                    let msg = self.encode(&out);
                    // Before the write: a failed or cancelled one may still
                    // have reached the daemon.
                    if let Outgoing::Resize { rows, cols } = &out {
                        self.server_size.resize_written((*rows, *cols));
                    }
                    if let Some(conn) = self.conn.as_mut()
                        && let Err(e) = conn.send(msg).await
                    {
                        return self.fail(e);
                    }
                    self.apply_outgoing(&out);
                    let keep_input_bytes =
                        self.input_ack_enabled && matches!(&out, Outgoing::Input { .. });
                    let queued = self.pop_outgoing(keep_input_bytes);
                    if let (Some(queued), Outgoing::Input { seq, bytes }) = (queued, out)
                        && self.input_ack_enabled
                    {
                        self.server_size.input_written(seq);
                        self.unacked_input.push_back(QueuedInput {
                            seq,
                            bytes,
                            enqueued_at_ms: queued.enqueued_at_ms.unwrap_or_else(input_clock_ms),
                            queued_bytes: queued.queued_bytes,
                        });
                    }
                }
                // Unreachable while `self.sender` holds a sender; nothing to do.
                Event::Out(None) => {}
                // A transport whose sleep returns early must not end the wait:
                // only a deadline actually reached is reported.
                Event::Deadline => {
                    let dropped = self.drop_expired_unacked();
                    if dropped > 0 {
                        return Ok(Waited::Item(input_unacknowledged_notice(dropped)));
                    }
                    if deadline_ms.is_some_and(|at| monotonic_ms() >= at) {
                        return Ok(Waited::Deadline);
                    }
                }
                Event::In(WsIncoming::Binary(bytes)) => match self.state.on_message(&bytes) {
                    Ok(Admitted::Deliver(frame)) => {
                        if let EventFrame::InputAck { seq } = &frame {
                            self.server_size.input_acknowledged(*seq);
                            self.acknowledge_input(*seq);
                            continue;
                        }
                        self.counter.frame(&frame);
                        return Ok(Waited::Item(StreamItem::Frame(frame)));
                    }
                    Ok(Admitted::Discard(_)) => self.discarded += 1,
                    Err(e) => return self.fail(e.into()),
                },
                // After the greeting a text frame is the daemon refusing one
                // message (an observer's input, say); the stream carries on.
                Event::In(WsIncoming::Text(text)) => {
                    return Ok(Waited::Item(StreamItem::Notice {
                        code: notice_code(&text),
                        message: refusal(&text),
                    }));
                }
                Event::In(WsIncoming::Oversized(m)) => return self.fail(ClientError::Oversized(m)),
                Event::In(WsIncoming::Closed { reason, .. }) => {
                    match self.state.on_transport_closed(reason) {
                        None => {
                            self.conn = None;
                            self.ended = true;
                            return Ok(Waited::Ended);
                        }
                        Some(e) => return self.fail(e.into()),
                    }
                }
            }
        }
    }

    fn peek_outgoing(&self) -> Option<Outgoing> {
        self.outgoing_queue
            .lock()
            .expect("outgoing queue lock poisoned")
            .entries
            .front()
            .map(|queued| queued.message.clone())
    }

    fn pop_outgoing(&self, retain_bytes: bool) -> Option<QueuedOutgoing> {
        let mut queue = self
            .outgoing_queue
            .lock()
            .expect("outgoing queue lock poisoned");
        let queued = queue.entries.pop_front();
        if let Some(entry) = &queued
            && !retain_bytes
        {
            queue.queued_bytes = queue.queued_bytes.saturating_sub(entry.queued_bytes);
        }
        queued
    }

    /// Drop the stale input at the front of the queue. Enqueue times only grow
    /// along the queue, so staleness is a prefix; it stops at the first entry
    /// that is fresh or is not input (a resize is still sent).
    fn drop_stale_prefix(&self) -> usize {
        let ttl_ms = self.input_ttl_ms.load(Ordering::Relaxed);
        let now = input_clock_ms();
        let mut queue = self
            .outgoing_queue
            .lock()
            .expect("outgoing queue lock poisoned");
        let mut dropped = 0;
        while let Some(front) = queue.entries.front() {
            let stale = front
                .enqueued_at_ms
                .is_some_and(|at| now.saturating_sub(at) > ttl_ms);
            if !stale {
                break;
            }
            if let Some(entry) = queue.entries.pop_front() {
                queue.queued_bytes = queue.queued_bytes.saturating_sub(entry.queued_bytes);
                dropped += 1;
            }
        }
        dropped
    }

    fn drop_stale_input(&self) -> usize {
        let ttl_ms = self.input_ttl_ms.load(Ordering::Relaxed);
        let now = input_clock_ms();
        let mut queue = self
            .outgoing_queue
            .lock()
            .expect("outgoing queue lock poisoned");
        let mut dropped = 0;
        let mut retained = VecDeque::with_capacity(queue.entries.len());
        while let Some(queued) = queue.entries.pop_front() {
            let stale = queued
                .enqueued_at_ms
                .is_some_and(|at| now.saturating_sub(at) > ttl_ms);
            if stale {
                queue.queued_bytes = queue.queued_bytes.saturating_sub(queued.queued_bytes);
                dropped += 1;
            } else {
                retained.push_back(queued);
            }
        }
        queue.entries = retained;
        dropped
    }

    fn next_unacked_expiry_in_ms(&self) -> Option<u64> {
        let ttl = self.input_ttl_ms.load(Ordering::Relaxed);
        self.unacked_input
            .front()
            .map(|input| {
                input
                    .enqueued_at_ms
                    .saturating_add(ttl)
                    .saturating_add(1)
                    .saturating_sub(input_clock_ms())
            })
    }

    fn apply_latest_resize(&mut self) {
        let Some((rows, cols)) = *self
            .latest_resize
            .lock()
            .expect("latest resize lock poisoned")
        else {
            return;
        };
        if let StreamTarget::Attach {
            rows: current_rows,
            cols: current_cols,
            ..
        } = &mut self.target
        {
            *current_rows = rows;
            *current_cols = cols;
        }
    }

    /// This client's size (attach streams only).
    fn wanted_size(&self) -> Option<(u16, u16)> {
        match &self.target {
            StreamTarget::Attach { rows, cols, .. } => Some((*rows, *cols)),
            StreamTarget::Events { .. } | StreamTarget::Views { .. } => None,
        }
    }

    /// After a reconnect's greeting: discard what is never replayed, and put one
    /// resize ahead of the replayed input if the daemon is not known to have this
    /// client's latest size. The attach itself asked to keep the shared PTY's
    /// size (`resize=keep`).
    fn restage_outgoing(&mut self) {
        // Whatever the old connection carried can no longer be proven.
        self.server_size.sent = None;
        // Held to the end, and taken before the queue as `StreamSender::resize`
        // does: a concurrent resize is either discarded and restaged here, or
        // queued after this, never both.
        let latest = self
            .latest_resize
            .lock()
            .expect("latest resize lock poisoned");
        let mut queue = self
            .outgoing_queue
            .lock()
            .expect("outgoing queue lock poisoned");
        let mut kept = VecDeque::with_capacity(queue.entries.len() + 1);
        while let Some(entry) = queue.entries.pop_front() {
            if matches!(&entry.message, Outgoing::Input { .. }) {
                kept.push_back(entry);
            } else {
                queue.queued_bytes = queue.queued_bytes.saturating_sub(entry.queued_bytes);
            }
        }
        #[cfg(test)]
        if let Some(hook) = MID_RESTAGE.take() {
            hook();
        }
        if let Some((rows, cols)) = (*latest).or_else(|| self.wanted_size())
            && self.server_size.known != Some((rows, cols))
        {
            let queued_bytes = resize_text(rows, cols).len();
            queue.queued_bytes += queued_bytes;
            kept.push_front(QueuedOutgoing {
                message: Outgoing::Resize { rows, cols },
                enqueued_at_ms: None,
                queued_bytes,
            });
        }
        queue.entries = kept;
    }

    fn drop_expired_unacked(&mut self) -> usize {
        let ttl = self.input_ttl_ms.load(Ordering::Relaxed);
        let now = input_clock_ms();
        let mut dropped = 0;
        while self
            .unacked_input
            .front()
            .is_some_and(|input| now.saturating_sub(input.enqueued_at_ms) > ttl)
        {
            if let Some(input) = self.unacked_input.pop_front() {
                let mut queue = self
                    .outgoing_queue
                    .lock()
                    .expect("outgoing queue lock poisoned");
                queue.queued_bytes = queue.queued_bytes.saturating_sub(input.queued_bytes);
            }
            dropped += 1;
        }
        dropped
    }

    fn restore_unacked_input(&mut self) -> usize {
        if !self.input_ack_enabled {
            let dropped = self.unacked_input.len();
            let bytes = self
                .unacked_input
                .iter()
                .map(|input| input.queued_bytes)
                .sum();
            self.unacked_input.clear();
            let mut queue = self
                .outgoing_queue
                .lock()
                .expect("outgoing queue lock poisoned");
            queue.queued_bytes = queue.queued_bytes.saturating_sub(bytes);
            return dropped;
        }
        let dropped = self.drop_expired_unacked();
        if self.unacked_input.is_empty() {
            return dropped;
        }
        let mut queue = self
            .outgoing_queue
            .lock()
            .expect("outgoing queue lock poisoned");
        while let Some(input) = self.unacked_input.pop_back() {
            let queued_bytes = input.queued_bytes;
            queue.entries.push_front(QueuedOutgoing {
                message: Outgoing::Input {
                    seq: input.seq,
                    bytes: input.bytes,
                },
                enqueued_at_ms: Some(input.enqueued_at_ms),
                queued_bytes,
            });
        }
        dropped
    }

    fn acknowledge_input(&mut self, seq: u64) {
        while self
            .unacked_input
            .front()
            .is_some_and(|input| input.seq <= seq)
        {
            if let Some(input) = self.unacked_input.pop_front() {
                let mut queue = self
                    .outgoing_queue
                    .lock()
                    .expect("outgoing queue lock poisoned");
                queue.queued_bytes = queue.queued_bytes.saturating_sub(input.queued_bytes);
            }
        }
    }

    fn encode(&self, out: &Outgoing) -> WsOutgoing {
        match out {
            // Legacy attach peers expect raw PTY bytes. Only send the
            // sequenced text envelope when Hello advertised input acks.
            Outgoing::Input { bytes, .. } if !self.input_ack_enabled => {
                WsOutgoing::Binary(bytes.clone())
            }
            Outgoing::Input { seq, bytes } => WsOutgoing::Text(
                serde_json::json!({
                    "type": "input",
                    "b64": base64::engine::general_purpose::STANDARD.encode(bytes),
                    "seq": seq,
                })
                .to_string(),
            ),
            Outgoing::Resize { rows, cols } => WsOutgoing::Text(resize_text(*rows, *cols)),
            Outgoing::Paste(text) => {
                WsOutgoing::Text(serde_json::json!({ "type": "paste", "text": text }).to_string())
            }
            Outgoing::View(command) => WsOutgoing::Text(view_command_text(command)),
        }
    }

    fn apply_outgoing(&mut self, out: &Outgoing) {
        match out {
            Outgoing::Input { .. } => {}
            Outgoing::Resize { rows, cols } => {
                if let StreamTarget::Attach {
                    rows: current_rows,
                    cols: current_cols,
                    ..
                } = &mut self.target
                {
                    *current_rows = *rows;
                    *current_cols = *cols;
                }
            }
            Outgoing::Paste(_) => {}
            Outgoing::View(command) => {
                if let StreamTarget::Views { topics } = &mut self.target {
                    match command {
                        ViewCommand::Subscribe { topics: added } => {
                            for topic in added {
                                if !topics.contains(topic) {
                                    topics.push(topic.clone());
                                }
                            }
                        }
                        ViewCommand::Unsubscribe { topics: removed } => {
                            topics.retain(|held| !removed.contains(held));
                        }
                        // A refresh holds nothing new: it is sent once, and a
                        // reconnect's snapshots are fresh anyway.
                        ViewCommand::Refresh { .. } => {}
                    }
                }
            }
        }
    }

    /// Drop the connection and either schedule a reconnect or end the stream.
    fn fail(&mut self, err: ClientError) -> Result<Waited, ClientError> {
        self.conn = None;
        // A greeting from the connection that just failed is not delivered.
        self.greeting_due = None;
        if err.reconnects() {
            let attempt = self.counter.failed(monotonic_ms());
            if let Some(delay) = self.policy.delay_jittered(attempt, jitter_unit()) {
                let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
                self.reconnect_deadline_ms = Some(monotonic_ms().saturating_add(delay_ms));
                return Ok(Waited::Item(StreamItem::Reconnecting {
                    attempt,
                    delay,
                    cause: err,
                }));
            }
        }
        self.ended = true;
        Err(err)
    }

    /// Close the connection. The daemon detaches this client's subscription
    /// when its socket closes; the session keeps running.
    pub async fn detach(mut self) -> Result<(), ClientError> {
        self.ended = true;
        match self.conn.take() {
            Some(mut conn) => match conn.send(WsOutgoing::Close).await {
                Ok(()) => Ok(()),
                // Already gone: the daemon detached when the socket dropped.
                Err(ClientError::Transport(_)) => Ok(()),
                Err(e) => Err(e),
            },
            None => Ok(()),
        }
    }
}

fn input_dropped_notice(dropped: usize) -> StreamItem {
    StreamItem::Notice {
        code: Some("input_dropped".into()),
        message: format!("dropped {dropped} stale queued input message(s)"),
    }
}

fn input_unacknowledged_notice(dropped: usize) -> StreamItem {
    StreamItem::Notice {
        code: Some("input_unacknowledged".into()),
        message: format!(
            "{dropped} input message(s) were not acknowledged before their TTL expired"
        ),
    }
}

fn resize_text(rows: u16, cols: u16) -> String {
    serde_json::json!({ "type": "resize", "rows": rows, "cols": cols }).to_string()
}

fn view_command_text(command: &ViewCommand) -> String {
    serde_json::to_string(command).expect("view command serializes")
}

/// The machine-readable `code` of a refusal text frame, if it carries one.
fn notice_code(text: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v.get("code")?.as_str().map(str::to_owned))
}

/// The daemon's pre-greeting refusal is a JSON `{"error": …}` text message.
fn refusal(text: &str) -> String {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v.get("error")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| text.to_owned())
}
