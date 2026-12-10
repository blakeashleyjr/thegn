//! Pure helpers for interpreting pipeline worker exits and computing retry
//! backoff. Screen-text classification is advisory only; the daemon does not
//! use it as retry evidence and parks exits without a trusted typed category.
//!
//! # No-I/O doctrine
//!
//! Everything here is a pure function over plain data (`&str`, integers) — no
//! clock, no filesystem, no subprocess, no tokio. The daemon observer
//! (`thegn-host/src/daemon/pipeline_retry.rs`) owns every impurity: it reads
//! the tombstone, resolves the roster row, sleeps the backoff, and performs the
//! relaunch. Keeping the decision here keeps it table-testable and inside the
//! 95%-coverage gate, exactly like `pipeline_run` / `pipeline_resume`.
//!
//! # Structure, not judgment
//!
//! The daemon stamper is the one deliberate exception to "nothing advances a
//! stage" — but only downward: every outcome below parks the row as
//! `waiting_human` (the daemon can never write `done` or `failed`, so it can
//! park a row but never finish one). A relaunch re-stamps the SAME roster row
//! (`stamp_dispatch_run`) rather than chaining rows — the retry is one row
//! cycling through attempts, not a fan-out; the human-driven resume mechanism
//! (`session open --resume-work`) is what chains rows.

/// An advisory hint inferred by the legacy screen-text classifier.
///
/// This result is untrusted and cannot authorize a daemon retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitHint {
    /// Screen text resembles a transport failure; this is only a hint.
    Transport { signature: String },
    /// Screen text resembles a limit; this is only a hint.
    Limit { signature: String },
}

/// Canonical category from a trusted harness/provider exit channel.
///
/// Unlike `ExitHint`, this type is suitable as input to retry policy. The
/// daemon must still bind it to the exact session and run generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustedExitCategory {
    Success,
    CodeTaskFailure,
    Transport,
    Quota,
    RateLimit,
    Billing,
    Auth,
    Canceled,
    HarnessTimeout,
    ProviderOverload,
    Unknown,
}

impl TrustedExitCategory {
    /// Stable category label for durable notes and audit output.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::CodeTaskFailure => "code_task_failure",
            Self::Transport => "transport",
            Self::Quota => "quota",
            Self::RateLimit => "rate_limit",
            Self::Billing => "billing",
            Self::Auth => "auth",
            Self::Canceled => "canceled",
            Self::HarnessTimeout => "harness_timeout",
            Self::ProviderOverload => "provider_overload",
            Self::Unknown => "unknown",
        }
    }
}

/// The substring lists a screen is classified against. Case-insensitive;
/// limits are tested before transport so ambiguous mixed evidence fails closed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExitSignatures {
    /// Retryable transport-failure markers (a connection error, an HTTP 5xx).
    pub transport: Vec<String>,
    /// Usage/limit markers (a weekly cap, a billing wall).
    pub limit: Vec<String>,
}

