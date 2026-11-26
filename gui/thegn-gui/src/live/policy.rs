//! The live driver's decisions, as pure types: no futures, no clock, no
//! channels, so each is a table-driven test.
//!
//! - [`ConnTracker`] owns the connection state the app shows (connecting,
//!   connected, reconnecting with attempt and next retry, awaiting approval,
//!   rejected, incompatible daemon) and turns what the transport reports into
//!   the events to send, each state once.
//! - [`LagTracker`] follows a pane through a `Lagged` gap to its resync.
//! - [`Batch`] decides when a burst of pane frames has been parsed enough to
//!   publish.
//! - [`plan_reconcile`] decides, after a daemon restart, which panes to
//!   re-attach and which are gone.

use std::time::Duration;

use thegn_client::ClientError;
use thegn_client::platform::{AuthVerdict, TokenStanding, classify_auth_failure};
use thegn_ui_core::PaneId;
use web_time::Instant;

use crate::net::{ConnState, Fault, NetEvent};

/// What the transport told the tracker.
#[derive(Debug)]
pub enum ConnInput<'a> {
    /// The first attempt (or a fresh one after a stop) began.
    Opening,
    /// Opening the event feed failed; the next try is in `retry_in`.
    OpenFailed {
        error: &'a ClientError,
        retry_in: Duration,
    },
    /// The daemon greeted.
    Greeted,
    /// The feed dropped and the client is reconnecting.
    Reconnecting {
        attempt: u32,
        retry_in: Duration,
        cause: &'a ClientError,
    },
    /// The feed ended with an error (not a drop the client retries).
    Ended {
        error: &'a ClientError,
        retry_in: Duration,
    },
}

/// Owns the connection state. See the module docs.
#[derive(Debug, Default)]
pub struct ConnTracker {
    last: Option<ConnState>,
    /// Consecutive failures since the last greeting.
    attempts: u32,
    /// The daemon definitively refused the token: nothing more to try.
    rejected: bool,
    incompatible_noticed: bool,
    parked_noticed: bool,
}

/// The state an error puts the connection in, and whether retrying can help.
fn failure_state(e: &ClientError) -> ConnState {
    match e {
        ClientError::VersionMismatch {
            server,
            server_proto,
            client_proto,
        } => ConnState::Failed(format!(
            "incompatible daemon {server:?} (protocol {server_proto}, this client {client_proto}): restart the daemon or upgrade the client"
        )),
        // A WebSocket the daemon refused with a text frame before its greeting
        // (its admission limit, once the socket has upgraded): the library
        // keeps only the words, so the state says so and the loop backs off.
        ClientError::Refused(m) => {
            ConnState::Reconnecting(format!("the daemon refused the connection ({m}); retrying"))
        }
        // The daemon is at its stream or admission limit (HTTP 429 since the
        // envelope gained `rate_limited`; it was 413 or 503): it asked to be
        // tried again shortly, which is a wait, not a failure.
        other => match Fault::of(other) {
            Fault::RateLimited { retry_after } => ConnState::Reconnecting(format!(
                "the daemon is at its connection limit; retry in {}s",
                retry_after.as_secs().max(1)
            )),
            _ => ConnState::Failed(other.to_string()),
        },
    }
}

impl ConnTracker {
    /// Whether retrying is pointless (the token was refused for good).
    pub fn rejected(&self) -> bool {
        self.rejected
    }

    /// Consecutive failures since the last greeting.
    #[cfg(test)]
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    fn set(&mut self, s: ConnState, out: &mut Vec<NetEvent>) {
        if self.last.as_ref() != Some(&s) {
            self.last = Some(s.clone());
            out.push(NetEvent::Conn(s));
        }
    }

