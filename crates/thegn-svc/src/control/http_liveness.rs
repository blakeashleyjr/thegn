//! Per-open-stream ping clocks and bounded WebSocket writes.
//!
//! Nothing in this module is started at listener bind time: each clock is
//! created by a stream pump and is dropped with that connection.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use axum::response::sse::KeepAlive;
use futures_util::SinkExt as _;

#[cfg(not(test))]
pub(super) const PING_INTERVAL: Duration = Duration::from_secs(25);
/// Long enough that tests holding a quiet socket open for a second or two
/// (the connection-cap test opens 128) are not culled as silent peers; the
/// silent-peer test waits two of these.
#[cfg(test)]
pub(super) const PING_INTERVAL: Duration = Duration::from_secs(1);

#[cfg(not(test))]
const WRITE_DEADLINE: Duration = Duration::from_secs(30);
#[cfg(test)]
const WRITE_DEADLINE: Duration = super::stream_guard::REAUTH_PERIOD;

/// The slowest sustained write rate a legitimate peer is assumed to keep up
/// (64 kbit/s, a poor cellular link). A WebSocket message is written as one
/// unit, so progress cannot be observed per byte here; instead the budget
/// grows with the message so a large snapshot on a slow link is not cut off
/// by the base deadline, while a peer that has stopped reading entirely
/// still frees its slot at `base + len / rate`.
const MIN_WRITE_BYTES_PER_SEC: u64 = 8 * 1024;

/// The write budget for a message of `len` payload bytes.
pub(super) fn write_budget(base: Duration, len: usize) -> Duration {
    base + Duration::from_secs(len as u64 / MIN_WRITE_BYTES_PER_SEC)
}

fn message_len(message: &Message) -> usize {
    match message {
        Message::Text(text) => text.len(),
        Message::Binary(bytes) | Message::Ping(bytes) | Message::Pong(bytes) => bytes.len(),
        Message::Close(_) => 0,
    }
}

/// Whether a connection has received any frame since the previous ping tick.
pub(super) struct LivenessClock {
    interval: tokio::time::Interval,
    heard_since_tick: Arc<AtomicBool>,
}

impl LivenessClock {
    pub(super) fn new() -> Self {
        let mut interval =
            tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            interval,
            heard_since_tick: Arc::new(AtomicBool::new(true)),
        }
    }

    pub(super) fn heard_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.heard_since_tick)
    }
}

/// Wait for one liveness check. `false` means the peer failed to answer the
/// previous ping and the pump must close the stream.
pub(super) async fn liveness_tick(clock: &mut LivenessClock) -> bool {
    clock.interval.tick().await;
    clock.heard_since_tick.swap(false, Ordering::Relaxed)
}

/// Send one frame within the stream write budget. On timeout, returning false
/// makes the pump drop the WebSocket and its admission guard immediately.
pub(super) async fn send(socket: &mut WebSocket, message: Message) -> bool {
    let budget = write_budget(WRITE_DEADLINE, message_len(&message));
    match tokio::time::timeout(budget, socket.send(message)).await {
        Ok(Ok(())) => true,
        Ok(Err(_)) => false,
        Err(_) => false,
    }
}

/// Finish a peer-initiated WebSocket close within the same write budget.
pub(super) async fn close(socket: &mut WebSocket) {
    match tokio::time::timeout(WRITE_DEADLINE, socket.close()).await {
        Ok(Ok(())) => {}
        // The peer already closed, and dropping the socket is the fallback.
        Ok(Err(error)) => {
            tracing::debug!(target: "thegn::control", %error, "close handshake failed");
        }
        Err(_) => {
            tracing::debug!(target: "thegn::control", "close handshake timed out");
        }
    }
}

/// Wait only for a clock that exists for a remote stream. Local unix peers
/// retain the existing idle behavior on events and attach streams.
pub(super) async fn next_remote_tick(clock: &mut Option<LivenessClock>) -> Option<bool> {
    match clock {
        Some(clock) => Some(liveness_tick(clock).await),
        None => std::future::pending().await,
    }
}

#[cfg(not(test))]
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
#[cfg(test)]
const SSE_KEEPALIVE_INTERVAL: Duration = super::stream_guard::REAUTH_PERIOD;