impl ExitSignatures {
    /// The shipped defaults — [`DEFAULT_TRANSPORT_SIGNATURES`] /
    /// [`DEFAULT_LIMIT_SIGNATURES`]. What a `[pipeline.transport_retry]`
    /// section with no lists configured uses.
    pub fn defaults() -> Self {
        Self {
            transport: DEFAULT_TRANSPORT_SIGNATURES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            limit: DEFAULT_LIMIT_SIGNATURES
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }
}

impl From<&crate::config_pipeline::TransportRetry> for ExitSignatures {
    fn from(cfg: &crate::config_pipeline::TransportRetry) -> Self {
        Self {
            transport: cfg.transport_signatures.clone(),
            limit: cfg.limit_signatures.clone(),
        }
    }
}

/// Why a nonzero exit of a headless worker counts as a *transport* failure.
/// Deliberately conservative substring phrases: a false "limit" parks work a
/// human has to re-drive, but a false "transport" relaunches work that will
/// fail the same way — so phrases name the connection/provider, never a bare
/// number (a screen full of token counts must not read as an outage). An
/// operator overrides the whole list per key; config replaces, never extends.
pub const DEFAULT_TRANSPORT_SIGNATURES: &[&str] = &[
    "connection error.",
    "connection reset",
    "connection refused",
    "connection timed out",
    "connection closed before",
    "network error",
    "network request failed",
    "socket hang up",
    "econnreset",
    "econnrefused",
    "etimedout",
    "overloaded_error",
    "bad gateway",
    "service unavailable",
    "http 500",
    "http 502",
    "http 503",
    "http 529",
];

/// Why a nonzero exit counts as a *usage limit* — the park-for-a-human class.
pub const DEFAULT_LIMIT_SIGNATURES: &[&str] = &[
    "weekly limit",
    "rate limit",
    "usage limit",
    "limit reached",
    "quota exceeded",
    "out of credits",
    "insufficient credits",
    "credit balance",
    "billing",
    "payment required",
    "http 429",
];

/// Number of final non-empty screen lines inspected by the legacy classifier.
/// This classifier is not used to authorize daemon retries.
pub const CLASSIFY_TAIL_LINES: usize = 8;

/// Backoff ceiling for [`decide`]: `backoff_ms * 2^(n-1)` never waits longer
/// than this, however many attempts a row has burned.
pub const MAX_BACKOFF_MS: u64 = 60_000;

/// The nudge a relaunched worker is seeded with when the harness can resume
/// its own session (`CONTINUE` cap): the roster row keeps its artifact and
/// worktree; the agent picks up where it left off.
pub const RETRY_NUDGE: &str =
    "You were interrupted by a transport error; continue where you left off.";

/// Infer an advisory category from a dead worker's final screen.
///
/// `failed` is the exit gate: `false` (exit 0) classifies as `None` whatever
/// the screen says — the artifact gate owns exit-0 verdicts, and a success
/// must never be re-read as a failure by substring matching. Screen text is
/// untrusted output and this result must not authorize a retry. Matching is
/// case-insensitive substring matching. Limits are checked before transport,
/// and the first match within each category wins.
pub fn classify(failed: bool, screen: &str, sig: &ExitSignatures) -> Option<ExitHint> {
    if !failed {
        return None;
    }
    let hay = screen.to_lowercase();
    for s in &sig.limit {
        if hay.contains(&s.to_lowercase()) {
            return Some(ExitHint::Limit {
                signature: s.clone(),
            });
        }
    }
    for s in &sig.transport {
        if hay.contains(&s.to_lowercase()) {
            return Some(ExitHint::Transport {
                signature: s.clone(),
            });
        }
    }
    None
}

/// Infer an advisory category from the final `max_lines` non-empty screen
/// lines. Screen text is untrusted output and cannot authorize an automatic
/// retry.
pub fn classify_tail(
    failed: bool,
    screen: &str,
    sig: &ExitSignatures,
    max_lines: usize,
) -> Option<ExitHint> {
    if !failed || max_lines == 0 {
        return None;
    }
    let tail = screen
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(max_lines)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    classify(true, &tail, sig)
}

/// What the daemon does with a classified exit. Every outcome parks the row
/// (`waiting_human` + a `note`) — `Retry` just additionally relaunches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryDecision {
    /// Relaunch after `delay_ms`; `attempt` is the attempt number that just
    /// failed (1-based). The row's note is [`retry_note`].
    Retry { attempt: u32, delay_ms: u64 },
/// Park for a human — every non-transport category fails closed.
    Park { note: String },
    /// Transport retries burned; park with the verdict.
    Exhausted { note: String },
}

/// The durable note a *retrying* row carries, written before the relaunch so a
/// daemon crash mid-backoff still leaves an honest ledger. Pinned by test so
/// `dispatch list` output is stable.
pub fn retry_note(signature: &str, attempt: u32, max_attempts: u32) -> String {
    format!("transport: {signature} (attempt {attempt}/{max_attempts})")
}

