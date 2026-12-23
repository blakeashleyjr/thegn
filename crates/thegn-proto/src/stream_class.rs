//! The send priority of one control stream on a multiplexed (Iroh QUIC)
//! connection, and the clock test that marks a resume from suspend.
//!
//! Shared by `thegn_svc`'s control client and `thegn_client::IrohTransport`,
//! so both rank streams the same way. The caller reads the clocks: this module
//! only compares the durations, because `Instant::now` panics on
//! `wasm32-unknown-unknown`.

use std::time::Duration;

/// What a control stream carries, which decides its send priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamClass {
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
    pub const fn priority(self) -> i32 {
        match self {
            Self::Attach => 2,
            Self::Unary => 1,
            Self::Events => 0,
        }
    }

    /// The class of the control WebSocket at `path`, which may carry a query.
    ///
    /// `/v1/sessions/<id>/attach` is [`Self::Attach`] and `/v1/events` is
    /// [`Self::Events`]. Everything else, `/v1/views` included, rides the
    /// unary priority.
    pub fn for_websocket_path(path: &str) -> Self {
        let path = path.split_once('?').map_or(path, |(path, _)| path);
        if path.starts_with("/v1/sessions/") && path.ends_with("/attach") {
            Self::Attach
        } else if path == "/v1/events" || path.starts_with("/v1/events/") {
            Self::Events
        } else {
            Self::Unary
        }
    }
}

/// How far the wall clock may run ahead of the monotonic clock between two
/// uses before the gap counts as a suspend. A monotonic clock stops while the
/// machine sleeps and the wall clock does not, so a larger gap means that the
/// peer has very likely timed the connection out.
pub const WAKE_SLACK: Duration = Duration::from_secs(5);

/// Whether the wall clock moved further than the monotonic clock by more than
/// [`WAKE_SLACK`], which is how a resume from suspend looks to a process.
pub fn woke_between(monotonic: Duration, wall: Duration) -> bool {
    wall.saturating_sub(monotonic) > WAKE_SLACK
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
    fn interactive_streams_outrank_requests_and_events() {
        assert!(StreamClass::Attach.priority() > StreamClass::Unary.priority());
        assert!(StreamClass::Unary.priority() > StreamClass::Events.priority());
    }

    #[test]
    fn websocket_paths_map_to_their_class() {
        for (path, class) in [
            (
                "/v1/sessions/a/attach?client_id=x&caps=y",
                StreamClass::Attach,
            ),
            ("/v1/sessions/a%2Fb/attach", StreamClass::Attach),
            ("/v1/events", StreamClass::Events),
            ("/v1/events?kinds=a", StreamClass::Events),
            ("/v1/views", StreamClass::Unary),
            ("/v1/views?caps=x", StreamClass::Unary),
            ("/v1/sessions", StreamClass::Unary),
            ("/v1/sessions/a/attachments", StreamClass::Unary),
        ] {
            assert_eq!(StreamClass::for_websocket_path(path), class, "{path}");
        }
    }
}