    /// Fold one observation in; returns the events to send, in order.
    pub fn observe(&mut self, input: ConnInput<'_>) -> Vec<NetEvent> {
        let mut out = Vec::new();
        match input {
            ConnInput::Opening => self.set(ConnState::Connecting, &mut out),
            ConnInput::Greeted => {
                self.attempts = 0;
                self.parked_noticed = false;
                self.incompatible_noticed = false;
                self.set(ConnState::Connected, &mut out);
            }
            ConnInput::Reconnecting {
                attempt,
                retry_in,
                cause,
            } => {
                self.attempts = attempt;
                self.set(
                    ConnState::Reconnecting(format!(
                        "attempt {attempt}, retry in {}s: {cause}",
                        retry_in.as_secs().max(1)
                    )),
                    &mut out,
                );
            }
            ConnInput::OpenFailed { error, retry_in } | ConnInput::Ended { error, retry_in } => {
                self.attempts += 1;
                match classify_auth_failure(error, TokenStanding::Approved) {
                    // Definitely refused: stop; retrying cannot help.
                    Some(AuthVerdict::Rejected) => {
                        self.rejected = true;
                        out.push(NetEvent::Unauthorized);
                        self.last = Some(ConnState::Failed("unauthorized".into()));
                    }
                    // Parked: keep the token and retry with backoff.
                    Some(AuthVerdict::AwaitingApproval) => {
                        if !self.parked_noticed {
                            self.parked_noticed = true;
                            out.push(NetEvent::AwaitingApproval);
                        }
                        self.last = Some(ConnState::AwaitingApproval);
                    }
                    None => {
                        let state = failure_state(error);
                        if matches!(error, ClientError::VersionMismatch { .. }) {
                            // Said once, not on every retry: the same daemon
                            // would say it again.
                            if !self.incompatible_noticed {
                                self.incompatible_noticed = true;
                                if let ConnState::Failed(m) = &state {
                                    out.push(NetEvent::Notice(m.clone()));
                                }
                            }
                        } else if matches!(state, ConnState::Reconnecting(_)) {
                            // Already worded as a wait (a rate limit).
                        } else if self.attempts > 1
                            && let ConnState::Failed(cause) = &state
                        {
                            // A daemon that stays down: show the attempt and when it retries.
                            let shown = ConnState::Reconnecting(format!(
                                "attempt {}, retry in {}s: {cause}",
                                self.attempts,
                                retry_in.as_secs().max(1)
                            ));
                            self.set(shown, &mut out);
                            return out;
                        }
                        self.set(state, &mut out);
                    }
                }
            }
        }
        out
    }
}

/// A pane's passage through a `Lagged` gap.
#[derive(Debug, Default)]
pub struct LagTracker {
    since: Option<Instant>,
}

/// How long to wait for the daemon's resnapshot after `Lagged` before the pane
/// is treated as failed (and re-attached).
pub const RESYNC_TIMEOUT: Duration = Duration::from_secs(5);

impl LagTracker {
    /// `missed` frames were dropped at `now`: the notice to show.
    pub fn on_lagged(&mut self, pane: PaneId, missed: u64, now: Instant) -> String {
        self.since.get_or_insert(now);
        format!("pane {pane}: missed {missed} output frames; resynchronising")
    }

    /// A snapshot arrived: the notice to show if it ended a gap.
    pub fn on_snapshot(&mut self, pane: PaneId) -> Option<String> {
        self.since.take().map(|_| format!("pane {pane}: resynced"))
    }

    /// Whether a gap is open.
    #[cfg(test)]
    pub fn lagging(&self) -> bool {
        self.since.is_some()
    }

    /// When an open gap gives up waiting for its snapshot.
    pub fn deadline(&self) -> Option<Instant> {
        self.since.map(|t| t + RESYNC_TIMEOUT)
    }
}

/// The earlier of two optional deadlines.
pub fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Frames parsed back to back before the result is published and the loop
/// yields to the other panes.
#[derive(Debug, Default)]
pub struct Batch {
    frames: u32,
    bytes: usize,
}

/// A batch ends after this many frames or bytes, whichever comes first, so a
/// flooding pane never starves the others nor delays its own first paint.
pub const BATCH_FRAMES: u32 = 64;
/// See [`BATCH_FRAMES`].
pub const BATCH_BYTES: usize = 256 * 1024;

impl Batch {
    /// Count one frame of `bytes`.
    pub fn add(&mut self, bytes: usize) {
        self.frames += 1;
        self.bytes += bytes;
    }

    /// Whether the batch is as big as it may get.
    pub fn full(&self) -> bool {
        self.frames >= BATCH_FRAMES || self.bytes >= BATCH_BYTES
    }

    /// Whether anything was added.
    pub fn is_empty(&self) -> bool {
        self.frames == 0
    }

    /// Start the next batch.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// A pane whose attach failed, as reconciliation sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedPane {
    /// The pane.
    pub pane: PaneId,
    /// Its session.
    pub session: String,
    /// Re-attaches already tried since it last worked.
    pub retries: u8,
}

/// Re-attaches tried before a pane is left failed.
pub const MAX_REATTACH: u8 = 3;

/// What to do with one failed pane after a roster refresh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The session is still there (a daemon restart resurrected it, or the
    /// failure was the transport): attach again.
    Reattach,
    /// The session is gone: say so instead of leaving a dead pane.
    Gone,
    /// Tried enough; leave the failure showing.
    GiveUp,
}

