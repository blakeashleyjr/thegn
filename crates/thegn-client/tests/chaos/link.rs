//! A frame-aware fault injector at the client's transport seam.
//!
//! HTTP calls are exchanged as complete requests and responses by `Transport`;
//! WebSocket calls are delivered as complete messages by `WsConnection`. Faults
//! therefore cannot corrupt arbitrary TCP chunks: a WebSocket message is either
//! delivered whole, dropped whole, cut short (a truncated frame), swapped with
//! its successor (reordered), held back (half-open), or replaced by a closed
//! link (severed). Every fault is one-shot unless a count says otherwise.
//!
//! Everything is controlled through `&ChaosLink`, so a test keeps the handle
//! while the client owns the transport.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use thegn_client::{
    BoxFuture, ClientError, HttpRequest, HttpResponse, Transport, WsConnection, WsIncoming,
    WsOutgoing,
};

/// The initial condition of a link; every fault can also be armed later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Delay every operation by the specified amount.
    Latency(Duration),
    /// Forward the request, then report a lost HTTP response once.
    DropResponse,
    /// Drop the next complete binary WebSocket message from the server.
    DropFrame,
    /// Cut the next complete binary WebSocket message from the server in half.
    Truncate,
    /// Swap the next two binary WebSocket messages from the server.
    Reorder,
    /// A healthy link; call `pause` and `resume` around a half-open interval.
    HalfOpen,
}

/// Take one unit of a one-shot counter, returning whether there was one.
fn take(counter: &AtomicU32) -> bool {
    counter
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok()
}

#[derive(Default)]
struct Shared {
    delay_ms: AtomicU64,
    drop_frames: AtomicU32,
    truncate_frames: AtomicU32,
    reorder_pairs: AtomicU32,
    drop_responses: AtomicU32,
    drop_requests: AtomicU32,
    lose_sends: AtomicU32,
    sever: AtomicBool,
    severed: tokio::sync::Notify,
    half_open: AtomicBool,
    resumed: tokio::sync::Notify,
    sockets_opened: AtomicUsize,
    frames_delivered: AtomicUsize,
    frames_dropped: AtomicUsize,
    sends_lost: AtomicUsize,
}

