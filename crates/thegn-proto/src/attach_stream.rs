//! The client side of the attach/event stream contract, as a pure state
//! machine.
//!
//! [`crate::control_wire`] says how one frame is laid out; this module says
//! which frames may follow which on one connection, so every client library
//! (the TUI's daemon client, `thegn-client`, a browser) enforces the same
//! rules instead of re-deriving them:
//!
//! - The first frame of every stream is `Hello`. Anything else is
//!   [`StreamError::MissingHello`].
//! - A `Hello` whose `proto` differs from [`PROTO_VERSION`] is
//!   [`StreamError::VersionMismatch`] — its own outcome, so a client can say
//!   "restart the daemon" instead of "connection lost".
//! - A frame that does not decode is [`StreamError::Decode`]; the transport
//!   closing is [`StreamError::TransportClosed`]. Neither is ever presented as
//!   a session exit: only an `EventFrame::SessionExit` frame ends a session.
//! - On an attach stream, a snapshot at sequence N is the new baseline; a
//!   delta whose sequence is `<= N` is stale and is discarded, a delta at
//!   `N + 1` is applied, and anything further ahead is a
//!   [`StreamError::SequenceGap`] (the client reconnects for a resnapshot).
//! - `Lagged` puts an attach stream into [`StreamPhase::AwaitingResnapshot`]:
//!   deltas are discarded until the daemon's next snapshot.
//!
//! No I/O, no clock: the caller feeds frames (or raw WebSocket messages) and
//! acts on the verdicts. [`StreamState::reconnect`] resets a state for a new
//! connection while keeping the sequence baseline.

use crate::control_dto::{MAX_PTY_COLS, MAX_PTY_ROWS};
use crate::control_wire::{EventDecoder, EventFrame, Hello, PROTO_VERSION, WireError};

/// Which stream a [`StreamState`] guards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamKind {
    /// `GET /v1/sessions/{session}/attach`: hello, snapshot, deltas, exit.
    Attach { session: String },
    /// `GET /v1/events`: hello, then observer frames (never pane bytes).
    Events,
    /// `GET /v1/views`: hello, then view snapshots, deltas and gone frames.
    /// Revision ordering is the consumer's job ([`crate::view::ViewCache`]):
    /// the server may drop deltas to a lagging subscriber and follow with a
    /// snapshot, so this guard only polices which frames may appear.
    Views,
}

/// Where a stream is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamPhase {
    /// Nothing received yet on this connection.
    AwaitingHello,
    /// Attach only: greeted, the first snapshot has not arrived.
    AwaitingSnapshot,
    /// Frames flow.
    Live,
    /// Attach only: the daemon reported lag; deltas are dropped until the
    /// next snapshot replaces the screen.
    AwaitingResnapshot,
    /// The session exited, or the stream failed. Nothing more is accepted on
    /// this connection.
    Ended,
}

impl StreamPhase {
    fn name(self) -> &'static str {
        match self {
            Self::AwaitingHello => "awaiting hello",
            Self::AwaitingSnapshot => "awaiting snapshot",
            Self::Live => "live",
            Self::AwaitingResnapshot => "awaiting resnapshot",
            Self::Ended => "ended",
        }
    }
}

/// Why a frame was accepted but not delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Discarded {
    /// A delta at or behind the current snapshot baseline.
    StaleDelta { seq: u64, baseline: u64 },
    /// A delta that arrived while waiting for a post-lag resnapshot.
    AwaitingResnapshot { seq: u64 },
    /// A frame tag newer than this client. It is safe to skip because the
    /// length-delimited payload was consumed by the decoder.
    UnknownFrame { tag: u8, len: u32 },
}

/// The verdict on one admitted frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admitted {
    /// Hand this frame to the consumer.
    Deliver(EventFrame),
    /// Drop it; the stream stays healthy.
    Discard(Discarded),
}

/// A stream-contract violation or a lost transport. Every variant ends the
/// connection; [`Self::reconnects`] says whether a fresh connection can help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamError {
    /// The first frame was not `Hello`. Carries the frame kind that came
    /// instead.
    MissingHello { first: &'static str },
    /// A second `Hello` on one connection.
    DuplicateHello,
    /// The daemon speaks a different protocol version.
    VersionMismatch {
        server: String,
        server_proto: u32,
        client_proto: u32,
    },
    /// A message did not decode as exactly one frame.
    Decode(WireError),
    /// The transport ended without a `SessionExit` (or a close with no reason
    /// worth more than this text). Not a session exit.
    TransportClosed { reason: String },
    /// A frame that cannot appear in this phase of this kind of stream.
    UnexpectedFrame {
        kind: &'static str,
        phase: StreamPhase,
    },
    /// An attach stream carried a frame for another session.
    SessionMismatch { expected: String, got: String },
    /// A delta skipped ahead of the next expected sequence.
    SequenceGap { expected: u64, got: u64 },
    /// A snapshot named a screen geometry outside `1..=MAX_PTY_ROWS` by
    /// `1..=MAX_PTY_COLS`. A client allocates `rows x cols` cells from it, so
    /// a hostile or corrupt peer must not be able to choose the size. Fatal:
    /// the same daemon would repeat it.
    InvalidGeometry { rows: u16, cols: u16 },
}

impl StreamError {
    /// Whether reconnecting (and resnapshotting) can recover. Protocol
    /// violations, version skew and decode failures are fatal: the same
    /// daemon would produce them again.
    pub fn reconnects(&self) -> bool {
        matches!(
            self,
            Self::TransportClosed { .. } | Self::SequenceGap { .. }
        )
    }
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingHello { first } => write!(
                f,
                "control stream began with a {first} frame instead of Hello"
            ),
            Self::DuplicateHello => write!(f, "second Hello on one control stream"),
            Self::VersionMismatch {
                server,
                server_proto,
                client_proto,
            } => write!(
                f,
                "daemon {server:?} speaks control protocol {server_proto}, this client speaks \
                 {client_proto}; restart the daemon or upgrade the client"
            ),
            Self::Decode(e) => write!(f, "undecodable control frame: {e}"),
            Self::TransportClosed { reason } => {
                write!(f, "control transport closed: {reason}")
            }
            Self::UnexpectedFrame { kind, phase } => write!(
                f,
                "unexpected {kind} frame on a control stream that is {}",
                phase.name()
            ),
            Self::SessionMismatch { expected, got } => write!(
                f,
                "attach stream for session {expected:?} carried a frame for {got:?}"
            ),
            Self::SequenceGap { expected, got } => write!(
                f,
                "pane delta sequence gap: expected {expected}, received {got}"
            ),
            Self::InvalidGeometry { rows, cols } => write!(
                f,
                "snapshot geometry {rows}x{cols} is outside 1..={MAX_PTY_ROWS} x 1..={MAX_PTY_COLS}"
            ),
        }
    }
}

