//! The one stream type a frontend consumes, whichever transport feeds it.
//!
//! An attach, the event feed and the view stream all arrive as
//! [`EventFrame`]s behind a [`ControlStream`]. What differs is where the frames
//! come from ([`Source`]) and where commands go ([`Sink`]); everything between
//! is shared, so the two transports cannot disagree about the frame contract:
//!
//! - every frame goes through [`thegn_proto::attach_stream::StreamState`], the
//!   same state machine `thegn-client` and the browser run: `Hello` first,
//!   snapshot then deltas, a stale delta discarded, a gap fatal, `Lagged`
//!   followed by a resnapshot;
//! - the consumer is woken ([`Waker`]) only when a frame was actually queued
//!   for it, and at most once until it drains (see [`WakeGate`] for why that
//!   cannot lose a wake). There is no timer and no polling task: a stream costs
//!   a task that sleeps on its source, and an idle service has no stream at all.
//!
//! Delivery is bounded. A consumer that falls behind blocks the pump, the
//! source's own bounded queue fills, and the service drops deltas and sends a
//! fresh snapshot, exactly as it does for a remote subscriber.
//!
//! Commands going the other way never block the loop and never vanish: see
//! [`CommandQueue`] for what each kind does when the pump is behind.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use thegn_core::control_wire::{EventFrame, FeedFilter};
use thegn_core::view::ViewCommand;
use thegn_proto::attach_stream::{Admitted, StreamError, StreamPhase, StreamState};
use thegn_svc::control::client::{AttachControl, ControlClient, StreamEnd};
use thegn_svc::control::{ControlApi, ViewControl};
use thegn_ui_core::Waker;
use tokio::sync::{Notify, broadcast, mpsc, oneshot};

/// Frames buffered between the pump and a consumer.
pub(crate) const STREAM_QUEUE: usize = 256;
/// Terminal input a consumer may have queued behind the pump before
/// [`Refused::Full`]. Large on purpose: a paste is megabytes, and refusing
/// part of one is a worse outcome than holding it. One command is never refused
/// for its size alone (see [`CommandQueue::offer`]), so this bounds the queue,
/// not what a caller may send.
pub(crate) const INPUT_HIGH_WATER: usize = 4 * 1024 * 1024;
/// View commands queued behind the pump before [`Refused::Full`]. They are a
/// few hundred bytes each and a frontend issues one per topic change, so
/// reaching this means the pump is stuck, not busy.
pub(crate) const VIEW_COMMAND_CAP: usize = 1024;
/// The largest piece of queued input handed to the sink at once. Input is
/// coalesced up to [`INPUT_HIGH_WATER`], but a socket frame and a PTY write are
/// not.
const INPUT_CHUNK: usize = 32 * 1024;
/// How long the pump waits for a socket's end reason once its frames stop.
const END_REASON_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Why a stream ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StreamEnded {
    /// Finished: the session exited, the consumer closed it, or the service
    /// dropped its end. Not an error.
    Clean,
    /// The transport dropped. A fresh connection and a resnapshot can recover.
    TransportLost(String),
    /// A delta skipped ahead; reconnect for a resnapshot.
    SequenceGap { expected: u64, got: u64 },
    /// The peer broke the stream contract, or closed the stream with a policy
    /// code. Reconnecting at once will not help; see also
    /// [`StreamEnded::access_revoked`].
    Protocol(String),
}

impl StreamEnded {
    /// Whether opening the stream again can help.
    pub(crate) fn reconnects(&self) -> bool {
        matches!(self, Self::TransportLost(_) | Self::SequenceGap { .. })
    }

    /// Whether the service ended the stream because the credential was revoked,
    /// expired or un-approved. The service sends a policy (1008) close with one
    /// of two fixed reasons; other policy closes (a connection cap, say) are not
    /// this. The client's whole description must match, because the reason in
    /// it is peer text that could itself quote a close code.
    pub(crate) fn access_revoked(&self) -> bool {
        const REVOKED: [&str; 2] = [
            "daemon closed the stream (close code 1008): pairing revoked or expired",
            "daemon closed the stream (close code 1008): credential revoked",
        ];
        matches!(self, Self::Protocol(why) if REVOKED.contains(&why.as_str()))
    }
}

