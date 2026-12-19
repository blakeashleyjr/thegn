//! What a failed control call means for the user, decided in one place.
//!
//! The daemon (and the client library) report a failure as a [`ClientError`]:
//! an HTTP status, a stable machine-readable `code`, and words. Four of those
//! change what the app may do next, so they are classified here, from the
//! code first and the status only as a fallback, never from the words:
//!
//! - **`outcome_unknown`** (the client's [`ClientError::OutcomeUnknown`], or the
//!   daemon's code): a mutation whose reply was lost. It may have happened. The
//!   app says so, re-reads what the call touches and settles the screen from
//!   that; any eligible same-key replay has already been tried, and nothing that could
//!   repeat it is enabled until the re-read has arrived.
//! - **`rate_limited`** (HTTP 429, also what admission and permit exhaustion
//!   answer): the daemon asks the caller to come back. A READ is retried by the
//!   driver after the advertised delay, with a countdown on screen; a mutation
//!   is not.
//! - **`in_progress`**: the same work is already running ("already running").
//! - **`gone`** (HTTP 410): the thing no longer exists; the app removes it
//!   instead of reporting a failure.
//!
//! Every other failure is [`Fault::Other`] and keeps its existing treatment.

use std::time::Duration;

use thegn_client::ClientError;

/// The text the user sees for an unknown outcome.
pub const OUTCOME_UNKNOWN_TEXT: &str = "outcome unknown — checking";
/// The text the user sees for work that is already running.
pub const IN_PROGRESS_TEXT: &str = "already running";
/// The text the user sees for something that no longer exists.
pub const GONE_TEXT: &str = "no longer exists";
/// How long the daemon is asked to wait when it names no delay of its own. This
/// is the delay the daemon itself suggests for `rate_limited` today.
pub const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(1);
/// The longest a read waits for a rate limit to lift, whatever is advertised.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
/// How many times one read is retried after a rate limit before it fails.
pub const MAX_READ_RETRIES: u32 = 3;

/// The wire codes this module reads.
pub mod code {
    /// A mutation whose reply was lost.
    pub const OUTCOME_UNKNOWN: &str = "outcome_unknown";
    /// The caller is asking too fast, or the daemon is at capacity.
    pub const RATE_LIMITED: &str = "rate_limited";
    /// The same work is already running.
    pub const IN_PROGRESS: &str = "in_progress";
    /// The thing no longer exists.
    pub const GONE: &str = "gone";
}

/// How a failure changes what the app does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// A mutation that may or may not have happened.
    OutcomeUnknown,
    /// Come back after `retry_after`.
    RateLimited {
        /// How long to wait, clamped to [`MAX_RETRY_AFTER`].
        retry_after: Duration,
    },
    /// The same work is already running.
    InProgress,
    /// It no longer exists.
    Gone,
    /// Anything else.
    Other,
}

impl Fault {
    /// Classify a failure from its code and status. `retry_after_ms` is the
    /// daemon's advertised delay when the client carried one.
    pub fn classify(code: Option<&str>, status: Option<u16>, retry_after_ms: Option<u64>) -> Self {
        match (code, status) {
            (Some(code::OUTCOME_UNKNOWN), _) => Self::OutcomeUnknown,
            (Some(code::RATE_LIMITED), _) | (None, Some(429)) => Self::RateLimited {
                retry_after: retry_after_ms
                    .map_or(DEFAULT_RETRY_AFTER, Duration::from_millis)
                    .min(MAX_RETRY_AFTER),
            },
            (Some(code::IN_PROGRESS), _) => Self::InProgress,
            (Some(code::GONE), _) | (None, Some(410)) => Self::Gone,
            _ => Self::Other,
        }
    }

    /// Classify a client error.
    pub fn of(e: &ClientError) -> Self {
        match e {
            ClientError::OutcomeUnknown { .. } => Self::OutcomeUnknown,
            ClientError::Http { status, code, .. } => {
                Self::classify(code.as_deref(), Some(*status), None)
            }
            _ => Self::Other,
        }
    }

    /// The words for it, when it has its own; `None` for [`Fault::Other`].
    pub fn text(self) -> Option<String> {
        match self {
            Self::OutcomeUnknown => Some(OUTCOME_UNKNOWN_TEXT.into()),
            Self::RateLimited { retry_after } => {
                Some(format!("busy — retry in {}s", retry_after.as_secs().max(1)))
            }
            Self::InProgress => Some(IN_PROGRESS_TEXT.into()),
            Self::Gone => Some(GONE_TEXT.into()),
            Self::Other => None,
        }
    }

    /// The wire code a [`MutationError`](super::MutationError) carries for it.
    pub fn code(self) -> Option<&'static str> {
        match self {
            Self::OutcomeUnknown => Some(code::OUTCOME_UNKNOWN),
            Self::RateLimited { .. } => Some(code::RATE_LIMITED),
            Self::InProgress => Some(code::IN_PROGRESS),
            Self::Gone => Some(code::GONE),
            Self::Other => None,
        }
    }
}

/// The words for a failed call, for the result channels that carry text: the
/// fault's own words when it has some, else the error's.
pub fn describe(e: &ClientError) -> String {
    Fault::of(e).text().unwrap_or_else(|| e.to_string())
}

/// Whether `e` is a lost mutation reply.
pub fn is_outcome_unknown(e: &ClientError) -> bool {
    Fault::of(e) == Fault::OutcomeUnknown
}

/// What a lost reply was about: the surface that must be re-read before the
/// same action can be offered again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Affects {
    /// A git mutation: stage, unstage, commit, discard, fetch, pull, push.
    Git,
    /// A CI rerun or cancel.
    Ci,
    /// A session was opened, forked or killed, or a launch ran.
    Sessions,
    /// A sidebar change: a worktree created, removed, renamed or pinned.
    Sidebar,
    /// A notification was marked read.
    Notifications,
    /// A binding (account, bundle, identity) was changed.
    Bindings,
    /// A workspace replacement was applied.
    Replace,
}