pub(super) fn sse_keep_alive() -> KeepAlive {
    KeepAlive::new().interval(SSE_KEEPALIVE_INTERVAL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse as _;
    use axum::response::sse;
    use futures_util::StreamExt as _;

    #[test]
    fn write_budget_grows_with_the_message_and_never_shrinks_below_the_base() {
        let base = Duration::from_secs(30);
        assert_eq!(write_budget(base, 0), base);
        assert_eq!(write_budget(base, 100), base);
        // A maximum frame on a 64 kbit/s link needs about 128 s on top.
        let max = write_budget(base, thegn_core::control_wire::MAX_WIRE_FRAME);
        assert!(max >= base + Duration::from_secs(128), "{max:?}");
        assert!(max <= base + Duration::from_secs(129), "{max:?}");
        assert!(write_budget(base, 2_000_000) > write_budget(base, 1_000_000));
    }

    #[tokio::test]
    async fn unanswered_peer_is_detected_on_the_second_interval() {
        let mut clock = LivenessClock::new();
        assert!(liveness_tick(&mut clock).await); // first interval sends the initial ping
        assert!(!liveness_tick(&mut clock).await); // no incoming frame answered it
    }

    /// The bound that matters, on a fake clock: a peer that answers nothing is
    /// declared dead at exactly the second tick, and its slot is free then.
    #[tokio::test(start_paused = true)]
    async fn a_silent_peer_frees_its_slot_at_exactly_two_intervals_on_a_fake_clock() {
        use super::super::auth::AuthCtx;
        use super::super::stream_guard::FeedAdmission;
        use thegn_core::control::ScopeSet;

        let ctx = AuthCtx {
            pairing_id: "fake-clock".into(),
            label: "phone".into(),
            scopes: ScopeSet::parse("read"),
            device: None,
            lead_confined: false,
            allow_topics: Vec::new(),
            admitted: None,
            same_user_peer: false,
        };
        let admission = FeedAdmission::with_caps(1, 1);
        let slot = admission.admit(&ctx).unwrap();
        assert!(admission.admit(&ctx).is_err(), "the pairing is at its cap");

        let start = tokio::time::Instant::now();
        let mut clock = LivenessClock::new();
        assert!(
            liveness_tick(&mut clock).await,
            "the first tick sends the ping"
        );
        assert_eq!(start.elapsed(), PING_INTERVAL);
        assert_eq!(
            admission.held_by(&ctx.pairing_id),
            1,
            "still held after one interval"
        );
        assert!(
            !liveness_tick(&mut clock).await,
            "no frame answered the ping"
        );
        assert_eq!(start.elapsed(), PING_INTERVAL * 2);
        drop(slot);
        assert_eq!(admission.held_by(&ctx.pairing_id), 0);
        assert!(
            admission.admit(&ctx).is_ok(),
            "the pairing can open a new stream"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_keeps_answering_is_never_declared_dead() {
        let mut clock = LivenessClock::new();
        let heard = clock.heard_flag();
        for _ in 0..50 {
            assert!(liveness_tick(&mut clock).await);
            heard.store(true, Ordering::Relaxed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_clock_means_no_tick_for_a_local_peer() {
        let mut none: Option<LivenessClock> = None;
        // A local unix peer has no liveness clock: the future never resolves,
        // however much time passes, so it adds no wake to an idle stream.
        let waited = tokio::time::timeout(PING_INTERVAL * 100, next_remote_tick(&mut none)).await;
        assert!(waited.is_err());
    }

    #[tokio::test]
    async fn unanswered_stream_releases_its_feed_slot_within_two_intervals() {
        use super::super::auth::AuthCtx;
        use super::super::stream_guard::FeedAdmission;
        use thegn_core::control::ScopeSet;

        let ctx = AuthCtx {
            pairing_id: "liveness-test".into(),
            label: "test peer".into(),
            scopes: ScopeSet::parse("read"),
            device: None,
            lead_confined: false,
            allow_topics: Vec::new(),
            admitted: None,
            same_user_peer: false,
        };
        let admission = FeedAdmission::with_caps(1, 1);
        let slot = admission.admit(&ctx).unwrap();
        assert_eq!(admission.held_by(&ctx.pairing_id), 1);

        let mut clock = LivenessClock::new();
        assert!(liveness_tick(&mut clock).await); // pump sends a ping
        assert!(!liveness_tick(&mut clock).await); // silent peer is closed by the pump
        drop(slot);
        assert_eq!(admission.held_by(&ctx.pairing_id), 0);
    }

    #[tokio::test]
    async fn any_incoming_frame_answers_the_previous_ping() {
        let mut clock = LivenessClock::new();
        assert!(liveness_tick(&mut clock).await);
        clock.heard_flag().store(true, Ordering::Relaxed);
        assert!(liveness_tick(&mut clock).await);
    }

    #[tokio::test]
    async fn sse_keepalive_emits_a_comment_without_feed_events() {
        let events =
            futures_util::stream::pending::<Result<sse::Event, std::convert::Infallible>>();
        let response = sse::Sse::new(events)
            .keep_alive(sse_keep_alive())
            .into_response();
        let mut body = response.into_body().into_data_stream();
        let chunk = tokio::time::timeout(PING_INTERVAL * 4, body.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&chunk).starts_with(":"));
    }
}