impl From<StreamError> for StreamEnded {
    fn from(error: StreamError) -> Self {
        match error {
            StreamError::SequenceGap { expected, got } => Self::SequenceGap { expected, got },
            StreamError::TransportClosed { reason } => Self::TransportLost(reason),
            other => Self::Protocol(other.to_string()),
        }
    }
}

impl From<StreamEnd> for StreamEnded {
    fn from(end: StreamEnd) -> Self {
        match end {
            StreamEnd::CleanClose | StreamEnd::ConsumerGone => Self::Clean,
            StreamEnd::TransportLost(reason) => Self::TransportLost(reason),
            StreamEnd::LivenessTimeout => Self::TransportLost("liveness timeout".into()),
            // A view revision gap resyncs the same way: reconnect, resnapshot.
            StreamEnd::SequenceGap { expected, got } | StreamEnd::RevisionGap { expected, got } => {
                Self::SequenceGap { expected, got }
            }
            StreamEnd::Protocol(reason) => Self::Protocol(reason),
            StreamEnd::IdentityMismatch { expected, got } => {
                Self::Protocol(format!("frame for {got:?} on a stream for {expected:?}"))
            }
        }
    }
}

/// What a consumer finds when it looks at a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Next {
    Frame(EventFrame),
    /// Nothing queued right now; the waker fires when something is.
    Empty,
    /// The stream is over. Repeats on every later call.
    Ended(StreamEnded),
}

/// Whether delivering `frame` should wake the consumer. A frame that changes
/// nothing a frontend draws is still delivered (the consumer sees it on its
/// next drain) but never costs a wake: a greeting is read at open, and a lease
/// frame is bookkeeping about a detached session.
pub(crate) fn wakes(frame: &EventFrame) -> bool {
    !matches!(frame, EventFrame::Hello(_) | EventFrame::Lease { .. })
}

/// A command a consumer sends back up a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StreamCommand {
    /// Terminal input (interactive attach only).
    Input(Vec<u8>),
    /// A new geometry (interactive attach only).
    Resize { rows: u16, cols: u16 },
    /// Choose view topics (view stream only).
    Views(ViewCommand),
    /// End the stream.
    Close,
}

/// What a stream is for, which decides the commands it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Pane,
    /// A read-only attach: input and resize are refused, as the service
    /// refuses them on an observer connection.
    ObserverPane,
    Events,
    Views,
}

impl Role {
    fn accepts(self, command: &StreamCommand) -> bool {
        matches!(
            (self, command),
            (_, StreamCommand::Close)
                | (
                    Self::Pane,
                    StreamCommand::Input(_) | StreamCommand::Resize { .. }
                )
                | (Self::Views, StreamCommand::Views(_))
        )
    }
}

/// Why a command was not queued. Nothing is ever dropped silently: a command
/// is either taken or one of these says it was not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    /// This stream does not take that command (an observer cannot type).
    Unsupported,
    /// The queue for that kind of command is at its bound (queued input past
    /// [`INPUT_HIGH_WATER`], or [`VIEW_COMMAND_CAP`] view commands), and the
    /// command was **not** taken: the caller still owns it and must offer it
    /// again. The pump pulses the waker when it has made room, so a loop that
    /// retries on every wake (an empty drain included) needs no timer.
    Full,
    /// The stream has ended.
    Closed,
}

/// What a consumer has queued for the pump, by kind. The kinds differ in what
/// is right when the pump is behind, so they are not one FIFO:
///
/// - **input** is a byte accumulator. Consecutive `Input`s coalesce into one
///   run, in order, applied in [`INPUT_CHUNK`] pieces. Bounded by
///   [`INPUT_HIGH_WATER`]; past it the command is refused, not dropped, and the
///   pump wakes the consumer once it has drained (`refused` below).
/// - **resize** is a latest-value slot: only the newest geometry matters, so a
///   drag that issues forty resizes costs one.
/// - **views** are an ordered queue (subscribe then unsubscribe of one topic is
///   not the same as the reverse), bounded by [`VIEW_COMMAND_CAP`].
/// - **close** is a flag.
struct CommandQueue {
    state: Mutex<Pending>,
    /// Wakes the pump when something was queued. `notify_one` keeps a permit,
    /// so a command queued while the pump is busy is seen when it next looks.
    ready: Notify,
    /// Wakes a caller of [`StreamControl::send`] waiting for room.
    space: Notify,
    /// Set by the pump when it ends; later commands are `Closed`.
    closed: AtomicBool,
    input_high_water: usize,
    view_cap: usize,
}

