//! The client's persistent Iroh control session.
//!
//! One [`ControlClient`](super::client::ControlClient) owns one session: one
//! endpoint with a stable key, and one QUIC connection that is dialed on first
//! use and then shared. Each request or WebSocket is one bidirectional stream
//! on that connection, so only the first request pays for a handshake. A lost
//! connection is dialed again by the next request.
//!
//! While at least one stream is open, one timer per session looks for a resume
//! from suspend. A clock jump alone proves nothing (the wall clock may have been
//! stepped), so the connection is closed only if the daemon does not answer a
//! short probe.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use iroh::endpoint::{Connection, RecvStream, RelayMode, SendStream};
pub(super) use thegn_core::stream_class::StreamClass;
use thegn_core::stream_class::woke_between;

use super::client::{
    ControlBoundError, ControlPath, RequestPeer, selected_control_path, send_request,
};
use super::iroh::{CONTROL_ALPN, RelayPolicy};

/// How long one dial may take. It stays below the bounds that callers put
/// around a whole open (the 10 s default connect timeout, and the 8 s of one
/// pane recovery attempt), so a dial that gets no answer normally ends here as
/// a connect timeout and leaves its caller time to react. A caller that gives
/// up first cancels the dial, and `Dialing` still discards the endpoint.
// mechanism: only orders the dial inside its callers' connect and recovery bounds
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a session with open streams looks for a resume from suspend. Each
/// new request checks as well, so this only bounds how long an idle stream
/// stays on a dead connection.
// mechanism: trades idle wakeups against noticing a dead attach before QUIC does
const CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// How long the daemon has to answer the probe after a clock jump. A request
/// that finds the jump waits for the probe and then for a dial, so the two
/// together stay below the caller bounds named at [`DIAL_TIMEOUT`].
// mechanism: only orders the probe inside its callers' connect and recovery bounds
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// The most of a probe reply that is read; `/health` answers a few bytes.
// mechanism: bounds memory; the reply's content is not used
const PROBE_MAX_BODY: usize = 64 * 1024;

/// A snapshot of a client's Iroh session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrohSessionStats {
    /// The endpoint ID this client presents to the daemon.
    pub endpoint_id: String,
    /// How many QUIC handshakes this client has completed.
    pub handshakes: u64,
    /// The selected network path, when a connection is open.
    pub path: Option<ControlPath>,
    /// The round-trip time of the selected path, when a connection is open.
    pub rtt: Option<Duration>,
}

/// The two clocks at the last use of the session.
#[derive(Debug, Clone, Copy)]
struct ClockMark {
    monotonic: Instant,
    wall: SystemTime,
}

impl ClockMark {
    fn now() -> Self {
        Self {
            monotonic: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    /// Whether the wall clock ran ahead since `previous`, as it does over a
    /// suspend. A wall clock that went backwards is a clock step, not a wake.
    fn jumped_since(&self, previous: &Self) -> bool {
        self.wall
            .duration_since(previous.wall)
            .is_ok_and(|wall| woke_between(self.monotonic - previous.monotonic, wall))
    }
}

/// The open streams of a session, and the timer that runs while there are any.
#[derive(Default)]
struct Watch {
    streams: usize,
    timer: Option<tokio::task::AbortHandle>,
}

/// Counts one open stream, and keeps its session alive until it is dropped.
pub(super) struct OpenStream {
    session: Arc<IrohSession>,
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        let mut watch = self.session.watch();
        watch.streams -= 1;
        if watch.streams == 0
            && let Some(timer) = watch.timer.take()
        {
            timer.abort();
        }
    }
}

struct Live {
    endpoint: iroh::Endpoint,
    connection: Option<Connection>,
}

/// The endpoint of a dial in progress. Unless the dial succeeds and takes the
/// endpoint back, dropping this closes it, also when the caller cancels the
/// dial: the socket itself may be stale, so the next dial has to bind again.
struct Dialing(Option<iroh::Endpoint>);

impl Drop for Dialing {
    fn drop(&mut self) {
        // Without a runtime the endpoint is only dropped, not closed gracefully.
        if let Some(endpoint) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move { endpoint.close().await });
        }
    }
}