impl std::error::Error for StreamError {}

/// The per-connection contract guard. See the module docs.
#[derive(Debug, Clone)]
pub struct StreamState {
    kind: StreamKind,
    phase: StreamPhase,
    hello: Option<Hello>,
    /// Sequence of the last applied snapshot or delta. Survives reconnects.
    baseline: Option<u64>,
}

impl StreamState {
    pub fn new(kind: StreamKind) -> Self {
        Self {
            kind,
            phase: StreamPhase::AwaitingHello,
            hello: None,
            baseline: None,
        }
    }

    /// Guard for an attach stream on `session`.
    pub fn attach(session: impl Into<String>) -> Self {
        Self::new(StreamKind::Attach {
            session: session.into(),
        })
    }

    /// Guard for the observer event feed.
    pub fn events() -> Self {
        Self::new(StreamKind::Events)
    }

    /// Guard for the view stream.
    pub fn views() -> Self {
        Self::new(StreamKind::Views)
    }

    pub fn kind(&self) -> &StreamKind {
        &self.kind
    }

    pub fn phase(&self) -> StreamPhase {
        self.phase
    }

    /// The greeting of the current connection, once received.
    pub fn hello(&self) -> Option<&Hello> {
        self.hello.as_ref()
    }

    /// Whether the current connection's daemon advertised `feature`. `false`
    /// before the greeting: an unknown daemon supports nothing optional.
    pub fn supports(&self, feature: &str) -> bool {
        self.hello.as_ref().is_some_and(|h| h.supports(feature))
    }

    /// Sequence of the last applied pane frame (attach streams).
    pub fn last_seq(&self) -> Option<u64> {
        self.baseline
    }

    /// Start over for a new connection: expect a fresh `Hello` (and, for an
    /// attach, a fresh snapshot). The sequence baseline is kept, so a delta
    /// replayed from before the drop is still recognised as stale.
    pub fn reconnect(&mut self) {
        self.phase = StreamPhase::AwaitingHello;
        self.hello = None;
    }

    /// The transport ended. `None` when that is the expected end of a stream
    /// whose session already exited (or that already failed); otherwise the
    /// distinct transport error, never a session exit.
    pub fn on_transport_closed(&mut self, reason: impl Into<String>) -> Option<StreamError> {
        if self.phase == StreamPhase::Ended {
            return None;
        }
        self.phase = StreamPhase::Ended;
        Some(StreamError::TransportClosed {
            reason: reason.into(),
        })
    }

    /// Decode one WebSocket binary message (exactly one frame) and admit it.
    pub fn on_message(&mut self, bytes: &[u8]) -> Result<Admitted, StreamError> {
        match EventDecoder::decode_message(bytes) {
            Ok(frame) => self.on_frame(frame),
            Err(e) => Err(self.fail(StreamError::Decode(e))),
        }
    }

    /// Admit one decoded frame. An error ends the connection
    /// ([`StreamPhase::Ended`]).
    pub fn on_frame(&mut self, frame: EventFrame) -> Result<Admitted, StreamError> {
        match self.admit(frame) {
            Ok(admitted) => Ok(admitted),
            Err(e) => Err(self.fail(e)),
        }
    }

    fn fail(&mut self, e: StreamError) -> StreamError {
        self.phase = StreamPhase::Ended;
        e
    }

    fn admit(&mut self, frame: EventFrame) -> Result<Admitted, StreamError> {
        match (self.phase, frame) {
            (StreamPhase::Ended, frame) => Err(StreamError::UnexpectedFrame {
                kind: frame.kind(),
                phase: StreamPhase::Ended,
            }),
            (StreamPhase::AwaitingHello, EventFrame::Hello(hello)) => {
                let (proto_min, proto_max) = hello.version_range();
                if !(proto_min..=proto_max).contains(&PROTO_VERSION) {
                    return Err(StreamError::VersionMismatch {
                        server: hello.server,
                        server_proto: hello.proto,
                        client_proto: PROTO_VERSION,
                    });
                }
                self.phase = match self.kind {
                    StreamKind::Attach { .. } => StreamPhase::AwaitingSnapshot,
                    StreamKind::Events | StreamKind::Views => StreamPhase::Live,
                };
                self.hello = Some(hello.clone());
                Ok(Admitted::Deliver(EventFrame::Hello(hello)))
            }
            (_, EventFrame::Unknown { tag, len }) => {
                Ok(Admitted::Discard(Discarded::UnknownFrame { tag, len }))
            }
            (StreamPhase::AwaitingHello, frame) => Err(StreamError::MissingHello {
                first: frame.kind(),
            }),
            (_, EventFrame::Hello(_)) => Err(StreamError::DuplicateHello),
            (phase, frame) => match &self.kind {
                StreamKind::Events => Self::admit_observer(phase, frame),
                StreamKind::Views => Self::admit_views(phase, frame),
                StreamKind::Attach { .. } => self.admit_pane(phase, frame),
            },
        }
    }

    fn admit_views(phase: StreamPhase, frame: EventFrame) -> Result<Admitted, StreamError> {
        match frame {
            EventFrame::ViewSnapshot { .. }
            | EventFrame::ViewDelta { .. }
            | EventFrame::ViewGone { .. } => Ok(Admitted::Deliver(frame)),
            frame => Err(StreamError::UnexpectedFrame {
                kind: frame.kind(),
                phase,
            }),
        }
    }