#[derive(Default)]
struct Pending {
    input: Vec<u8>,
    resize: Option<(u16, u16)>,
    views: VecDeque<ViewCommand>,
    close: bool,
    /// A command was refused as `Full` since the last [`CommandQueue::take`].
    refused: bool,
}

/// Everything a [`CommandQueue`] held at one `take`.
#[derive(Default, Debug, PartialEq, Eq)]
struct Batch {
    views: Vec<ViewCommand>,
    resize: Option<(u16, u16)>,
    input: Vec<u8>,
    close: bool,
    /// Something was refused as `Full` while this batch was queued, so the
    /// consumer is waiting to retry.
    refused: bool,
}

impl CommandQueue {
    fn new() -> Self {
        Self::with_limits(INPUT_HIGH_WATER, VIEW_COMMAND_CAP)
    }

    fn with_limits(input_high_water: usize, view_cap: usize) -> Self {
        Self {
            state: Mutex::new(Pending::default()),
            ready: Notify::new(),
            space: Notify::new(),
            closed: AtomicBool::new(false),
            input_high_water,
            view_cap,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Pending> {
        // A panic while holding this lock cannot leave `Pending` half-updated
        // (every update is a push or an assignment), so poisoning carries no
        // information.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue `command`, or say why not. Never blocks.
    ///
    /// A single `Input` is never refused for its size alone: only when bytes
    /// are already waiting and this would push the total past the high-water
    /// mark. Otherwise a paste larger than the mark could never be sent.
    fn offer(&self, command: StreamCommand) -> Result<(), Refused> {
        if self.closed.load(Ordering::Acquire) {
            return Err(Refused::Closed);
        }
        {
            let mut pending = self.lock();
            match command {
                StreamCommand::Input(bytes) => {
                    if !pending.input.is_empty()
                        && pending.input.len() + bytes.len() > self.input_high_water
                    {
                        pending.refused = true;
                        return Err(Refused::Full);
                    }
                    pending.input.extend_from_slice(&bytes);
                }
                StreamCommand::Resize { rows, cols } => pending.resize = Some((rows, cols)),
                StreamCommand::Views(view) => {
                    if pending.views.len() >= self.view_cap {
                        pending.refused = true;
                        return Err(Refused::Full);
                    }
                    pending.views.push_back(view);
                }
                StreamCommand::Close => pending.close = true,
            }
        }
        self.ready.notify_one();
        Ok(())
    }

    /// Take everything queued, leaving it empty, and release callers waiting
    /// for room.
    fn take(&self) -> Batch {
        let batch = {
            let mut pending = self.lock();
            Batch {
                views: pending.views.drain(..).collect(),
                resize: pending.resize.take(),
                input: std::mem::take(&mut pending.input),
                close: std::mem::take(&mut pending.close),
                refused: std::mem::take(&mut pending.refused),
            }
        };
        self.space.notify_waiters();
        batch
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.space.notify_waiters();
    }
}

/// A cheap, cloneable way to send commands up a stream from any thread.
#[derive(Clone)]
pub(crate) struct StreamControl {
    queue: Arc<CommandQueue>,
    role: Role,
}

impl StreamControl {
    /// Queue `command` without waiting. For the event loop, which must not
    /// block. `Err(Refused::Full)` means the command was not taken and is the
    /// caller's to offer again (see [`Refused::Full`]).
    pub(crate) fn try_send(&self, command: StreamCommand) -> Result<(), Refused> {
        if !self.role.accepts(&command) {
            return Err(Refused::Unsupported);
        }
        self.queue.offer(command)
    }

    /// Queue `command`, waiting for room.
    pub(crate) async fn send(&self, command: StreamCommand) -> Result<(), Refused> {
        if !self.role.accepts(&command) {
            return Err(Refused::Unsupported);
        }
        loop {
            // Register for the next `take` BEFORE offering, so a take between
            // a refusal and the wait below cannot be missed.
            let space = self.queue.space.notified();
            tokio::pin!(space);
            space.as_mut().enable();
            match self.queue.offer(command.clone()) {
                Err(Refused::Full) => space.await,
                other => return other,
            }
        }
    }
}

/// The "a wake is outstanding" flag between the pump and the consumer, and the
/// lock that makes coalescing wakes safe.
///
/// The protocol: the flag is `true` from the moment the pump wakes the consumer
/// until the consumer finds the queue empty. The pump wakes only on a
/// `false -> true` transition; the consumer sets `false` only together with
/// observing an empty queue. A frame must therefore never be left queued while
/// the flag is `true` and nobody is on their way to drain it.
///
/// **Why a lock and not atomics.** The two threads each write one location and
/// then read the other: the pump enqueues (queue) then tests-and-sets (flag);
/// the consumer clears (flag) then looks (queue). That is the store-buffering
/// shape, and without a total order over *both* locations the outcome "the
/// consumer's look misses the frame AND the pump's test sees the stale `true`"
/// is allowed: the frame is queued, no wake is sent, and the stream is stuck
/// until something else wakes the loop. On a loop that sleeps in
/// `poll_input(None)` that means the next keypress. (Release/Acquire on the flag
/// alone does not forbid it, and the queue is a third-party channel whose
/// atomics are not `SeqCst`.)
///
/// Putting the enqueue + test-and-set in one critical section, and the final
/// empty look + clear in another, makes the two sections totally ordered by the
/// mutex, so there are exactly two interleavings and both are correct:
///
/// 1. *pump section first.* The frame is queued before the consumer's look, so
///    the look finds it and the flag is not cleared (the consumer returns the
///    frame and will look again). If the flag was `false` the pump woke the
///    consumer, which is harmless; if it was `true` the consumer is already
///    draining.
/// 2. *consumer section first.* The look found nothing and the flag is now
///    `false`; the pump's section then sees `false` and wakes.
///
/// There is no third interleaving, and no memory-ordering argument to get
/// wrong. The lock is held for a push or a pop, never across an await or a
/// call into the waker. `stream_tests::no_wake_is_lost_across_threads` hammers
/// exactly this with real threads.
struct WakeGate {
    woken: Mutex<bool>,
}

impl WakeGate {
    fn new() -> Self {
        Self {
            woken: Mutex::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, bool> {
        // The flag is a plain bool: a poisoned lock holds no broken invariant.
        self.woken.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A live stream of [`EventFrame`]s. Dropping it ends the subscription.
pub(crate) struct ControlStream {
    rx: mpsc::Receiver<Result<EventFrame, StreamEnded>>,
    gate: Arc<WakeGate>,
    ended: Option<StreamEnded>,
    control: StreamControl,
}

impl ControlStream {
    /// The next frame if one is queued, without blocking. The event loop calls
    /// this in a loop after a wake, **until it returns [`Next::Empty`]**: that
    /// final empty look is what re-arms the waker (see [`WakeGate`]), so a
    /// caller that stops early is not woken again for what is still queued. A
    /// wake that yields no frame at all means the stream has room for a command
    /// that was refused as [`Refused::Full`].
    pub(crate) fn try_next(&mut self) -> Next {
        if let Some(ended) = &self.ended {
            return Next::Ended(ended.clone());
        }
        let received = match self.rx.try_recv() {
            Err(mpsc::error::TryRecvError::Empty) => {
                // Look again with the gate held: the look and the clear are one
                // step, so a frame queued after it sees `false` and wakes us.
                let gate = self.gate.clone();
                let mut woken = gate.lock();
                let again = self.rx.try_recv();
                if matches!(again, Err(mpsc::error::TryRecvError::Empty)) {
                    *woken = false;
                }
                again
            }
            other => other,
        };
        match received {
            Ok(item) => self.item(item),
            Err(mpsc::error::TryRecvError::Empty) => Next::Empty,
            Err(mpsc::error::TryRecvError::Disconnected) => self.finish(StreamEnded::Clean),
        }
    }

    /// Wait for the next frame or the end. For callers that are themselves
    /// async (the CLI, tests); never returns [`Next::Empty`].
    pub(crate) async fn next(&mut self) -> Next {
        if let Some(ended) = &self.ended {
            return Next::Ended(ended.clone());
        }
        match self.rx.recv().await {
            Some(item) => self.item(item),
            None => self.finish(StreamEnded::Clean),
        }
    }

    /// Send commands up this stream.
    pub(crate) fn control(&self) -> StreamControl {
        self.control.clone()
    }

    fn item(&mut self, item: Result<EventFrame, StreamEnded>) -> Next {
        match item {
            Ok(frame) => Next::Frame(frame),
            Err(ended) => self.finish(ended),
        }
    }

    fn finish(&mut self, ended: StreamEnded) -> Next {
        self.ended = Some(ended.clone());
        Next::Ended(ended)
    }
}

/// Where a stream's frames come from.
pub(super) enum Source {
    /// A bounded queue: an attach's live frames, a view subscription, a
    /// socket's decoded frames.
    Frames(mpsc::Receiver<EventFrame>),
    /// The service's broadcast feed, narrowed by the caller's filter.
    Broadcast {
        rx: broadcast::Receiver<Arc<EventFrame>>,
        filter: FeedFilter,
    },
}

enum Recv {
    Frame(EventFrame),
    Closed,
}

impl Source {
    async fn recv(&mut self) -> Recv {
        match self {
            Self::Frames(rx) => rx.recv().await.map_or(Recv::Closed, Recv::Frame),
            Self::Broadcast { rx, filter } => loop {
                match rx.recv().await {
                    Ok(frame) => {
                        if filter.matches(&frame) {
                            return Recv::Frame(frame.as_ref().clone());
                        }
                    }
                    // The bounded broadcast dropped frames for a slow reader.
                    // Say so only if the caller asked, as the HTTP feed does.
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        if filter.signal_lag {
                            return Recv::Frame(EventFrame::Lagged { missed });
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return Recv::Closed,
                }
            },
        }
    }
}

/// Where a stream's commands go, and what ending it must clean up.
pub(super) enum Sink {
    /// A daemon over a socket: commands go out as stream control messages.
    Socket {
        control: mpsc::Sender<AttachControl>,
        end: oneshot::Receiver<StreamEnd>,
    },
    /// An in-process attach: commands are calls on the service.
    Attach {
        api: Arc<dyn ControlApi>,
        session: String,
        client_id: String,
        subscription: Option<u64>,
    },
    /// An in-process view subscription. Dropping it releases its topics.
    Views(Box<dyn ViewControl>),
    /// An in-process event feed: nothing to send.
    Events,
}

impl Sink {
    /// Apply one command. `false` ends the stream.
    async fn apply(&mut self, command: StreamCommand) -> bool {
        if command == StreamCommand::Close {
            if let Self::Socket { control, .. } = self
                && control.send(AttachControl::Close).await.is_err()
            {
                tracing::debug!(target: "thegn::control_handle", "close raced the socket's own end");
            }
            return false;
        }
        match self {
            Self::Socket { control, .. } => {
                let message = match command {
                    StreamCommand::Input(bytes) => AttachControl::Input(bytes),
                    StreamCommand::Resize { rows, cols } => AttachControl::Resize { rows, cols },
                    StreamCommand::Views(view) => {
                        AttachControl::Command(ControlClient::view_command(&view))
                    }
                    StreamCommand::Close => return false,
                };
                control.send(message).await.is_ok()
            }
            Self::Attach {
                api,
                session,
                client_id,
                ..
            } => {
                let sent = match command {
                    StreamCommand::Input(bytes) => api.send_input(session, bytes).await,
                    StreamCommand::Resize { rows, cols } => api.resize(session, rows, cols).await,
                    StreamCommand::Views(_) | StreamCommand::Close => Ok(()),
                };
                if let Err(error) = sent {
                    // The session may have just exited; its exit frame ends the
                    // stream, so a failed send is not the pump's to act on.
                    tracing::debug!(target: "thegn::control_handle", %session, %client_id, %error, "stream command not applied");
                }
                true
            }
            Self::Views(control) => {
                match command {
                    StreamCommand::Views(ViewCommand::Subscribe { topics }) => {
                        control.subscribe(&topics);
                    }
                    StreamCommand::Views(ViewCommand::Unsubscribe { topics }) => {
                        control.unsubscribe(&topics);
                    }
                    StreamCommand::Views(ViewCommand::Refresh { topics }) => {
                        control.refresh(&topics);
                    }
                    StreamCommand::Input(_)
                    | StreamCommand::Resize { .. }
                    | StreamCommand::Close => {}
                }
                true
            }
            Self::Events => true,
        }
    }

    /// Why the source ran dry. A socket knows; the in-process sources only
    /// close when the service or the session is done.
    async fn source_closed(&mut self) -> StreamEnded {
        match self {
            Self::Socket { end, .. } => match tokio::time::timeout(END_REASON_WAIT, end).await {
                Ok(Ok(end)) => end.into(),
                Ok(Err(_)) | Err(_) => StreamEnded::TransportLost("stream closed".into()),
            },
            Self::Attach { .. } | Self::Views(_) | Self::Events => StreamEnded::Clean,
        }
    }

    /// Release what the stream held on the service.
    async fn finish(self) {
        if let Self::Attach {
            api,
            session,
            client_id,
            subscription,
        } = self
            && let Err(error) = api
                .detach_subscription(&client_id, &session, subscription)
                .await
        {
            // The session is usually gone by now, which is what detach asked for.
            tracing::debug!(target: "thegn::control_handle", %session, %client_id, %error, "stream detach");
        }
    }
}

/// How a stream is wired: its source, its sink and what it is for.
pub(super) struct Feed {
    pub source: Source,
    pub sink: Sink,
    pub role: Role,
}

/// The consumer side of the pump: queue, waker, coalescing flag.
struct Delivery {
    out: mpsc::Sender<Result<EventFrame, StreamEnded>>,
    waker: Arc<dyn Waker>,
    gate: Arc<WakeGate>,
}

enum Flow {
    Continue,
    Stop(StreamEnded),
}

impl Delivery {
    /// Wake the consumer unless a wake is already outstanding.
    fn raise(&self) {
        let first = !std::mem::replace(&mut *self.gate.lock(), true);
        if first {
            self.waker.wake();
        }
    }

    /// Queue `item`, waking the consumer if `wake` and no wake is outstanding.
    ///
    /// When the queue is full the consumer is woken first (whatever `wake`
    /// says), so waiting for room can never strand a consumer that is asleep.
    /// The room is *reserved* before the frame goes in, so the enqueue and the
    /// flag test-and-set are one step under the gate on both paths: a frame
    /// that waited for room is no less wake-safe than one that did not.
    async fn queue(&self, item: Result<EventFrame, StreamEnded>, wake: bool) -> bool {
        let permit = match self.out.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Closed(())) => return false,
            Err(mpsc::error::TrySendError::Full(())) => {
                self.raise();
                match self.out.reserve().await {
                    Ok(permit) => permit,
                    Err(_) => return false,
                }
            }
        };
        let first = {
            let mut woken = self.gate.lock();
            permit.send(item);
            wake && !std::mem::replace(&mut *woken, true)
        };
        if first {
            self.waker.wake();
        }
        true
    }

    async fn admit(&self, state: &mut StreamState, frame: EventFrame) -> Flow {
        match state.on_frame(frame) {
            Ok(Admitted::Deliver(frame)) => {
                let wake = wakes(&frame);
                if !self.queue(Ok(frame), wake).await {
                    return Flow::Stop(StreamEnded::Clean);
                }
                // The contract decides what ends a stream: a session exit ends
                // an attach, but is only news on the event feed.
                if state.phase() == StreamPhase::Ended {
                    Flow::Stop(StreamEnded::Clean)
                } else {
                    Flow::Continue
                }
            }
            Ok(Admitted::Discard(why)) => {
                tracing::trace!(target: "thegn::control_handle", ?why, "frame discarded by the stream contract");
                Flow::Continue
            }
            Err(error) => Flow::Stop(error.into()),
        }
    }
}

/// Start the pump for a stream and return the consumer's end of it.
///
/// `greeting` is what the transport has already read or synthesised ahead of
/// the source (the in-process transport's `Hello` and warm snapshot; a socket
/// supplies its own `Hello` through the source). Must be called inside a tokio
/// runtime.
pub(super) fn spawn(
    feed: Feed,
    mut state: StreamState,
    greeting: Vec<EventFrame>,
    waker: Arc<dyn Waker>,
) -> ControlStream {
    let (out, rx) = mpsc::channel(STREAM_QUEUE);
    let queue = Arc::new(CommandQueue::new());
    let gate = Arc::new(WakeGate::new());
    let delivery = Delivery {
        out,
        waker,
        gate: gate.clone(),
    };
    let role = feed.role;
    let commands = queue.clone();
    tokio::spawn(async move {
        let Feed {
            mut source,
            mut sink,
            ..
        } = feed;
        let ended = pump(
            &mut source,
            &mut sink,
            &mut state,
            greeting,
            &delivery,
            &commands,
        )
        .await;
        // Later commands are `Closed` from here, before the (possibly slow)
        // release of what the stream held.
        commands.close();
        sink.finish().await;
        if !delivery.queue(Err(ended), true).await {
            tracing::trace!(target: "thegn::control_handle", "stream consumer gone before its end");
        }
    });
    ControlStream {
        rx,
        gate,
        ended: None,
        control: StreamControl { queue, role },
    }
}

async fn pump(
    source: &mut Source,
    sink: &mut Sink,
    state: &mut StreamState,
    greeting: Vec<EventFrame>,
    delivery: &Delivery,
    commands: &CommandQueue,
) -> StreamEnded {
    for frame in greeting {
        if let Flow::Stop(ended) = delivery.admit(state, frame).await {
            return ended;
        }
    }
    loop {
        tokio::select! {
            recv = source.recv() => match recv {
                Recv::Frame(frame) => {
                    if let Flow::Stop(ended) = delivery.admit(state, frame).await {
                        return ended;
                    }
                }
                Recv::Closed => return sink.source_closed().await,
            },
            () = commands.ready.notified() => {
                if let Some(ended) = apply_batch(sink, delivery, commands.take()).await {
                    return ended;
                }
            }
            () = delivery.out.closed() => return StreamEnded::Clean,
        }
    }
}

/// Apply what the consumer queued: view changes in order, the latest geometry,
/// then the input run in pieces, then a close. `Some` ends the stream.
async fn apply_batch(sink: &mut Sink, delivery: &Delivery, batch: Batch) -> Option<StreamEnded> {
    let Batch {
        views,
        resize,
        input,
        close,
        refused,
    } = batch;
    for view in views {
        if !sink.apply(StreamCommand::Views(view)).await {
            // The socket's pump ended first, and it knows why.
            return Some(sink.source_closed().await);
        }
    }
    if let Some((rows, cols)) = resize
        && !sink.apply(StreamCommand::Resize { rows, cols }).await
    {
        return Some(StreamEnded::Clean);
    }
    for piece in input.chunks(INPUT_CHUNK) {
        if !sink.apply(StreamCommand::Input(piece.to_vec())).await {
            return Some(StreamEnded::Clean);
        }
    }
    if close {
        // `Close` always ends the stream; what it returns carries nothing more.
        sink.apply(StreamCommand::Close).await;
        return Some(StreamEnded::Clean);
    }
    if refused {
        // The consumer was told `Full`; tell it the room is back. It has no
        // timer to find out otherwise.
        delivery.raise();
    }
    None
}

/// A view stream whose socket pump has already ended with `end`, which the next
/// command runs into. Hold the returned sender to keep the source open.
#[cfg(test)]
pub(crate) fn ended_socket_views(
    end: StreamEnd,
    waker: Arc<dyn Waker>,
) -> (mpsc::Sender<EventFrame>, ControlStream) {
    let (frames, source) = mpsc::channel(1);
    let (control, commands) = mpsc::channel(1);
    drop(commands);
    let (end_tx, end_rx) = oneshot::channel();
    end_tx.send(end).expect("the receiver is held");
    let stream = spawn(
        Feed {
            source: Source::Frames(source),
            sink: Sink::Socket {
                control,
                end: end_rx,
            },
            role: Role::Views,
        },
        StreamState::views(),
        Vec::new(),
        waker,
    );
    (frames, stream)
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