/// The relaunch decision table (design §2.3).
///
/// `attempt` is the 1-based count of transport failures observed for the row.
/// Transport under the cap retries with exponential backoff
/// (`base_backoff_ms * 2^(attempt-1)`, capped at [`MAX_BACKOFF_MS`]); over the
/// cap it is `Exhausted`. Every other trusted category parks immediately.
pub fn decide(
    class: &TrustedExitCategory,
    attempt: u32,
    max_attempts: u32,
    base_backoff_ms: u64,
) -> RetryDecision {
    match class {
        TrustedExitCategory::Transport if attempt <= max_attempts => {
            // `2^(attempt-1)` with the shift bounded so a corrupt attempt
            // counter saturates instead of panicking; the cap does the rest.
            let shift = attempt.saturating_sub(1).min(63);
            let delay = base_backoff_ms
                .saturating_mul(2u64.saturating_pow(shift))
                .min(MAX_BACKOFF_MS);
            RetryDecision::Retry {
                attempt,
                delay_ms: delay,
            }
        }
        TrustedExitCategory::Transport => RetryDecision::Exhausted {
            note: format!("transport retry exhausted after {attempt} attempts"),
        },
        category => RetryDecision::Park {
            note: format!("{} exit; human review required", category.as_str()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    fn sig() -> ExitSignatures {
        ExitSignatures {
            transport: vec!["connection error.".into(), "Overloaded_Error".into()],
            limit: vec!["weekly limit".into()],
        }
    }

    // --- classification table -----------------------------------------------

    #[test]
    fn transport_matches_case_insensitively_and_first_wins() {
        let s = sig();
        // Case-insensitive, substring.
        assert_eq!(
            classify(true, "… Connection Error. retrying aborted", &s),
            Some(ExitHint::Transport {
                signature: "connection error.".into()
            })
        );
        // The configured signature is echoed verbatim (the note is stable).
        assert_eq!(
            classify(true, "OVERLOADED_ERROR while streaming", &s),
            Some(ExitHint::Transport {
                signature: "Overloaded_Error".into()
            })
        );
    }

    #[test]
    fn limit_dominates_a_mixed_screen() {
        // Mixed evidence must take the spend-safe path and park for review.
        let s = ExitSignatures {
            transport: vec!["connection reset".into()],
            limit: vec!["usage limit".into()],
        };
        assert!(matches!(
            classify(true, "usage limit hit after connection reset", &s),
            Some(ExitHint::Limit { .. })
        ));
    }

    #[test]
    fn default_signatures_ignore_ordinary_user_and_build_text() {
        let d = ExitSignatures::defaults();
        for screen in [
            "test foo ... FAILED: timed out after 60s",
            "assert_eq!(err, \"timeout\")",
            "// handle overloaded queue",
            "500 Internal Server Error in fixture",
        ] {
            assert_eq!(classify(true, screen, &d), None, "{screen}");
        }
        assert!(matches!(
            classify(true, "HTTP 429 Too Many Requests", &d),
            Some(ExitHint::Limit { .. })
        ));
    }

    #[test]
    fn tail_classification_ignores_earlier_user_content() {
        let d = ExitSignatures::defaults();
        let mut screen = String::from("connection reset in echoed issue body\n");
        for line in 0..CLASSIFY_TAIL_LINES {
            writeln!(screen, "compile output {line}").expect("writing to String cannot fail");
        }
        assert_eq!(classify_tail(true, &screen, &d, CLASSIFY_TAIL_LINES), None);
        screen.push_str("connection reset\n");
        assert!(matches!(
            classify_tail(true, &screen, &d, CLASSIFY_TAIL_LINES),
            Some(ExitHint::Transport { .. })
        ));
    }

    #[test]
    fn tail_classification_ignores_blank_lines_and_zero_window() {
        let d = ExitSignatures::defaults();
        assert!(matches!(
            classify_tail(true, "compile output\n\nconnection reset\n\n", &d, 1),
            Some(ExitHint::Transport { .. })
        ));
        assert_eq!(classify_tail(true, "connection reset", &d, 0), None);
        assert_eq!(classify_tail(false, "connection reset", &d, 1), None);
    }

    #[test]
    fn limit_matches_and_parks() {
        let s = sig();
        assert_eq!(
            classify(true, "You have hit your Weekly Limit for Pro usage", &s),
            Some(ExitHint::Limit {
                signature: "weekly limit".into()
            })
        );
    }

    #[test]
    fn a_clean_exit_and_an_unmatched_screen_classify_as_none() {
        let s = sig();
        // The exit-0 gate: a success is never re-read as a failure.
        assert_eq!(classify(false, "connection error.", &s), None);
        assert_eq!(classify(true, "compile error: mismatched types", &s), None);
        assert_eq!(classify(true, "", &s), None);
    }

    #[test]
    fn the_default_lists_classify_real_world_screens() {
        let d = ExitSignatures::defaults();
        let transport = [
            "Connection error. — SDK retry budget exhausted",
            "stream error: OVERLOADED_ERROR (provider is at capacity)",
            "502 Bad Gateway from api.internal",
            "request timed out after 30s (ETIMEDOUT)",
            "Service Unavailable — please retry",
        ];
        for screen in transport {
            assert!(
                matches!(
                    classify(true, screen, &d),
                    Some(ExitHint::Transport { .. })
                ),
                "{screen} must classify as transport"
            );
        }
        let limit = [
            "Weekly limit reached (~100% of your plan)",
            "You've hit your usage limit",
            "credit balance too low — add a payment method",
        ];
        for screen in limit {
            assert!(
                matches!(classify(true, screen, &d), Some(ExitHint::Limit { .. })),
                "{screen} must classify as limit"
            );
        }
    }

    // --- decision table ------------------------------------------------------

    #[test]
    fn backoff_doubles_and_is_capped() {
        let t = TrustedExitCategory::Transport;
        let d = |attempt| decide(&t, attempt, 3, 2_000);
        assert_eq!(
            d(1),
            RetryDecision::Retry {
                attempt: 1,
                delay_ms: 2_000
            }
        );
        assert_eq!(
            d(2),
            RetryDecision::Retry {
                attempt: 2,
                delay_ms: 4_000
            }
        );
        assert_eq!(
            d(3),
            RetryDecision::Retry {
                attempt: 3,
                delay_ms: 8_000
            }
        );
        // Even attempt 20 never waits past the cap (and never overflows).
        assert_eq!(
            decide(&t, 20, 30, 2_000),
            RetryDecision::Retry {
                attempt: 20,
                delay_ms: MAX_BACKOFF_MS
            }
        );
    }

    #[test]
    fn transport_over_max_is_exhausted_with_the_pinned_note() {
        let t = TrustedExitCategory::Transport;
        assert_eq!(
            decide(&t, 4, 3, 2_000),
            RetryDecision::Exhausted {
                note: "transport retry exhausted after 4 attempts".into()
            }
        );
    }

    #[test]
    fn a_limit_parks_at_any_attempt_and_never_retries() {
        let l = TrustedExitCategory::RateLimit;
        assert_eq!(
            decide(&l, 1, 3, 2_000),
            RetryDecision::Park {
                note: "rate_limit exit; human review required".into()
            }
        );
        assert_eq!(
            decide(&l, 9, 3, 2_000),
            RetryDecision::Park {
                note: "rate_limit exit; human review required".into()
            }
        );
    }

    #[test]
    fn the_retry_note_format_is_pinned() {
        assert_eq!(
            retry_note("connection error.", 2, 3),
            "transport: connection error. (attempt 2/3)"
        );
    }
}
