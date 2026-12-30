//! The client's persistent Iroh control session.
//!
//! One [`ControlClient`](super::client::ControlClient) owns one session: one
//! endpoint with a stable key, and one QUIC connection that is dialed on first
//! use and then shared. Each request or WebSocket is one bidirectional stream
//! on that connection, so only the first request pays for a handshake. A lost
//! connection is dialed again by the next request.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use iroh::endpoint::{Connection, RecvStream, RelayMode, SendStream};

use super::client::{ControlBoundError, ControlPath, selected_control_path};
use super::iroh::{CONTROL_ALPN, RelayPolicy};

/// How far the wall clock may run ahead of the monotonic clock between two
/// uses before the gap counts as a suspend. A monotonic clock stops while the
/// machine sleeps and the wall clock does not, so a larger gap means that the
/// peer has very likely timed the connection out.
const WAKE_SLACK: Duration = Duration::from_secs(5);

/// How long one dial may take. It stays below the bounds that callers put
/// around a whole open (the 10 s default connect timeout, and the 8 s of one
/// pane recovery attempt), so a dial that gets no answer normally ends here as
/// a connect timeout and leaves its caller time to react. A caller that gives
/// up first cancels the dial, and `Dialing` still discards the endpoint.
// mechanism: only orders the dial inside its callers' connect and recovery bounds
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// What a control stream carries, which decides its send priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamClass {
    /// One HTTP request and its reply.
    Unary,
    /// The event subscription WebSocket.
    Events,
    /// An interactive attach WebSocket: keystrokes must not queue behind a
    /// large reply or an event burst.
    Attach,
}

impl StreamClass {
    /// The QUIC send priority; a higher value is sent first.
    pub(super) const fn priority(self) -> i32 {
        match self {
            Self::Attach => 2,
            Self::Unary => 1,
            Self::Events => 0,
        }
    }
}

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

/// Whether the wall clock moved further than the monotonic clock by more than
/// [`WAKE_SLACK`], which is how a resume from suspend looks to a process.
fn woke_between(monotonic: Duration, wall: Duration) -> bool {
    wall.saturating_sub(monotonic) > WAKE_SLACK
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
    /// [`DIAL_TIMEOUT`], except in tests.
    dial_timeout: Duration,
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
            dial_timeout: DIAL_TIMEOUT,
        }
    }

    /// Record a use of the session and report whether the machine slept
    /// since the previous one.
    fn note_use(&self) -> bool {
        let now = ClockMark {
            monotonic: Instant::now(),
            wall: SystemTime::now(),
        };
        let previous = self
            .last_use
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replace(now);
        previous.is_some_and(|previous| {
            // A wall clock that went backwards is a clock step, not a wake.
            now.wall
                .duration_since(previous.wall)
                .is_ok_and(|wall| woke_between(now.monotonic - previous.monotonic, wall))
        })
    }

    /// Open one bidirectional stream, dialing first if no connection is open.
    ///
    /// `relay_mode` is the already validated relay map for `addr`; it is used
    /// only when the endpoint has to be bound.
    pub(super) async fn open(
        &self,
        addr: &iroh::EndpointAddr,
        policy: &RelayPolicy,
        relay_mode: RelayMode,
        class: StreamClass,
    ) -> Result<(SendStream, RecvStream)> {
        self.check_wake().await;
        let (connection, fresh) = self.connection(addr, policy, relay_mode.clone()).await?;
        let error = match connection.open_bi().await {
            Ok(streams) => return Ok(prioritized(streams, class)),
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
        Ok(prioritized(streams, class))
    }

    /// Check for a resume and invalidate the connection while holding the
    /// same lock used to select it for an open. The clock mark is consumed
    /// only after the connection has been closed synchronously.
    pub(super) async fn check_wake(&self) {
        let mut live = self.live.lock().await;
        if self.note_use()
            && let Some(connection) = live.as_mut().and_then(|live| live.connection.take())
        {
            connection.close(0u32.into(), b"client resumed from suspend");
        }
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

    /// Move the recorded wall clock back, as if the machine had slept.
    #[cfg(test)]
    pub(super) fn simulate_suspend(&self, slept: Duration) {
        if let Some(mark) = self
            .last_use
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_mut()
        {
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

fn prioritized(
    (send, recv): (SendStream, RecvStream),
    class: StreamClass,
) -> (SendStream, RecvStream) {
    // Only a stream that is already closed refuses a priority.
    drop(send.set_priority(class.priority()));
    (send, recv)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // One pane recovery attempt in thegn-host.
        assert!(DIAL_TIMEOUT < Duration::from_secs(8));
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