impl Shared {
    async fn wait_severed(&self) {
        loop {
            let notified = self.severed.notified();
            if self.sever.swap(false, Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    async fn wait_open(&self) {
        loop {
            // Registered before the flag is read, so a `resume` between the two
            // is not missed.
            let notified = self.resumed.notified();
            tokio::pin!(notified);
            if !self.half_open.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    async fn latency(&self) {
        let ms = self.delay_ms.load(Ordering::SeqCst);
        if ms > 0 {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
    }
}

/// Client transport wrapper that injects deterministic link faults.
pub struct ChaosLink {
    inner: Arc<dyn Transport>,
    shared: Arc<Shared>,
}

impl ChaosLink {
    pub fn new(inner: Arc<dyn Transport>, fault: Fault) -> Arc<Self> {
        let link = Arc::new(Self {
            inner,
            shared: Arc::new(Shared::default()),
        });
        match fault {
            Fault::Latency(delay) => link.set_latency(delay),
            Fault::DropResponse => link.drop_next_response(),
            Fault::DropFrame => link.drop_next_frames(1),
            Fault::Truncate => link.truncate_next_frame(),
            Fault::Reorder => link.reorder_next_frames(),
            Fault::HalfOpen => {}
        }
        link
    }

    /// Delay every operation (connect, request, receive, send) by `delay`.
    pub fn set_latency(&self, delay: Duration) {
        let ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        self.shared.delay_ms.store(ms, Ordering::SeqCst);
    }

    /// Begin a half-open interval: nothing more is delivered to the client and
    /// nothing it sends gets through, on connections already established and on
    /// new ones, until [`resume`](Self::resume). The peer sees a silent client.
    pub fn pause(&self) {
        self.shared.half_open.store(true, Ordering::SeqCst);
    }

    /// End a half-open interval; everything held back is delivered in order.
    pub fn resume(&self) {
        self.shared.half_open.store(false, Ordering::SeqCst);
        self.shared.resumed.notify_waiters();
    }

    /// Drop the next `n` complete server-to-client binary WebSocket messages.
    pub fn drop_next_frames(&self, n: u32) {
        self.shared.drop_frames.store(n, Ordering::SeqCst);
    }

    /// Cut the next complete server-to-client binary message in half.
    pub fn truncate_next_frame(&self) {
        self.shared.truncate_frames.store(1, Ordering::SeqCst);
    }

    /// Deliver the next two server-to-client binary messages in swapped order.
    pub fn reorder_next_frames(&self) {
        self.shared.reorder_pairs.store(1, Ordering::SeqCst);
    }

    /// Drop the next completed HTTP response after its request has reached the
    /// inner transport (the daemon ran the request; the client never learns).
    pub fn drop_next_response(&self) {
        self.shared.drop_responses.store(1, Ordering::SeqCst);
    }

    /// Lose the next HTTP request before it reaches the inner transport.
    pub fn drop_next_request(&self) {
        self.shared.drop_requests.store(1, Ordering::SeqCst);
    }

    /// Silently discard the next `n` client-to-server WebSocket messages: the
    /// client's send reports success and the daemon never sees it.
    pub fn lose_next_sends(&self, n: u32) {
        self.shared.lose_sends.store(n, Ordering::SeqCst);
    }

    /// End the current WebSocket(s) as if the network dropped underneath: the
    /// next receive reports a non-clean close.
    pub fn sever(&self) {
        self.shared.sever.store(true, Ordering::SeqCst);
        self.shared.severed.notify_waiters();
    }

    /// WebSocket connections opened through this link so far.
    pub fn sockets_opened(&self) -> usize {
        self.shared.sockets_opened.load(Ordering::SeqCst)
    }

    /// Binary messages handed to the client so far.
    pub fn frames_delivered(&self) -> usize {
        self.shared.frames_delivered.load(Ordering::SeqCst)
    }

    pub fn frames_dropped(&self) -> usize {
        self.shared.frames_dropped.load(Ordering::SeqCst)
    }

    /// Client-to-server messages swallowed by [`lose_next_sends`](Self::lose_next_sends).
    pub fn sends_lost(&self) -> usize {
        self.shared.sends_lost.load(Ordering::SeqCst)
    }
}

impl Transport for ChaosLink {
    fn request(&self, req: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, ClientError>> {
        Box::pin(async move {
            self.shared.wait_open().await;
            self.shared.latency().await;
            if take(&self.shared.drop_requests) {
                return Err(ClientError::Transport(
                    "chaos: HTTP request lost before reaching the daemon".into(),
                ));
            }
            let response = self.inner.request(req).await?;
            if take(&self.shared.drop_responses) {
                return Err(ClientError::Transport(
                    "chaos: HTTP response dropped after forwarding request".into(),
                ));
            }
            Ok(response)
        })
    }

    fn websocket(&self, path: String) -> BoxFuture<'_, Result<Box<dyn WsConnection>, ClientError>> {
        Box::pin(async move {
            self.shared.wait_open().await;
            self.shared.latency().await;
            let inner = self.inner.websocket(path).await?;
            self.shared.sockets_opened.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(ChaosSocket {
                inner,
                shared: self.shared.clone(),
                stash: None,
                held: None,
                queue: VecDeque::new(),
            }) as Box<dyn WsConnection>)
        })
    }

    fn sleep(&self, delay: Duration) -> BoxFuture<'_, ()> {
        Box::pin(self.inner.sleep(delay))
    }
}

struct ChaosSocket {
    inner: Box<dyn WsConnection>,
    shared: Arc<Shared>,
    /// A message already read from the inner socket but not yet delivered
    /// (held back by a half-open interval). Keeping it here makes `recv`
    /// cancel-safe: dropping the future never loses a message.
    stash: Option<WsIncoming>,
    /// The first message of a reordered pair, waiting for its successor.
    held: Option<WsIncoming>,
    /// Messages ready to deliver ahead of anything new.
    queue: VecDeque<WsIncoming>,
}

impl ChaosSocket {
    async fn recv_frames(&mut self) -> WsIncoming {
        loop {
            if let Some(ready) = self.queue.pop_front() {
                self.shared.frames_delivered.fetch_add(1, Ordering::SeqCst);
                return ready;
            }
            if self.stash.is_none() {
                self.shared.wait_open().await;
                self.shared.latency().await;
                self.stash = Some(self.inner.recv().await);
            }
            // A half-open link holds back what already arrived.
            self.shared.wait_open().await;
            let Some(message) = self.stash.take() else {
                continue;
            };
            let WsIncoming::Binary(mut bytes) = message else {
                return message;
            };
            if take(&self.shared.drop_frames) {
                self.shared.frames_dropped.fetch_add(1, Ordering::SeqCst);
                continue;
            }
            if take(&self.shared.truncate_frames) {
                bytes.truncate(bytes.len() / 2);
            }
            if self.held.is_none() && take(&self.shared.reorder_pairs) {
                self.held = Some(WsIncoming::Binary(bytes));
                continue;
            }
            if let Some(first) = self.held.take() {
                self.queue.push_back(first);
            }
            self.shared.frames_delivered.fetch_add(1, Ordering::SeqCst);
            return WsIncoming::Binary(bytes);
        }
    }
}

impl WsConnection for ChaosSocket {
    fn recv(&mut self) -> BoxFuture<'_, WsIncoming> {
        let shared = self.shared.clone();
        Box::pin(async move {
            tokio::select! {
                biased;
                () = shared.wait_severed() => WsIncoming::Closed {
                    clean: false,
                    reason: "chaos: link severed".into(),
                },
                frame = self.recv_frames() => frame,
            }
        })
    }

    fn send(&mut self, msg: WsOutgoing) -> BoxFuture<'_, Result<(), ClientError>> {
        Box::pin(async move {
            self.shared.wait_open().await;
            self.shared.latency().await;
            if take(&self.shared.lose_sends) {
                self.shared.sends_lost.fetch_add(1, Ordering::SeqCst);
                return Ok(());
            }
            self.inner.send(msg).await
        })
    }
}