pub(super) struct IrohSession {
    secret: iroh::SecretKey,
    live: tokio::sync::Mutex<Option<Live>>,
    handshakes: AtomicU64,
    last_use: Mutex<Option<ClockMark>>,
    watch: Mutex<Watch>,
    /// [`DIAL_TIMEOUT`], except in tests.
    dial_timeout: Duration,
    /// [`CHECK_INTERVAL`], except in tests.
    check_interval: Duration,
    /// [`PROBE_TIMEOUT`], except in tests.
    probe_timeout: Duration,
    /// How many checks have finished.
    #[cfg(test)]
    checks: AtomicU64,
}

impl IrohSession {
    /// A session with a fresh key, stable for the life of this client.
    pub(super) fn ephemeral() -> Self {
        Self::with_key(iroh::SecretKey::generate())
    }

    /// A session with a caller-supplied key, so the endpoint ID survives a
    /// restart of the client process.
    pub(super) fn with_secret(secret: &[u8; 32]) -> Self {
        Self::with_key(iroh::SecretKey::from_bytes(secret))
    }

    fn with_key(secret: iroh::SecretKey) -> Self {
        Self {
            secret,
            live: tokio::sync::Mutex::new(None),
            handshakes: AtomicU64::new(0),
            last_use: Mutex::new(None),
            watch: Mutex::default(),
            dial_timeout: DIAL_TIMEOUT,
            check_interval: CHECK_INTERVAL,
            probe_timeout: PROBE_TIMEOUT,
            #[cfg(test)]
            checks: AtomicU64::new(0),
        }
    }

    fn watch(&self) -> MutexGuard<'_, Watch> {
        self.watch.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn last_use(&self) -> MutexGuard<'_, Option<ClockMark>> {
        self.last_use.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Count a stream as open until the returned guard is dropped. The first
    /// one starts the session's timer, and the end of the last one stops it.
    fn track_stream(self: &Arc<Self>) -> OpenStream {
        let mut watch = self.watch();
        watch.streams += 1;
        // A timer also ends with the runtime of the stream that started it.
        if watch.timer.as_ref().is_none_or(|timer| timer.is_finished()) {
            let checks = Self::check_periodically(Arc::downgrade(self), self.check_interval);
            watch.timer = Some(tokio::spawn(checks).abort_handle());
        }
        OpenStream {
            session: Arc::clone(self),
        }
    }