/// Decide each failed pane's fate against the daemon's current roster
/// (`(session id, exited)` pairs).
pub fn plan_reconcile(failed: &[FailedPane], roster: &[(String, bool)]) -> Vec<(PaneId, Verdict)> {
    failed
        .iter()
        .map(|f| {
            let verdict = match roster.iter().find(|(id, _)| *id == f.session) {
                None => Verdict::Gone,
                Some((_, true)) => Verdict::Gone,
                Some(_) if f.retries >= MAX_REATTACH => Verdict::GiveUp,
                Some(_) => Verdict::Reattach,
            };
            (f.pane, verdict)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(status: u16, code: Option<&str>) -> ClientError {
        ClientError::Http {
            status,
            code: code.map(str::to_owned),
            message: String::new(),
        }
    }

    fn states(evs: &[NetEvent]) -> Vec<String> {
        evs.iter()
            .map(|e| match e {
                NetEvent::Conn(s) => format!("conn:{}", s.label()),
                NetEvent::Unauthorized => "unauthorized".into(),
                NetEvent::AwaitingApproval => "awaiting".into(),
                NetEvent::Notice(_) => "notice".into(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn each_state_is_sent_once_in_a_connect_drop_reconnect_story() {
        let mut t = ConnTracker::default();
        let down = ClientError::Connect("refused".into());
        let mut seen = Vec::new();
        seen.extend(states(&t.observe(ConnInput::Opening)));
        seen.extend(states(&t.observe(ConnInput::Opening)));
        seen.extend(states(&t.observe(ConnInput::OpenFailed {
            error: &down,
            retry_in: Duration::from_secs(1),
        })));
        seen.extend(states(&t.observe(ConnInput::OpenFailed {
            error: &down,
            retry_in: Duration::from_secs(2),
        })));
        seen.extend(states(&t.observe(ConnInput::Greeted)));
        seen.extend(states(&t.observe(ConnInput::Greeted)));
        seen.extend(states(&t.observe(ConnInput::Reconnecting {
            attempt: 1,
            retry_in: Duration::from_secs(1),
            cause: &down,
        })));
        seen.extend(states(&t.observe(ConnInput::Greeted)));
        assert_eq!(
            seen,
            [
                "conn:connecting",
                "conn:offline",
                "conn:reconnecting",
                "conn:connected",
                "conn:reconnecting",
                "conn:connected"
            ],
            "{seen:?}"
        );
        assert_eq!(t.attempts(), 0, "a greeting clears the attempt count");
    }

    #[test]
    fn reconnecting_shows_the_attempt_and_the_next_retry() {
        let mut t = ConnTracker::default();
        let cause = ClientError::Transport("eof".into());
        let evs = t.observe(ConnInput::Reconnecting {
            attempt: 3,
            retry_in: Duration::from_secs(4),
            cause: &cause,
        });
        match &evs[0] {
            NetEvent::Conn(ConnState::Reconnecting(m)) => {
                assert!(
                    m.contains("attempt 3") && m.contains("retry in 4s") && m.contains("eof"),
                    "{m}"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_stream_budget_refusal_is_a_wait_not_a_failure_and_never_a_rejected_token() {
        for status in [429, 413, 503] {
            let code = if status == 429 {
                Some("rate_limited")
            } else {
                None
            };
            let mut t = ConnTracker::default();
            let evs = t.observe(ConnInput::OpenFailed {
                error: &http(status, code),
                retry_in: Duration::from_secs(2),
            });
            let [NetEvent::Conn(state)] = evs.as_slice() else {
                panic!("{status}: {evs:?}")
            };
            if status == 429 {
                assert_eq!(
                    state,
                    &ConnState::Reconnecting(
                        "the daemon is at its connection limit; retry in 1s".into()
                    )
                );
            } else {
                // Only a 429 (or the code) is the budget answer now: the old
                // statuses are ordinary failures again.
                assert!(matches!(state, ConnState::Failed(_)), "{status}: {state:?}");
            }
            assert!(
                !t.rejected(),
                "{status}: a budget refusal never discards the token"
            );
        }
    }

    #[test]
    fn a_text_frame_refusal_before_the_greeting_is_a_wait_with_its_words() {
        let mut t = ConnTracker::default();
        let evs = t.observe(ConnInput::OpenFailed {
            error: &ClientError::Refused("too many connections".into()),
            retry_in: Duration::from_secs(1),
        });
        let [NetEvent::Conn(ConnState::Reconnecting(m))] = evs.as_slice() else {
            panic!("{evs:?}")
        };
        assert!(
            m.contains("too many connections") && m.contains("retrying"),
            "{m}"
        );
        assert!(!t.rejected());
    }

    #[test]
    fn a_refused_token_stops_everything_and_a_parked_one_waits() {
        let mut t = ConnTracker::default();
        let evs = t.observe(ConnInput::OpenFailed {
            error: &http(401, Some("unauthorized")),
            retry_in: Duration::from_secs(1),
        });
        assert_eq!(states(&evs), ["unauthorized"]);
        assert!(t.rejected());
        let mut p = ConnTracker::default();
        let parked = http(401, Some("pending_approval"));
        assert_eq!(
            states(&p.observe(ConnInput::OpenFailed {
                error: &parked,
                retry_in: Duration::from_secs(1)
            })),
            ["awaiting"]
        );
        assert!(
            p.observe(ConnInput::OpenFailed {
                error: &parked,
                retry_in: Duration::from_secs(2)
            })
            .is_empty(),
            "said once"
        );
        assert!(!p.rejected());
        // Approval lifts it.
        assert_eq!(states(&p.observe(ConnInput::Greeted)), ["conn:connected"]);
    }

    #[test]
    fn an_incompatible_daemon_is_its_own_state_announced_once() {
        let mut t = ConnTracker::default();
        let e = ClientError::VersionMismatch {
            server: "box 0.2".into(),
            server_proto: 2,
            client_proto: 1,
        };
        let first = t.observe(ConnInput::OpenFailed {
            error: &e,
            retry_in: Duration::from_secs(10),
        });
        assert_eq!(states(&first), ["notice", "conn:offline"]);
        let NetEvent::Conn(ConnState::Failed(m)) = &first[1] else {
            panic!()
        };
        assert!(
            m.contains("incompatible")
                && m.contains("protocol 2")
                && m.contains("restart the daemon"),
            "{m}"
        );
        assert!(
            t.observe(ConnInput::OpenFailed {
                error: &e,
                retry_in: Duration::from_secs(10)
            })
            .is_empty(),
            "no notice storm"
        );
        assert!(
            !t.rejected(),
            "a daemon upgrade can fix it: keep (slowly) retrying"
        );
    }

    #[test]
    fn a_lag_gap_ends_with_one_resynced_notice() {
        let mut l = LagTracker::default();
        let t0 = Instant::now();
        assert_eq!(l.on_snapshot(4), None, "an ordinary snapshot says nothing");
        assert!(l.on_lagged(4, 7, t0).contains("missed 7"));
        let _ = l.on_lagged(4, 3, t0 + Duration::from_secs(1));
        assert!(l.lagging());
        assert_eq!(
            l.deadline(),
            Some(t0 + RESYNC_TIMEOUT),
            "the first lag starts the clock"
        );
        assert_eq!(l.on_snapshot(4).as_deref(), Some("pane 4: resynced"));
        assert_eq!(l.on_snapshot(4), None);
        assert_eq!(l.deadline(), None, "no timer once resynced");
    }

    #[test]
    fn a_batch_ends_by_frames_or_bytes() {
        let mut b = Batch::default();
        assert!(b.is_empty() && !b.full());
        for _ in 0..BATCH_FRAMES - 1 {
            b.add(10);
        }
        assert!(!b.full());
        b.add(10);
        assert!(b.full());
        b.clear();
        b.add(BATCH_BYTES);
        assert!(b.full() && !b.is_empty());
    }

    #[test]
    fn earliest_prefers_the_sooner_deadline() {
        let t = Instant::now();
        let later = t + Duration::from_secs(1);
        assert_eq!(earliest(Some(later), Some(t)), Some(t));
        assert_eq!(earliest(None, Some(later)), Some(later));
        assert_eq!(earliest(None, None), None);
    }

    #[test]
    fn after_a_daemon_restart_resurrected_sessions_reattach_and_vanished_ones_are_reported() {
        let failed = |pane, s: &str, retries| FailedPane {
            pane,
            session: s.into(),
            retries,
        };
        let roster = vec![("alive".to_string(), false), ("done".to_string(), true)];
        let plan = plan_reconcile(
            &[
                failed(1, "alive", 0),
                failed(2, "missing", 0),
                failed(3, "done", 0),
                failed(4, "alive", MAX_REATTACH),
            ],
            &roster,
        );
        assert_eq!(
            plan,
            vec![
                (1, Verdict::Reattach),
                (2, Verdict::Gone),
                (3, Verdict::Gone),
                (4, Verdict::GiveUp)
            ]
        );
    }
}