    fn admit_observer(phase: StreamPhase, frame: EventFrame) -> Result<Admitted, StreamError> {
        match frame {
            EventFrame::PaneSnapshot { .. }
            | EventFrame::PaneDelta { .. }
            | EventFrame::InputAck { .. }
            | EventFrame::ViewSnapshot { .. }
            | EventFrame::ViewDelta { .. }
            | EventFrame::ViewGone { .. } => Err(StreamError::UnexpectedFrame {
                kind: frame.kind(),
                phase,
            }),
            // Observer lag means lost observer frames; the consumer re-lists.
            // There is no screen to resnapshot.
            frame => Ok(Admitted::Deliver(frame)),
        }
    }

    fn admit_pane(
        &mut self,
        phase: StreamPhase,
        frame: EventFrame,
    ) -> Result<Admitted, StreamError> {
        if let Some(got) = frame.session_id() {
            self.check_session(got)?;
        }
        match frame {
            EventFrame::PaneSnapshot {
                seq, rows, cols, ..
            } => {
                if !geometry_in_range(rows, cols) {
                    return Err(StreamError::InvalidGeometry { rows, cols });
                }
                // A snapshot is always a valid baseline, even one behind the
                // last: a restarted daemon may number afresh.
                self.baseline = Some(seq);
                self.phase = StreamPhase::Live;
                Ok(Admitted::Deliver(frame))
            }
            EventFrame::PaneDelta { seq, .. } => match phase {
                StreamPhase::AwaitingResnapshot => {
                    Ok(Admitted::Discard(Discarded::AwaitingResnapshot { seq }))
                }
                StreamPhase::Live => {
                    let baseline = self.baseline.unwrap_or_default();
                    if seq <= baseline {
                        return Ok(Admitted::Discard(Discarded::StaleDelta { seq, baseline }));
                    }
                    let expected = baseline.saturating_add(1);
                    if seq != expected {
                        return Err(StreamError::SequenceGap { expected, got: seq });
                    }
                    self.baseline = Some(seq);
                    Ok(Admitted::Deliver(frame))
                }
                phase => Err(StreamError::UnexpectedFrame {
                    kind: "delta",
                    phase,
                }),
            },
            EventFrame::SessionExit { .. } => {
                self.phase = StreamPhase::Ended;
                Ok(Admitted::Deliver(frame))
            }
            EventFrame::Lagged { .. } => {
                self.phase = StreamPhase::AwaitingResnapshot;
                Ok(Admitted::Deliver(frame))
            }
            EventFrame::InputAck { .. } if phase == StreamPhase::Live => {
                Ok(Admitted::Deliver(frame))
            }
            frame => Err(StreamError::UnexpectedFrame {
                kind: frame.kind(),
                phase,
            }),
        }
    }

    fn check_session(&self, got: &str) -> Result<(), StreamError> {
        match &self.kind {
            StreamKind::Attach { session } if session != got => Err(StreamError::SessionMismatch {
                expected: session.clone(),
                got: got.to_owned(),
            }),
            _ => Ok(()),
        }
    }
}