    async fn check_periodically(session: Weak<Self>, every: Duration) {
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            let Some(session) = session.upgrade() else {
                return;
            };
            session.check_wake().await;
        }
    }

    /// Open one bidirectional stream, dialing first if no connection is open.
    ///
    /// `relay_mode` is the already validated relay map for `addr`; it is used
    /// only when the endpoint has to be bound.
    ///
    /// The caller holds the returned guard for as long as it uses the stream.
    pub(super) async fn open(
        self: &Arc<Self>,
        addr: &iroh::EndpointAddr,
        policy: &RelayPolicy,
        relay_mode: RelayMode,
        class: StreamClass,
    ) -> Result<(SendStream, RecvStream, OpenStream)> {
        self.check_wake().await;
        let (connection, fresh) = self.connection(addr, policy, relay_mode.clone()).await?;
        let error = match connection.open_bi().await {
            Ok(streams) => return Ok(self.opened(streams, class)),
            Err(error) => error,
        };
        if fresh {
            return Err(error).context("open Iroh control stream");
        }
        // The shared connection was lost after its last use (the daemon
        // restarted, or closed it as idle). Dial once more.
        self.discard(Some(connection.stable_id()), b"connection lost")
            .await;
        let (connection, _) = self.connection(addr, policy, relay_mode).await?;
        let streams = connection
            .open_bi()
            .await
            .context("open Iroh control stream")?;
        Ok(self.opened(streams, class))
    }

    fn opened(
        self: &Arc<Self>,
        (send, recv): (SendStream, RecvStream),
        class: StreamClass,
    ) -> (SendStream, RecvStream, OpenStream) {
        // Only a stream that is already closed refuses a priority.
        drop(send.set_priority(class.priority()));
        (send, recv, self.track_stream())
    }

    /// Look for a clock jump since the last use, and close the connection if
    /// there was one and the daemon no longer answers.
    ///
    /// This holds the lock that selects the connection for an open, so no open
    /// can pick up a connection that is being probed. The jump counts as
    /// handled only once the probe has finished: a caller that gives up during
    /// the probe leaves it for the next check.
    async fn check_wake(&self) {
        let mut live = self.live.lock().await;
        let now = ClockMark::now();
        let jumped = self
            .last_use()
            .is_some_and(|previous| now.jumped_since(&previous));
        if jumped
            && let Some(live) = live.as_mut()
            && let Some(connection) = live.connection.clone()
            && !answers(&connection, self.probe_timeout).await
        {
            live.connection = None;
            connection.close(0u32.into(), b"client resumed from suspend");
        }
        *self.last_use() = Some(now);
        #[cfg(test)]
        self.checks.fetch_add(1, Ordering::Relaxed);
    }

    /// The shared connection, and whether this call dialed it.
    async fn connection(
        &self,
        addr: &iroh::EndpointAddr,
        policy: &RelayPolicy,
        relay_mode: RelayMode,
    ) -> Result<(Connection, bool)> {
        use iroh::endpoint::presets::Minimal;

        let mut live = self.live.lock().await;
        if let Some(connection) = live.as_ref().and_then(|live| live.connection.as_ref())
            && connection.close_reason().is_none()
        {
            return Ok((connection.clone(), false));
        }
        // `live` stays empty until the dial succeeds. A failed, expired or
        // cancelled dial thus makes the next call bind again; the key keeps
        // the endpoint ID stable.
        let endpoint = match live.take() {
            Some(current) if !current.endpoint.is_closed() => current.endpoint,
            _ => super::iroh::relay_tls(
                iroh::Endpoint::builder(Minimal)
                    .alpns(vec![CONTROL_ALPN.to_vec()])
                    .secret_key(self.secret.clone())
                    .relay_mode(relay_mode),
                policy,
            )
            .clear_address_lookup()
            .bind()
            .await
            .context("bind Iroh control client endpoint")?,
        };
        let mut dialing = Dialing(Some(endpoint.clone()));
        let dial = endpoint.connect(addr.clone(), CONTROL_ALPN);
        let connection = match tokio::time::timeout(self.dial_timeout, dial).await {
            Ok(dialed) => dialed.context("connect to Iroh control endpoint")?,
            // The same error a caller's own connect bound reports.
            Err(_) => return Err(ControlBoundError::ConnectTimeout.into()),
        };
        self.handshakes.fetch_add(1, Ordering::Relaxed);
        *live = dialing.0.take().map(|endpoint| Live {
            endpoint,
            connection: Some(connection.clone()),
        });
        Ok((connection, true))
    }

    /// Drop the shared connection. With `only`, drop it only if it is still
    /// that connection, so a caller that lost a race keeps the new dial.
    async fn discard(&self, only: Option<usize>, reason: &'static [u8]) {
        let mut live = self.live.lock().await;
        let Some(live) = live.as_mut() else { return };
        if only.is_some_and(|id| {
            live.connection
                .as_ref()
                .is_some_and(|connection| connection.stable_id() != id)
        }) {
            return;
        }
        if let Some(connection) = live.connection.take() {
            connection.close(0u32.into(), reason);
        }
    }

    pub(super) async fn stats(&self) -> IrohSessionStats {
        let live = self.live.lock().await;
        let connection = live
            .as_ref()
            .and_then(|live| live.connection.as_ref())
            .filter(|connection| connection.close_reason().is_none());
        let (path, rtt) = connection
            .and_then(|connection| {
                let paths = connection.paths();
                let selected = paths.iter().find(|path| path.is_selected())?;
                let path = selected_control_path(std::iter::once((true, selected.remote_addr())));
                Some((path, Some(selected.rtt())))
            })
            .unwrap_or((None, None));
        IrohSessionStats {
            endpoint_id: self.secret.public().to_string(),
            handshakes: self.handshakes.load(Ordering::Relaxed),
            path,
            rtt,
        }
    }

    /// Gracefully close the connection and endpoint while the caller's
    /// runtime is still available to drain Iroh's shutdown work.
    pub(super) async fn shutdown(&self) {
        let live = self.live.lock().await.take();
        if let Some(live) = live {
            if let Some(connection) = live.connection {
                connection.close(0u32.into(), b"client closed");
            }
            live.endpoint.close().await;
        }
    }

    /// Move the recorded wall clock back, as if the machine had slept or its
    /// clock had been stepped forward.
    #[cfg(test)]
    pub(super) fn simulate_suspend(&self, slept: Duration) {
        if let Some(mark) = self.last_use().as_mut() {
            mark.wall -= slept;
        }
    }
}