/// What, once it arrives, settles an unknown outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolver {
    /// A fresh body of a topic of this kind.
    Topic(TopicKind),
    /// The reply to the re-read of the bindings picker.
    BindingsReply,
    /// The reply to the re-run of the search.
    SearchReply,
}

/// A class of view topic, as far as settling an unknown outcome cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopicKind {
    /// A worktree's panel (git, pull request, CI).
    Panel,
    /// The registered worktrees.
    Worktrees,
    /// The session roster.
    Sessions,
    /// The sidebar detail.
    Sidebar,
    /// The notification inbox.
    Notifications,
}

impl TopicKind {
    /// Whether `topic` is of this kind.
    pub fn matches(self, topic: &super::Topic) -> bool {
        use super::Topic;
        matches!(
            (self, topic),
            (Self::Panel, Topic::Panel { .. })
                | (Self::Worktrees, Topic::Worktrees)
                | (Self::Sessions, Topic::Sessions)
                | (Self::Sidebar, Topic::Sidebar)
                | (Self::Notifications, Topic::Notifications)
        )
    }
}

impl Affects {
    /// What settles a lost reply about this: the re-read the app asks for.
    pub fn resolvers(self) -> &'static [Resolver] {
        match self {
            Self::Git | Self::Ci => &[Resolver::Topic(TopicKind::Panel)],
            Self::Sessions => &[Resolver::Topic(TopicKind::Sessions)],
            Self::Sidebar => &[
                Resolver::Topic(TopicKind::Worktrees),
                Resolver::Topic(TopicKind::Sidebar),
            ],
            Self::Notifications => &[Resolver::Topic(TopicKind::Notifications)],
            Self::Bindings => &[Resolver::BindingsReply],
            Self::Replace => &[Resolver::SearchReply],
        }
    }

    /// The words for what was being done.
    pub fn label(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Ci => "CI",
            Self::Sessions => "session",
            Self::Sidebar => "sidebar",
            Self::Notifications => "notification",
            Self::Bindings => "binding",
            Self::Replace => "replace",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::Topic;

    fn http(status: u16, code: Option<&str>) -> ClientError {
        ClientError::Http {
            status,
            code: code.map(Into::into),
            message: "m".into(),
        }
    }

    #[test]
    fn the_code_decides_before_the_status() {
        assert_eq!(
            Fault::of(&http(503, Some("outcome_unknown"))),
            Fault::OutcomeUnknown
        );
        assert_eq!(
            Fault::of(&ClientError::OutcomeUnknown {
                capability: "/v1/git/push".into()
            }),
            Fault::OutcomeUnknown
        );
        assert_eq!(
            Fault::of(&http(409, Some("in_progress"))),
            Fault::InProgress
        );
        assert_eq!(Fault::of(&http(410, Some("gone"))), Fault::Gone);
        // A 503 on its own is an ordinary failure, not an unknown outcome.
        assert_eq!(Fault::of(&http(503, Some("unavailable"))), Fault::Other);
        assert_eq!(Fault::of(&http(503, None)), Fault::Other);
        assert_eq!(Fault::of(&ClientError::Closed), Fault::Other);
    }

    #[test]
    fn a_429_is_rate_limited_with_or_without_a_code_and_the_delay_is_bounded() {
        assert_eq!(
            Fault::of(&http(429, Some("rate_limited"))),
            Fault::RateLimited {
                retry_after: DEFAULT_RETRY_AFTER
            }
        );
        assert_eq!(
            Fault::of(&http(429, None)),
            Fault::RateLimited {
                retry_after: DEFAULT_RETRY_AFTER
            },
            "an older proxy sends the status without the code"
        );
        assert_eq!(
            Fault::classify(Some("rate_limited"), Some(429), Some(2_500)),
            Fault::RateLimited {
                retry_after: Duration::from_millis(2_500)
            }
        );
        assert_eq!(
            Fault::classify(Some("rate_limited"), Some(429), Some(3_600_000)),
            Fault::RateLimited {
                retry_after: MAX_RETRY_AFTER
            },
            "a daemon cannot park the UI for an hour"
        );
        // Admission and permit exhaustion used to be 413 and 503.
        assert_eq!(
            Fault::of(&http(413, Some("resource_exhausted"))),
            Fault::Other
        );
    }

    #[test]
    fn describe_uses_the_fault_words_and_falls_back_to_the_error() {
        assert_eq!(
            describe(&http(503, Some("outcome_unknown"))),
            OUTCOME_UNKNOWN_TEXT
        );
        assert_eq!(describe(&http(409, Some("in_progress"))), IN_PROGRESS_TEXT);
        assert_eq!(describe(&http(410, None)), GONE_TEXT);
        assert!(describe(&http(429, Some("rate_limited"))).contains("retry in 1s"));
        assert_eq!(
            describe(&ClientError::Closed),
            ClientError::Closed.to_string()
        );
    }

    #[test]
    fn every_unknown_outcome_names_what_re_reads_it() {
        for affects in [
            Affects::Git,
            Affects::Ci,
            Affects::Sessions,
            Affects::Sidebar,
            Affects::Notifications,
            Affects::Bindings,
            Affects::Replace,
        ] {
            assert!(!affects.resolvers().is_empty(), "{affects:?}");
        }
        assert!(TopicKind::Panel.matches(&Topic::panel("/w")));
        assert!(!TopicKind::Panel.matches(&Topic::Sessions));
        assert!(TopicKind::Sessions.matches(&Topic::Sessions));
    }
}