/// Whether a snapshot's geometry is one a client may allocate.
fn geometry_in_range(rows: u16, cols: u16) -> bool {
    (1..=MAX_PTY_ROWS).contains(&rows) && (1..=MAX_PTY_COLS).contains(&cols)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::Scope;
    use crate::control_wire::{LeaseEventKind, PairingState};

    fn hello() -> EventFrame {
        EventFrame::Hello(Hello {
            proto: PROTO_VERSION,
            proto_min: PROTO_VERSION,
            proto_max: PROTO_VERSION,
            server: "test".into(),
            scopes: vec![Scope::Read],
            features: vec!["feat-a".into()],
            limits: Box::default(),
        })
    }

    fn snap(session: &str, seq: u64) -> EventFrame {
        EventFrame::PaneSnapshot {
            session: session.into(),
            seq,
            cols: 80,
            rows: 24,
            bytes: b"screen".to_vec(),
        }
    }

    fn delta(session: &str, seq: u64) -> EventFrame {
        EventFrame::PaneDelta {
            session: session.into(),
            seq,
            bytes: b"x".to_vec(),
        }
    }

    fn exit(session: &str) -> EventFrame {
        EventFrame::SessionExit {
            session: session.into(),
            code: Some(0),
        }
    }

    fn live_attach(seq: u64) -> StreamState {
        let mut s = StreamState::attach("s1");
        assert!(matches!(s.on_frame(hello()), Ok(Admitted::Deliver(_))));
        assert_eq!(s.phase(), StreamPhase::AwaitingSnapshot);
        assert_eq!(
            s.on_frame(snap("s1", seq)),
            Ok(Admitted::Deliver(snap("s1", seq)))
        );
        assert_eq!(s.phase(), StreamPhase::Live);
        s
    }

    fn snap_geometry(rows: u16, cols: u16) -> EventFrame {
        EventFrame::PaneSnapshot {
            session: "s1".into(),
            seq: 1,
            cols,
            rows,
            bytes: Vec::new(),
        }
    }

    #[test]
    fn snapshot_geometry_outside_the_pty_limits_is_a_typed_fatal_error() {
        // Table: (rows, cols, admitted).
        for (rows, cols, ok) in [
            (24, 80, true),
            (1, 1, true),
            (MAX_PTY_ROWS, MAX_PTY_COLS, true),
            (0, 80, false),
            (24, 0, false),
            (MAX_PTY_ROWS + 1, 80, false),
            (24, MAX_PTY_COLS + 1, false),
            (u16::MAX, u16::MAX, false),
        ] {
            let mut s = StreamState::attach("s1");
            assert!(matches!(s.on_frame(hello()), Ok(Admitted::Deliver(_))));
            let got = s.on_frame(snap_geometry(rows, cols));
            if ok {
                assert!(matches!(got, Ok(Admitted::Deliver(_))), "{rows}x{cols}");
                assert_eq!(s.phase(), StreamPhase::Live);
            } else {
                let err = got.unwrap_err();
                assert_eq!(err, StreamError::InvalidGeometry { rows, cols });
                assert!(!err.reconnects(), "the same daemon would repeat it");
                assert!(err.to_string().contains("geometry"), "{err}");
                // The stream failed and no baseline was taken.
                assert_eq!(s.phase(), StreamPhase::Ended);
                assert_eq!(s.last_seq(), None);
            }
        }
    }

    #[test]
    fn constructors_and_accessors() {
        let s = StreamState::events();
        assert_eq!(s.kind(), &StreamKind::Events);
        assert_eq!(s.phase(), StreamPhase::AwaitingHello);
        assert!(s.hello().is_none());
        assert!(!s.supports("feat-a"));
        assert_eq!(s.last_seq(), None);
        let s = StreamState::attach("s1");
        assert_eq!(
            s.kind(),
            &StreamKind::Attach {
                session: "s1".into()
            }
        );
    }

    #[test]
    fn hello_first_is_required() {
        for first in [
            snap("s1", 1),
            delta("s1", 1),
            exit("s1"),
            EventFrame::Sessions,
            EventFrame::Lagged { missed: 1 },
        ] {
            let kind = first.kind();
            let mut s = StreamState::attach("s1");
            assert_eq!(
                s.on_frame(first.clone()),
                Err(StreamError::MissingHello { first: kind })
            );
            assert_eq!(s.phase(), StreamPhase::Ended);
            let mut e = StreamState::events();
            assert_eq!(
                e.on_frame(first),
                Err(StreamError::MissingHello { first: kind })
            );
        }
    }

    #[test]
    fn hello_is_recorded_and_features_are_queryable() {
        let mut s = StreamState::events();
        assert_eq!(s.on_frame(hello()), Ok(Admitted::Deliver(hello())));
        assert_eq!(s.phase(), StreamPhase::Live);
        assert_eq!(s.hello().unwrap().server, "test");
        assert!(s.supports("feat-a"));
        assert!(!s.supports("feat-b"));
    }

    #[test]
    fn unknown_frames_are_discarded_on_every_stream_and_stream_continues() {
        let mut streams = [
            StreamState::attach("s1"),
            StreamState::events(),
            StreamState::views(),
        ];
        for state in &mut streams {
            assert!(matches!(state.on_frame(hello()), Ok(Admitted::Deliver(_))));
            assert_eq!(
                state.on_frame(EventFrame::Unknown { tag: 200, len: 3 }),
                Ok(Admitted::Discard(Discarded::UnknownFrame {
                    tag: 200,
                    len: 3
                }))
            );
            assert_eq!(
                state.phase(),
                match state.kind() {
                    StreamKind::Attach { .. } => StreamPhase::AwaitingSnapshot,
                    StreamKind::Events | StreamKind::Views => StreamPhase::Live,
                }
            );
        }
    }

    #[test]
    fn hello_accepts_protocol_ranges_and_legacy_single_versions() {
        let mut ranged = match hello() {
            EventFrame::Hello(hello) => hello,
            _ => unreachable!(),
        };
        ranged.proto = PROTO_VERSION + 2;
        ranged.proto_min = PROTO_VERSION;
        ranged.proto_max = PROTO_VERSION + 2;
        let mut state = StreamState::events();
        assert!(state.on_frame(EventFrame::Hello(ranged)).is_ok());

        let mut legacy = match hello() {
            EventFrame::Hello(hello) => hello,
            _ => unreachable!(),
        };
        // A legacy daemon advertises no range: `proto` alone is its version.
        legacy.proto = PROTO_VERSION + 1;
        legacy.proto_min = 0;
        legacy.proto_max = 0;
        let mut state = StreamState::events();
        assert!(matches!(
            state.on_frame(EventFrame::Hello(legacy)),
            Err(StreamError::VersionMismatch { .. })
        ));
    }

    #[test]
    fn version_mismatch_is_its_own_error() {
        let mut s = StreamState::attach("s1");
        let err = s
            .on_frame(EventFrame::Hello(Hello {
                proto: PROTO_VERSION + 1,
                proto_min: PROTO_VERSION + 1,
                proto_max: PROTO_VERSION + 1,
                server: "future".into(),
                scopes: vec![],
                features: vec![],
                limits: Box::default(),
            }))
            .unwrap_err();
        assert_eq!(
            err,
            StreamError::VersionMismatch {
                server: "future".into(),
                server_proto: PROTO_VERSION + 1,
                client_proto: PROTO_VERSION,
            }
        );
        assert!(!err.reconnects());
        assert!(err.to_string().contains("restart the daemon"));
        assert_eq!(s.phase(), StreamPhase::Ended);
    }

    #[test]
    fn duplicate_hello_is_rejected() {
        let mut s = live_attach(1);
        assert_eq!(s.on_frame(hello()), Err(StreamError::DuplicateHello));
        let mut e = StreamState::events();
        e.on_frame(hello()).unwrap();
        assert_eq!(e.on_frame(hello()), Err(StreamError::DuplicateHello));
    }

    #[test]
    fn decode_errors_are_distinct_from_transport_and_exit() {
        let mut s = StreamState::attach("s1");
        let err = s.on_message(&[]).unwrap_err();
        assert_eq!(err, StreamError::Decode(WireError::EmptyMessage));
        assert!(!err.reconnects());
        assert_eq!(s.phase(), StreamPhase::Ended);
        let mut s = StreamState::attach("s1");
        assert_eq!(
            s.on_message(&[42, 0, 0, 0, 0]),
            Ok(Admitted::Discard(Discarded::UnknownFrame {
                tag: 42,
                len: 0
            }))
        );
    }

    #[test]
    fn on_message_decodes_and_admits() {
        let mut s = StreamState::attach("s1");
        assert_eq!(
            s.on_message(&hello().encode()),
            Ok(Admitted::Deliver(hello()))
        );
    }

    #[test]
    fn transport_close_is_not_a_session_exit() {
        let mut s = live_attach(3);
        let err = s.on_transport_closed("eof").unwrap();
        assert_eq!(
            err,
            StreamError::TransportClosed {
                reason: "eof".into()
            }
        );
        assert!(err.reconnects());
        assert_eq!(s.phase(), StreamPhase::Ended);
        // A second close on an ended stream is not a new error.
        assert_eq!(s.on_transport_closed("again"), None);
    }

    #[test]
    fn close_after_exit_is_clean() {
        let mut s = live_attach(3);
        assert_eq!(s.on_frame(exit("s1")), Ok(Admitted::Deliver(exit("s1"))));
        assert_eq!(s.phase(), StreamPhase::Ended);
        assert_eq!(s.on_transport_closed("eof"), None);
    }

    #[test]
    fn nothing_is_accepted_after_the_end() {
        let mut s = live_attach(3);
        s.on_frame(exit("s1")).unwrap();
        assert_eq!(
            s.on_frame(delta("s1", 4)),
            Err(StreamError::UnexpectedFrame {
                kind: "delta",
                phase: StreamPhase::Ended
            })
        );
    }

    #[test]
    fn deltas_follow_the_snapshot_and_stale_ones_are_discarded() {
        let mut s = live_attach(10);
        assert_eq!(s.last_seq(), Some(10));
        assert_eq!(
            s.on_frame(delta("s1", 10)),
            Ok(Admitted::Discard(Discarded::StaleDelta {
                seq: 10,
                baseline: 10
            }))
        );
        assert_eq!(
            s.on_frame(delta("s1", 3)),
            Ok(Admitted::Discard(Discarded::StaleDelta {
                seq: 3,
                baseline: 10
            }))
        );
        assert_eq!(
            s.on_frame(delta("s1", 11)),
            Ok(Admitted::Deliver(delta("s1", 11)))
        );
        assert_eq!(
            s.on_frame(delta("s1", 12)),
            Ok(Admitted::Deliver(delta("s1", 12)))
        );
        assert_eq!(s.last_seq(), Some(12));
        assert_eq!(s.phase(), StreamPhase::Live);
    }

    #[test]
    fn a_gap_is_a_reconnectable_error() {
        let mut s = live_attach(10);
        let err = s.on_frame(delta("s1", 13)).unwrap_err();
        assert_eq!(
            err,
            StreamError::SequenceGap {
                expected: 11,
                got: 13
            }
        );
        assert!(err.reconnects());
    }

    #[test]
    fn a_delta_before_any_snapshot_is_unexpected() {
        let mut s = StreamState::attach("s1");
        s.on_frame(hello()).unwrap();
        assert_eq!(
            s.on_frame(delta("s1", 1)),
            Err(StreamError::UnexpectedFrame {
                kind: "delta",
                phase: StreamPhase::AwaitingSnapshot
            })
        );
    }

    #[test]
    fn a_resnapshot_moves_the_baseline_either_way() {
        let mut s = live_attach(10);
        s.on_frame(snap("s1", 50)).unwrap();
        assert_eq!(
            s.on_frame(delta("s1", 49)),
            Ok(Admitted::Discard(Discarded::StaleDelta {
                seq: 49,
                baseline: 50
            }))
        );
        // A restarted daemon may number from zero again.
        s.on_frame(snap("s1", 2)).unwrap();
        assert_eq!(
            s.on_frame(delta("s1", 3)),
            Ok(Admitted::Deliver(delta("s1", 3)))
        );
    }

    #[test]
    fn lagged_awaits_a_resnapshot() {
        let mut s = live_attach(10);
        let lagged = EventFrame::Lagged { missed: 7 };
        assert_eq!(s.on_frame(lagged.clone()), Ok(Admitted::Deliver(lagged)));
        assert_eq!(s.phase(), StreamPhase::AwaitingResnapshot);
        assert_eq!(
            s.on_frame(delta("s1", 18)),
            Ok(Admitted::Discard(Discarded::AwaitingResnapshot { seq: 18 }))
        );
        s.on_frame(snap("s1", 20)).unwrap();
        assert_eq!(s.phase(), StreamPhase::Live);
        assert_eq!(
            s.on_frame(delta("s1", 21)),
            Ok(Admitted::Deliver(delta("s1", 21)))
        );
    }

    #[test]
    fn exit_is_accepted_while_awaiting_a_snapshot() {
        let mut s = StreamState::attach("s1");
        s.on_frame(hello()).unwrap();
        assert_eq!(s.on_frame(exit("s1")), Ok(Admitted::Deliver(exit("s1"))));
        assert_eq!(s.phase(), StreamPhase::Ended);
    }

    #[test]
    fn attach_rejects_frames_for_another_session() {
        let mut s = live_attach(1);
        assert_eq!(
            s.on_frame(delta("other", 2)),
            Err(StreamError::SessionMismatch {
                expected: "s1".into(),
                got: "other".into()
            })
        );
    }

    #[test]
    fn attach_rejects_observer_vocabulary() {
        for frame in [
            EventFrame::Sessions,
            EventFrame::Activity { json: "{}".into() },
            EventFrame::Pairing {
                pairing_id: "p".into(),
                label: "l".into(),
                scope: "read".into(),
                state: PairingState::Requested,
            },
        ] {
            let mut s = live_attach(1);
            let kind = frame.kind();
            assert_eq!(
                s.on_frame(frame),
                Err(StreamError::UnexpectedFrame {
                    kind,
                    phase: StreamPhase::Live
                })
            );
        }
        // A lease frame names a session, so identity is checked first.
        let mut s = live_attach(1);
        assert!(matches!(
            s.on_frame(EventFrame::Lease {
                session: "s1".into(),
                kind: LeaseEventKind::Opened,
                expires_at: None,
            }),
            Err(StreamError::UnexpectedFrame { kind: "lease", .. })
        ));
    }

    #[test]
    fn events_stream_delivers_observer_frames_and_rejects_pane_bytes() {
        let mut e = StreamState::events();
        e.on_frame(hello()).unwrap();
        for frame in [
            EventFrame::Sessions,
            EventFrame::Lagged { missed: 2 },
            exit("any"),
            EventFrame::Activity { json: "{}".into() },
        ] {
            assert_eq!(e.on_frame(frame.clone()), Ok(Admitted::Deliver(frame)));
            assert_eq!(e.phase(), StreamPhase::Live);
        }
        assert_eq!(
            e.on_frame(snap("s1", 1)),
            Err(StreamError::UnexpectedFrame {
                kind: "snapshot",
                phase: StreamPhase::Live
            })
        );
        let mut e = StreamState::events();
        e.on_frame(hello()).unwrap();
        assert!(matches!(
            e.on_frame(delta("s1", 1)),
            Err(StreamError::UnexpectedFrame { kind: "delta", .. })
        ));
    }

    fn view_frames() -> [EventFrame; 3] {
        [
            EventFrame::ViewSnapshot {
                topic: "sessions".into(),
                epoch: 1,
                incarnation: 1,
                rev: 1,
                schema: 1,
                stale: false,
                stale_since_ms: None,
                body: "{}".into(),
            },
            EventFrame::ViewDelta {
                topic: "sessions".into(),
                epoch: 1,
                incarnation: 1,
                base_rev: 1,
                rev: 2,
                body: "{}".into(),
            },
            EventFrame::ViewGone {
                topic: "sessions".into(),
                epoch: 1,
                incarnation: 1,
            },
        ]
    }

    #[test]
    fn views_stream_delivers_view_frames_and_rejects_everything_else() {
        let mut v = StreamState::views();
        assert_eq!(v.kind(), &StreamKind::Views);
        v.on_frame(hello()).unwrap();
        assert_eq!(v.phase(), StreamPhase::Live);
        for frame in view_frames() {
            assert_eq!(v.on_frame(frame.clone()), Ok(Admitted::Deliver(frame)));
        }
        for bad in [
            snap("s1", 1),
            delta("s1", 1),
            EventFrame::Sessions,
            EventFrame::Lagged { missed: 1 },
        ] {
            let mut v = StreamState::views();
            v.on_frame(hello()).unwrap();
            assert!(matches!(
                v.on_frame(bad),
                Err(StreamError::UnexpectedFrame { .. })
            ));
        }
    }

    #[test]
    fn view_frames_never_appear_on_the_events_or_attach_streams() {
        for frame in view_frames() {
            let mut e = StreamState::events();
            e.on_frame(hello()).unwrap();
            assert!(matches!(
                e.on_frame(frame.clone()),
                Err(StreamError::UnexpectedFrame { .. })
            ));
            let mut a = live_attach(1);
            assert!(matches!(
                a.on_frame(frame),
                Err(StreamError::UnexpectedFrame { .. })
            ));
        }
    }

    #[test]
    fn reconnect_resets_the_greeting_and_keeps_the_baseline() {
        let mut s = live_attach(10);
        s.on_frame(delta("s1", 11)).unwrap();
        s.on_transport_closed("reset").unwrap();
        s.reconnect();
        assert_eq!(s.phase(), StreamPhase::AwaitingHello);
        assert!(s.hello().is_none());
        assert_eq!(s.last_seq(), Some(11));
        assert_eq!(
            s.on_frame(delta("s1", 12)),
            Err(StreamError::MissingHello { first: "delta" })
        );
        s.reconnect();
        s.on_frame(hello()).unwrap();
        s.on_frame(snap("s1", 20)).unwrap();
        assert_eq!(
            s.on_frame(delta("s1", 20)),
            Ok(Admitted::Discard(Discarded::StaleDelta {
                seq: 20,
                baseline: 20
            }))
        );
        assert_eq!(
            s.on_frame(delta("s1", 21)),
            Ok(Admitted::Deliver(delta("s1", 21)))
        );
    }

    #[test]
    fn every_error_displays_its_cause() {
        let cases = [
            (StreamError::MissingHello { first: "delta" }, "delta frame"),
            (StreamError::DuplicateHello, "second Hello"),
            (StreamError::Decode(WireError::UnknownTag(200)), "tag 200"),
            (
                StreamError::TransportClosed {
                    reason: "eof".into(),
                },
                "closed: eof",
            ),
            (
                StreamError::UnexpectedFrame {
                    kind: "delta",
                    phase: StreamPhase::AwaitingResnapshot,
                },
                "awaiting resnapshot",
            ),
            (
                StreamError::UnexpectedFrame {
                    kind: "delta",
                    phase: StreamPhase::AwaitingHello,
                },
                "awaiting hello",
            ),
            (
                StreamError::UnexpectedFrame {
                    kind: "delta",
                    phase: StreamPhase::AwaitingSnapshot,
                },
                "awaiting snapshot",
            ),
            (
                StreamError::UnexpectedFrame {
                    kind: "delta",
                    phase: StreamPhase::Live,
                },
                "is live",
            ),
            (
                StreamError::UnexpectedFrame {
                    kind: "delta",
                    phase: StreamPhase::Ended,
                },
                "ended",
            ),
            (
                StreamError::SessionMismatch {
                    expected: "a".into(),
                    got: "b".into(),
                },
                "\"b\"",
            ),
            (
                StreamError::SequenceGap {
                    expected: 2,
                    got: 5,
                },
                "expected 2",
            ),
        ];
        for (err, needle) in cases {
            let text = err.to_string();
            assert!(text.contains(needle), "{text:?} lacks {needle:?}");
            let _: &dyn std::error::Error = &err;
        }
    }

    /// The published binary contract: `docs/api/fixtures/control-wire-v1/`.
    /// Regenerate with `THEGN_UPDATE_SNAPSHOTS=1 cargo test -p thegn-proto
    /// wire_fixtures`, review the diff, and bump `PROTO_VERSION` or add a
    /// `Hello` feature in the same change when an existing frame's bytes move.
    mod wire_fixtures {
        use super::*;
        use std::collections::BTreeSet;
        use std::path::PathBuf;

        const README: &str = "README.md";

        fn dir() -> PathBuf {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../docs/api/fixtures/control-wire-v1")
        }

        fn updating() -> bool {
            std::env::var_os("THEGN_UPDATE_SNAPSHOTS").is_some()
        }

        /// Exhaustive on purpose: a new [`EventFrame`] variant fails to
        /// compile here until it gets a fixture.
        fn variant(frame: &EventFrame) -> usize {
            match frame {
                EventFrame::Hello(_) => 0,
                EventFrame::PaneSnapshot { .. } => 1,
                EventFrame::PaneDelta { .. } => 2,
                EventFrame::Activity { .. } => 3,
                EventFrame::Lease { .. } => 4,
                EventFrame::Pairing { .. } => 5,
                EventFrame::Sessions => 6,
                EventFrame::SessionExit { .. } => 7,
                EventFrame::Lagged { .. } => 8,
                EventFrame::ViewSnapshot { .. } => 10,
                EventFrame::ViewDelta { .. } => 11,
                EventFrame::ViewGone { .. } => 12,
                EventFrame::InputAck { .. } => 9,
                EventFrame::Notice { .. } => 13,
                EventFrame::SessionModel(_) => 14,
                EventFrame::LayoutDelta(_) => 15,
                EventFrame::FocusChanged(_) => 16,
                // Decode-only catch-all: no valid fixture, outside the range.
                EventFrame::Unknown { .. } => 17,
            }
        }
        const VARIANTS: usize = 17;

        fn frames() -> Vec<(&'static str, EventFrame)> {
            vec![
                (
                    "hello.bin",
                    EventFrame::Hello(Hello {
                        proto: PROTO_VERSION,
                        proto_min: 0,
                        proto_max: 0,
                        server: "fixture-host thegn 0.1.0".into(),
                        scopes: vec![Scope::Read, Scope::Write],
                        features: vec![],
                        limits: Box::default(),
                    }),
                ),
                (
                    "hello-features.bin",
                    EventFrame::Hello(Hello {
                        proto: PROTO_VERSION,
                        proto_min: 0,
                        proto_max: 0,
                        server: "fixture-host thegn 0.1.0".into(),
                        scopes: vec![Scope::Read],
                        features: vec!["example-feature".into()],
                        limits: Box::default(),
                    }),
                ),
                (
                    "snapshot.bin",
                    EventFrame::PaneSnapshot {
                        session: "s1".into(),
                        seq: 10,
                        cols: 80,
                        rows: 24,
                        bytes: b"\x1b[2J\x1b[Hhello".to_vec(),
                    },
                ),
                (
                    "delta.bin",
                    EventFrame::PaneDelta {
                        session: "s1".into(),
                        seq: 11,
                        bytes: vec![b'o', b'k', 0x00, 0xff, 0x1b, b'[', b'm'],
                    },
                ),
                (
                    "activity.bin",
                    EventFrame::Activity {
                        json: r#"{"kind":"agent_idle","session":"s1"}"#.into(),
                    },
                ),
                (
                    "lease.bin",
                    EventFrame::Lease {
                        session: "s1".into(),
                        kind: LeaseEventKind::Opened,
                        expires_at: Some(1_700_000_000_000),
                    },
                ),
                (
                    "pairing.bin",
                    EventFrame::Pairing {
                        pairing_id: "p1".into(),
                        label: "phone".into(),
                        scope: "read".into(),
                        state: PairingState::Approved,
                    },
                ),
                ("sessions.bin", EventFrame::Sessions),
                (
                    "exit.bin",
                    EventFrame::SessionExit {
                        session: "s1".into(),
                        code: Some(0),
                    },
                ),
                ("lagged.bin", EventFrame::Lagged { missed: 3 }),
                (
                    "view-snapshot.bin",
                    EventFrame::ViewSnapshot {
                        topic: "panel:%2Fhome%2Fu%2Fw".into(),
                        epoch: 1_700_000_000_123,
                        incarnation: 4,
                        rev: 7,
                        schema: 1,
                        stale: false,
                        stale_since_ms: None,
                        body: r#"{"worktree":"/home/u/w","git":{"state":"ready","value":{"files":[{"path":"a.rs","code":" M"}],"truncated":false}},"pr":{"state":"not_configured"},"ci":{"state":"unavailable","value":{"detail":"no provider"}},"truncated":false}"#.into(),
                    },
                ),
                (
                    "view-snapshot-stale.bin",
                    EventFrame::ViewSnapshot {
                        topic: "sessions".into(),
                        epoch: 1_700_000_000_123,
                        incarnation: 5,
                        rev: 0,
                        schema: 1,
                        stale: true,
                        stale_since_ms: None,
                        body: r#"{"sessions":[],"truncated":false}"#.into(),
                    },
                ),
                (
                    "view-delta.bin",
                    EventFrame::ViewDelta {
                        topic: "status".into(),
                        epoch: 1_700_000_000_123,
                        incarnation: 2,
                        base_rev: 7,
                        rev: 8,
                        body: r#"{"daemon_version":"0.1.0","session_count":2,"truncated":false}"#.into(),
                    },
                ),
                (
                    "view-gone.bin",
                    EventFrame::ViewGone {
                        topic: "panel:%2Fhome%2Fu%2Fw".into(),
                        epoch: 1_700_000_000_123,
                        incarnation: 4,
                    },
                ),
                // Appended last so the indexes the skew cases use stay put. A
                // daemon that advertises a protocol range; `hello.bin` stays the
                // legacy single-version greeting, whose bytes never changed.
                (
                    "hello-ranged.bin",
                    EventFrame::Hello(Hello {
                        proto: PROTO_VERSION,
                        proto_min: PROTO_VERSION,
                        proto_max: PROTO_VERSION + 1,
                        server: "fixture-host thegn 0.1.0".into(),
                        scopes: vec![Scope::Read],
                        features: vec![],
                        limits: Box::default(),
                    }),
                ),
                // Appended last so every previously published fixture index
                // remains stable.
                ("input-ack.bin", EventFrame::InputAck { seq: 42 }),
                (
                    "session-model.bin",
                    EventFrame::SessionModel(crate::control_wire::SessionModel {
                        session_id: "s1".into(),
                        revision: 3,
                        model: serde_json::json!({"tabs": []}),
                    }),
                ),
                (
                    "layout-delta.bin",
                    EventFrame::LayoutDelta(crate::control_wire::LayoutDelta {
                        session_id: "s1".into(),
                        base_revision: 3,
                        revision: 4,
                        operations: vec![serde_json::json!({"op": "focus", "pane": 2})],
                    }),
                ),
                (
                    "focus-changed.bin",
                    EventFrame::FocusChanged(crate::control_wire::FocusChanged {
                        session_id: "s1".into(),
                        pane: Some(2),
                    }),
                ),
                (
                    "notice.bin",
                    EventFrame::Notice {
                        kind: crate::control_wire::NoticeKind::Dispatch,
                        json: r#"{"id":"d1"}"#.into(),
                    },
                ),
            ]
        }

        fn concat(frames: &[EventFrame]) -> Vec<u8> {
            frames.iter().flat_map(EventFrame::encode).collect()
        }

        /// Skew cases: bytes a client must reject (or discard) correctly.
        fn skew() -> Vec<(&'static str, Vec<u8>)> {
            let mut unknown = vec![200u8];
            unknown.extend_from_slice(&2u32.to_be_bytes());
            unknown.extend_from_slice(b"{}");
            let full = frames()[2].1.encode();
            let truncated = full[..full.len() - 4].to_vec();
            vec![
                ("skew-unknown-tag.bin", unknown),
                ("skew-truncated.bin", truncated),
                (
                    "skew-missing-hello.stream",
                    concat(&[frames()[2].1.clone(), frames()[3].1.clone()]),
                ),
                (
                    "skew-stale-delta.stream",
                    concat(&[
                        frames()[0].1.clone(),
                        frames()[2].1.clone(),
                        EventFrame::PaneDelta {
                            session: "s1".into(),
                            seq: 10,
                            bytes: b"stale".to_vec(),
                        },
                        frames()[3].1.clone(),
                    ]),
                ),
            ]
        }

        fn check(name: &str, bytes: &[u8]) -> Vec<u8> {
            let path = dir().join(name);
            if updating() {
                std::fs::create_dir_all(dir()).unwrap();
                std::fs::write(&path, bytes).unwrap();
            }
            let on_disk = std::fs::read(&path).unwrap_or_else(|e| {
                panic!(
                    "missing fixture {} ({e}) — regenerate with THEGN_UPDATE_SNAPSHOTS=1",
                    path.display()
                )
            });
            assert_eq!(
                on_disk, bytes,
                "{name}: encoded bytes drifted from the published fixture. If the change is \
                 intended, regenerate (THEGN_UPDATE_SNAPSHOTS=1) and bump PROTO_VERSION or add \
                 a Hello feature in the same change"
            );
            on_disk
        }

        fn replay(bytes: &[u8], mut state: StreamState) -> Vec<Result<Admitted, StreamError>> {
            let mut decoder = EventDecoder::new();
            decoder.push(bytes);
            let mut out = Vec::new();
            for frame in decoder.drain().unwrap() {
                let verdict = state.on_frame(frame);
                let failed = verdict.is_err();
                out.push(verdict);
                if failed {
                    break;
                }
            }
            out
        }

        #[test]
        fn every_valid_fixture_decodes_and_reencodes_byte_identically() {
            let mut covered = BTreeSet::new();
            for (name, frame) in frames() {
                let on_disk = check(name, &frame.encode());
                let decoded = EventDecoder::decode_message(&on_disk).unwrap();
                assert_eq!(decoded, frame, "{name}");
                assert_eq!(decoded.encode(), on_disk, "{name}");
                covered.insert(variant(&frame));
            }
            assert_eq!(covered, (0..VARIANTS).collect::<BTreeSet<_>>());
        }

        #[test]
        fn skew_fixtures_fail_or_discard_as_published() {
            for (name, bytes) in skew() {
                check(name, &bytes);
            }
            let read = |name: &str| std::fs::read(dir().join(name)).unwrap();

            assert_eq!(
                EventDecoder::decode_message(&read("skew-unknown-tag.bin")),
                Ok(EventFrame::Unknown { tag: 200, len: 2 })
            );
            assert_eq!(
                StreamState::attach("s1").on_message(&read("skew-unknown-tag.bin")),
                Ok(Admitted::Discard(Discarded::UnknownFrame {
                    tag: 200,
                    len: 2
                }))
            );

            let truncated = read("skew-truncated.bin");
            assert!(matches!(
                EventDecoder::decode_message(&truncated),
                Err(WireError::TruncatedFrame { .. })
            ));
            let mut streaming = EventDecoder::new();
            streaming.push(&truncated);
            assert_eq!(streaming.next_frame(), Ok(None), "a stream waits for more");

            assert_eq!(
                replay(
                    &read("skew-missing-hello.stream"),
                    StreamState::attach("s1")
                ),
                vec![Err(StreamError::MissingHello { first: "snapshot" })]
            );

            let verdicts = replay(&read("skew-stale-delta.stream"), StreamState::attach("s1"));
            assert_eq!(verdicts.len(), 4);
            assert!(matches!(
                verdicts[0],
                Ok(Admitted::Deliver(EventFrame::Hello(_)))
            ));
            assert!(matches!(
                verdicts[1],
                Ok(Admitted::Deliver(EventFrame::PaneSnapshot { seq: 10, .. }))
            ));
            assert_eq!(
                verdicts[2],
                Ok(Admitted::Discard(Discarded::StaleDelta {
                    seq: 10,
                    baseline: 10
                }))
            );
            assert!(matches!(
                verdicts[3],
                Ok(Admitted::Deliver(EventFrame::PaneDelta { seq: 11, .. }))
            ));
        }

        #[test]
        fn the_fixture_directory_holds_only_published_files() {
            if updating() {
                // The writers run in parallel; this check is for the next run.
                return;
            }
            let mut expected: BTreeSet<String> = frames()
                .into_iter()
                .map(|(n, _)| n.to_string())
                .chain(skew().into_iter().map(|(n, _)| n.to_string()))
                .collect();
            expected.insert(README.into());
            let actual: BTreeSet<String> = std::fs::read_dir(dir())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(actual, expected);
        }
    }
}