impl Drop for IrohSession {
    fn drop(&mut self) {
        // Tell the daemon at once instead of leaving it to its idle timeout.
        if let Some(connection) = self
            .live
            .get_mut()
            .as_mut()
            .and_then(|live| live.connection.take())
        {
            connection.close(0u32.into(), b"client closed");
        }
    }
}

/// Whether the daemon still answers on `connection`: a small request on a
/// stream of its own gets any reply, even a refusal, within `timeout`.
///
/// A probe that cannot get a stream says nothing about the daemon, because
/// every stream it allows may be a healthy pane. It does not count as a
/// failure, and QUIC's own idle timeout still ends a dead connection.
async fn answers(connection: &Connection, timeout: Duration) -> bool {
    let Ok(opened) = tokio::time::timeout(timeout, connection.open_bi()).await else {
        return true;
    };
    let Ok((send, recv)) = opened else {
        return false;
    };
    // Ahead of every other class, so queued pane input cannot delay the probe.
    // Only a stream that is already closed refuses a priority.
    drop(send.set_priority(StreamClass::Attach.priority() + 1));
    let probe = send_request(
        tokio::io::join(recv, send),
        "GET",
        "/health",
        RequestPeer {
            host: "thegn-iroh",
            token: None,
        },
        None,
        timeout,
        PROBE_MAX_BODY,
    );
    tokio::time::timeout(timeout, probe).await.is_ok() && connection.close_reason().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::stream_class::WAKE_SLACK;

    #[test]
    fn a_wall_clock_jump_beyond_the_slack_is_a_wake() {
        let second = Duration::from_secs(1);
        assert!(!woke_between(second, second));
        assert!(!woke_between(second, second + WAKE_SLACK));
        assert!(woke_between(second, second * 2 + WAKE_SLACK));
        // A wall clock that ran slow is not a wake.
        assert!(!woke_between(second * 60, second));
    }

    #[test]
    fn a_dial_expires_before_its_callers_give_up() {
        assert!(DIAL_TIMEOUT < super::super::client::DEFAULT_CONNECT_TIMEOUT);
        // One pane recovery attempt in thegn-host, which may have to wait for
        // the probe of the old connection first.
        assert!(PROBE_TIMEOUT + DIAL_TIMEOUT < Duration::from_secs(8));
    }

    /// A daemon on its own thread that answers every request, on any stream.
    /// While frozen it reads no packets and sends none, not even a close: that
    /// is what an unreachable peer looks like.
    struct Daemon {
        address: iroh::EndpointAddr,
        freeze: tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<()>>,
        thaw: std::sync::mpsc::Sender<()>,
    }

    impl Daemon {
        async fn start(secret: [u8; 32]) -> Self {
            let (freeze, mut frozen) =
                tokio::sync::mpsc::unbounded_channel::<tokio::sync::oneshot::Sender<()>>();
            let (thaw, thawed) = std::sync::mpsc::channel();
            let (ready, address) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async move {
                    let endpoint = super::super::iroh::bind_direct(secret).await.unwrap();
                    ready
                        .send(super::super::iroh::direct_address(&endpoint).unwrap())
                        .unwrap();
                    tokio::spawn(async move {
                        while let Some(incoming) = endpoint.accept().await {
                            tokio::spawn(async move {
                                let connection = incoming.await.unwrap();
                                while let Ok((send, recv)) = connection.accept_bi().await {
                                    tokio::spawn(Self::answer(send, recv));
                                }
                            });
                        }
                    });
                    while let Some(stopped) = frozen.recv().await {
                        stopped.send(()).unwrap();
                        // Blocks the whole runtime. It ends with an error when
                        // the test drops this daemon.
                        if thawed.recv().is_err() {
                            return;
                        }
                    }
                });
            });
            Self {
                address: address.await.unwrap(),
                freeze,
                thaw,
            }
        }

        /// Returns once the daemon has stopped.
        async fn freeze(&self) {
            let (stopped, confirmed) = tokio::sync::oneshot::channel();
            self.freeze.send(stopped).unwrap();
            confirmed.await.unwrap();
        }

        async fn answer(mut send: SendStream, recv: RecvStream) {
            use tokio::io::AsyncBufReadExt as _;

            let mut lines = tokio::io::BufReader::new(recv).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.is_empty() && send.write_all(REPLY).await.is_err() {
                    return;
                }
            }
        }

        async fn open(
            &self,
            session: &Arc<IrohSession>,
        ) -> Result<(SendStream, RecvStream, OpenStream)> {
            session
                .open(
                    &self.address,
                    &RelayPolicy::Disabled,
                    RelayMode::Disabled,
                    StreamClass::Attach,
                )
                .await
        }
    }

    const REPLY: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}";

    async fn round_trip(send: &mut SendStream, recv: &mut RecvStream) {
        let mut reply = vec![0; REPLY.len()];
        tokio::time::timeout(Duration::from_secs(10), async {
            send.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
            recv.read_exact(&mut reply).await.unwrap();
        })
        .await
        .expect("the daemon must answer on this stream");
        assert_eq!(reply, REPLY);
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
    }

    fn quick_session() -> Arc<IrohSession> {
        let mut session = IrohSession::ephemeral();
        session.check_interval = Duration::from_millis(50);
        session.probe_timeout = Duration::from_millis(500);
        Arc::new(session)
    }

    /// THE-5401: each stream had its own timer.
    #[tokio::test(start_paused = true)]
    async fn ten_streams_share_one_timer_that_stops_with_the_last() {
        let session = Arc::new(IrohSession::ephemeral());
        let checks = || session.checks.load(Ordering::Relaxed);
        let slack = Duration::from_millis(100);

        let mut streams: Vec<_> = (0..10).map(|_| session.track_stream()).collect();
        tokio::time::sleep(CHECK_INTERVAL * 6 + slack).await;
        assert_eq!(checks(), 6, "ten streams must cause one timer's checks");

        streams.truncate(1);
        tokio::time::sleep(CHECK_INTERVAL).await;
        assert_eq!(checks(), 7, "the timer must run until the last stream ends");

        streams.clear();
        tokio::time::sleep(CHECK_INTERVAL * 5).await;
        assert_eq!(checks(), 7, "no stream is open, so nothing may check");

        let _stream = session.track_stream();
        tokio::time::sleep(CHECK_INTERVAL + slack).await;
        assert_eq!(checks(), 8, "a later stream must start the timer again");
    }

    /// THE-5401: the client's byte bridge holds its stream's place in the
    /// count for exactly as long as the stream is open.
    #[tokio::test]
    async fn bridged_streams_are_counted_until_they_end() {
        let daemon = Daemon::start([45; 32]).await;
        let session = quick_session();
        let mut bridges = Vec::new();
        for _ in 0..10 {
            bridges.push(
                super::super::client::iroh_control_stream(
                    Arc::clone(&session),
                    &daemon.address,
                    &RelayPolicy::Disabled,
                    StreamClass::Attach,
                )
                .await
                .unwrap(),
            );
        }
        assert_eq!(session.watch().streams, 10);
        assert!(session.watch().timer.is_some());

        bridges.clear();
        until("every bridge has ended", || session.watch().streams == 0).await;
        assert!(session.watch().timer.is_none(), "the timer must stop");
        assert_eq!(session.handshakes.load(Ordering::Relaxed), 1);
    }

    /// THE-5401: a forward clock step used to close a healthy connection.
    #[tokio::test]
    async fn a_clock_step_keeps_the_streams_of_a_healthy_connection() {
        let daemon = Daemon::start([46; 32]).await;
        let mut session = IrohSession::ephemeral();
        session.check_interval = Duration::from_millis(50);
        // Long enough that a loaded machine cannot fail the probe.
        session.probe_timeout = Duration::from_secs(10);
        let session = Arc::new(session);
        let (mut send, mut recv, _open) = daemon.open(&session).await.unwrap();
        round_trip(&mut send, &mut recv).await;

        // Found by the timer.
        session.simulate_suspend(Duration::from_secs(60));
        let before = session.checks.load(Ordering::Relaxed);
        until("the timer has checked twice", || {
            session.checks.load(Ordering::Relaxed) >= before + 2
        })
        .await;
        round_trip(&mut send, &mut recv).await;

        // Found by the next request.
        session.simulate_suspend(Duration::from_secs(60));
        let (mut send2, mut recv2, _open2) = daemon.open(&session).await.unwrap();
        round_trip(&mut send2, &mut recv2).await;
        round_trip(&mut send, &mut recv).await;
        assert_eq!(session.handshakes.load(Ordering::Relaxed), 1);
    }

    /// THE-5401: after a real suspend the peer does not answer the probe, so
    /// the timer closes the connection without waiting for another request.
    #[tokio::test]
    async fn a_suspend_with_an_unreachable_peer_closes_and_redials() {
        let daemon = Daemon::start([47; 32]).await;
        let session = quick_session();
        let (mut send, mut recv, _open) = daemon.open(&session).await.unwrap();
        round_trip(&mut send, &mut recv).await;

        daemon.freeze().await;
        session.simulate_suspend(Duration::from_secs(60));
        let ended = tokio::time::timeout(Duration::from_secs(10), recv.read(&mut [0; 8]))
            .await
            .expect("the stream must end soon after the resume");
        assert!(
            ended.is_err(),
            "the stream must fail, not finish: {ended:?}"
        );

        daemon.thaw.send(()).unwrap();
        let (mut send, mut recv, _open) = daemon.open(&session).await.unwrap();
        round_trip(&mut send, &mut recv).await;
        assert_eq!(session.handshakes.load(Ordering::Relaxed), 2);
    }

    /// THE-5401: a request that gives up during the probe must not use up the
    /// clock jump, or the next one would trust the dead connection.
    #[tokio::test]
    async fn a_cancelled_probe_leaves_the_jump_for_the_next_check() {
        let daemon = Daemon::start([48; 32]).await;
        let mut session = IrohSession::ephemeral();
        session.probe_timeout = Duration::from_millis(500);
        // Only the calls below may check.
        session.check_interval = Duration::from_secs(3600);
        let session = Arc::new(session);
        let (mut send, mut recv, _open) = daemon.open(&session).await.unwrap();
        round_trip(&mut send, &mut recv).await;

        daemon.freeze().await;
        session.simulate_suspend(Duration::from_secs(60));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), session.check_wake())
                .await
                .is_err(),
            "the caller must give up while the probe is in progress"
        );
        session.check_wake().await;
        assert!(
            session
                .live
                .lock()
                .await
                .as_ref()
                .unwrap()
                .connection
                .is_none(),
            "the next check must probe again and close the connection"
        );
    }

    /// THE-4624: packets that vanish give no dial error, so the dial has to
    /// expire inside the session for the stale endpoint to be replaced.
    #[tokio::test]
    async fn an_expired_dial_rebinds_with_the_same_endpoint_id() {
        let server = super::super::iroh::bind_direct([41; 32]).await.unwrap();
        let reachable = super::super::iroh::direct_address(&server).unwrap();
        let accept = server.clone();
        let accepting = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Some(incoming) = accept.accept().await {
                if let Ok(connection) = incoming.await {
                    held.push(connection);
                }
            }
        });
        // A bound socket that nobody reads: packets vanish without an error.
        let black_hole = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let unreachable = iroh::EndpointAddr::new(iroh::SecretKey::from_bytes(&[42; 32]).public())
            .with_ip_addr(black_hole.local_addr().unwrap());

        let policy = RelayPolicy::Disabled;
        let mut session = IrohSession::ephemeral();

        session
            .connection(&reachable, &policy, RelayMode::Disabled)
            .await
            .unwrap();
        let stale = session.live.lock().await.as_ref().unwrap().endpoint.clone();
        session.discard(None, b"test").await;

        session.dial_timeout = Duration::from_millis(200);
        let dial = session.connection(&unreachable, &policy, RelayMode::Disabled);
        // The outer bound stands for a caller; it must not be what ends the dial.
        let error = tokio::time::timeout(Duration::from_secs(5), dial)
            .await
            .expect("the dial must expire before its caller gives up")
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<ControlBoundError>(),
            Some(&ControlBoundError::ConnectTimeout)
        );
        assert!(
            session.live.lock().await.is_none(),
            "an expired dial must not keep its endpoint"
        );
        tokio::time::timeout(Duration::from_secs(10), stale.closed())
            .await
            .expect("the stale endpoint must be closed");

        session.dial_timeout = Duration::from_secs(10);
        let (connection, fresh) = session
            .connection(&reachable, &policy, RelayMode::Disabled)
            .await
            .unwrap();
        assert!(fresh);
        assert!(connection.close_reason().is_none());
        let rebound = session.live.lock().await.as_ref().unwrap().endpoint.clone();
        assert!(
            !rebound.is_closed(),
            "the next dial must bind a new endpoint"
        );
        assert_eq!(rebound.id(), stale.id());

        session.shutdown().await;
        accepting.abort();
        server.close().await;
    }

    /// THE-4624: a caller with little time left cancels the dial before the
    /// dial limit, and that must discard the endpoint as well.
    #[tokio::test]
    async fn a_cancelled_dial_rebinds_with_the_same_endpoint_id() {
        let server = super::super::iroh::bind_direct([43; 32]).await.unwrap();
        let reachable = super::super::iroh::direct_address(&server).unwrap();
        let accept = server.clone();
        let accepting = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Some(incoming) = accept.accept().await {
                if let Ok(connection) = incoming.await {
                    held.push(connection);
                }
            }
        });
        // A bound socket that nobody reads: packets vanish without an error.
        let black_hole = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let unreachable = iroh::EndpointAddr::new(iroh::SecretKey::from_bytes(&[44; 32]).public())
            .with_ip_addr(black_hole.local_addr().unwrap());

        let policy = RelayPolicy::Disabled;
        let mut session = IrohSession::ephemeral();
        // Far above the outer bound, so only the cancellation can end the dial.
        session.dial_timeout = Duration::from_secs(60);

        // The endpoint is bound here, so the next call dials on its first poll.
        session
            .connection(&reachable, &policy, RelayMode::Disabled)
            .await
            .unwrap();
        let stale = session.live.lock().await.as_ref().unwrap().endpoint.clone();
        session.discard(None, b"test").await;

        let dial = session.connection(&unreachable, &policy, RelayMode::Disabled);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), dial)
                .await
                .is_err(),
            "the caller must give up while the dial is in progress"
        );
        assert!(
            session.live.lock().await.is_none(),
            "a cancelled dial must not keep its endpoint"
        );
        tokio::time::timeout(Duration::from_secs(10), stale.closed())
            .await
            .expect("the stale endpoint must be closed");

        let (connection, fresh) = session
            .connection(&reachable, &policy, RelayMode::Disabled)
            .await
            .unwrap();
        assert!(fresh);
        assert!(connection.close_reason().is_none());
        let rebound = session.live.lock().await.as_ref().unwrap().endpoint.clone();
        assert!(
            !rebound.is_closed(),
            "the next dial must bind a new endpoint"
        );
        assert_eq!(rebound.id(), stale.id());

        session.shutdown().await;
        accepting.abort();
        server.close().await;
    }

    #[test]
    fn interactive_streams_outrank_requests_and_events() {
        assert!(StreamClass::Attach.priority() > StreamClass::Unary.priority());
        assert!(StreamClass::Unary.priority() > StreamClass::Events.priority());
    }
}
