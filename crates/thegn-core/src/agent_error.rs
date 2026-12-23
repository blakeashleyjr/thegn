//! Pure classification of harness-level errors in live agent output.
//!
//! Tool calls can fail transiently without meaning that the agent itself has
//! failed. This module only recognizes configured harness banners (limits,
//! connection failures, and authentication failures), leaving generic tool
//! noise to the agent's normal activity state.

/// A matched agent-level error banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentErrorKind {
    /// Matched a harness failure banner (usage limit, connection error, auth).
    HarnessBanner,
}

/// The reason a harness attempt ended, independent of retry policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    Quota,
    RateLimit,
    AuthExpired,
    ModelUnavailable,
    Transport,
    Timeout,
    ToolErrorStorm,
    ContextOverflow,
    Crash,
    None,
}

/// Evidence supplied by the process and session observers for one attempt.
/// `structured_output` contains newline-delimited harness JSON when available;
/// `output_tail` is bounded to its final `tail_lines` before matching.
#[derive(Debug, Clone, Copy)]
pub struct AttemptEvidence<'a> {
    pub harness: &'a str,
    pub structured_output: &'a str,
    pub output_tail: &'a str,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub tool_error_storm: bool,
    pub tail_lines: usize,
}

/// Classification result, with a harness-provided reset marker when present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureClassification {
    pub class: FailureClass,
    pub reset_at: Option<String>,
}

const FAILURE_CLASSES: &[(FailureClass, &[&str])] = &[
    (
        FailureClass::Quota,
        &[
            "insufficient_quota",
            "quota exceeded",
            "out of credits",
            "weekly limit",
            "usage limit reached",
            "you've hit your usage limit",
            "you've hit your limit",
            "out of extra usage",
        ],
    ),
    (
        FailureClass::RateLimit,
        &[
            "rate_limit_exceeded",
            "rate limit exceeded",
            "too many requests",
            "http 429",
        ],
    ),
    (
        FailureClass::AuthExpired,
        &[
            "token expired",
            "authentication token has expired",
            "please log in again",
            "unauthorized",
            "invalid api key",
        ],
    ),
    (
        FailureClass::ModelUnavailable,
        &[
            "model not found",
            "model unavailable",
            "unknown model",
            "model does not exist",
        ],
    ),
    (
        FailureClass::Transport,
        &[
            "connection error",
            "connection refused",
            "connection timed out",
            "network request failed",
            "service unavailable",
            "http 500",
            "http 502",
            "http 503",
            "http 529",
        ],
    ),
    (
        FailureClass::ContextOverflow,
        &[
            "context length exceeded",
            "context window exceeded",
            "maximum context length",
            "prompt is too long",
        ],
    ),
];

/// Classify a completed attempt using structured events, bounded output text,
/// then process/session evidence. Timeouts and tool storms require observer
/// evidence and are never inferred from screen text.
pub fn classify_attempt(evidence: AttemptEvidence<'_>) -> FailureClassification {
    let harness = evidence.harness.trim().to_ascii_lowercase();
    if !matches!(harness.as_str(), "codex" | "claude" | "pi") {
        return FailureClassification {
            class: FailureClass::None,
            reset_at: None,
        };
    }

    // Engine deadline is authoritative over structured events and screen text.
    if evidence.timed_out {
        return FailureClassification {
            class: FailureClass::Timeout,
            reset_at: None,
        };
    }

    let mut structured = Vec::new();
    let mut confirmed_success = false;
    for line in evidence.structured_output.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        confirmed_success |= structured_success(&harness, &value);
        if let Some((class, reset)) = classify_structured(&harness, &value) {
            let reset = reset.or_else(|| structured_reset_marker(&value));
            structured.push((class, reset));
        }
    }
    // A terminal limit signal must not be hidden by an earlier transport
    // event. Limit/auth/model evidence is more actionable than transport.
    if let Some((class, reset_at)) = strongest_class(structured.into_iter()) {
        return FailureClassification {
            class,
            reset_at,
        };
    }
    if confirmed_success {
        return FailureClassification {
            class: FailureClass::None,
            reset_at: None,
        };
    }

    let mut tail_lines: Vec<&str> = evidence
        .output_tail
        .lines()
        .rev()
        .take(evidence.tail_lines)
        .collect();
    tail_lines.reverse();
    let tail = tail_lines.join("\n");
    if let Some(class) = classify_text_for_harness(&harness, &tail) {
        let reset_at = find_reset_marker(&tail);
        return FailureClassification { class, reset_at };
    }
    let class = if evidence.tool_error_storm {
        FailureClass::ToolErrorStorm
    } else if evidence.exit_code.is_some_and(|code| code != 0) {
        FailureClass::Crash
    } else if evidence.exit_code.is_none() {
        // Missing process status is not evidence of success.
        FailureClass::Crash
    } else {
        FailureClass::None
    };
    FailureClassification {
        class,
        reset_at: None,
    }
}

fn structured_success(harness: &str, value: &serde_json::Value) -> bool {
    let kind = value.get("type").and_then(serde_json::Value::as_str);
    match harness {
        "codex" => kind == Some("turn.completed"),
        "claude" => {
            kind == Some("result")
                && value.get("is_error").and_then(serde_json::Value::as_bool) == Some(false)
                && value.get("subtype").and_then(serde_json::Value::as_str) != Some("error")
        }
        _ => false,
    }
}

fn classify_structured(
    harness: &str,
    value: &serde_json::Value,
) -> Option<(FailureClass, Option<String>)> {
    let kind = value.get("type").and_then(serde_json::Value::as_str)?;
    let error = match harness {
        "codex" if kind == "error" || kind == "turn.failed" => value.get("error").unwrap_or(value),
        "claude"
            if kind == "result"
                && (value.get("subtype").and_then(serde_json::Value::as_str) == Some("error")
                    || value.get("is_error").and_then(serde_json::Value::as_bool) == Some(true)) =>
        {
            value.get("error").unwrap_or(value)
        }
        // Pi emits error-bearing response/message events. Ignore ordinary
        // assistant text and tool records even when their content mentions a
        // failure phrase.
        "pi" if matches!(kind, "error" | "response.error" | "message_error") => {
            value.get("error").unwrap_or(value)
        }
        _ => return None,
    };
    let mut text = String::new();
    if let Some(field) = error.as_str() {
        text.push_str(field);
        text.push('\n');
    }
    for key in ["type", "subtype", "code", "error_type", "name"] {
        if let Some(field) = error.get(key).and_then(serde_json::Value::as_str) {
            text.push_str(field);
            text.push('\n');
        }
    }
    if let Some(field) = error.get("message").and_then(serde_json::Value::as_str) {
        text.push_str(field);
    }
    let code = error
        .as_str()
        .or_else(|| error.get("code").and_then(serde_json::Value::as_str))
        .or_else(|| error.get("type").and_then(serde_json::Value::as_str));
    let class = code
        .and_then(classify_api_code)
        .or_else(|| classify_text(&text))?;
    Some((class, structured_reset_marker(error)))
}

/// Reset timestamp on a structured record, accepting both the snake_case and
/// camelCase spellings harnesses emit.
fn structured_reset_marker(record: &serde_json::Value) -> Option<String> {
    ["reset_at", "resets_at", "resetAt", "resetsAt"]
        .iter()
        .find_map(|key| record.get(key).and_then(serde_json::Value::as_str))
        .map(str::to_owned)
}

fn classify_api_code(code: &str) -> Option<FailureClass> {
    match code.to_ascii_lowercase().as_str() {
        "authentication_error" | "invalid_api_key" | "token_expired" => {
            Some(FailureClass::AuthExpired)
        }
        "rate_limit_error" | "rate_limit_exceeded" => Some(FailureClass::RateLimit),
        "insufficient_quota" | "quota_exceeded" => Some(FailureClass::Quota),
        "model_not_found" | "model_unavailable" => Some(FailureClass::ModelUnavailable),
        "overloaded_error" | "api_connection_error" => Some(FailureClass::Transport),
        _ => None,
    }
}

fn strongest_class(
    evidence: impl Iterator<Item = (FailureClass, Option<String>)>,
) -> Option<(FailureClass, Option<String>)> {
    const PRECEDENCE: &[FailureClass] = &[
        FailureClass::Quota,
        FailureClass::RateLimit,
        FailureClass::AuthExpired,
        FailureClass::ModelUnavailable,
        FailureClass::ContextOverflow,
        FailureClass::Transport,
    ];
    let evidence = evidence.collect::<Vec<_>>();
    // Within a class, a record that carries a reset marker beats one that
    // does not, so a later `reset_at` is not discarded by an earlier match.
    PRECEDENCE.iter().find_map(|class| {
        let mut matches = evidence.iter().filter(|(candidate, _)| candidate == class);
        let first = matches.clone().next()?;
        matches
            .find(|(_, reset)| reset.is_some())
            .or(Some(first))
            .cloned()
    })
}

fn classify_text(text: &str) -> Option<FailureClass> {
    classify_lowercase_text(&text.to_ascii_lowercase())
}

fn classify_lowercase_text(haystack: &str) -> Option<FailureClass> {
    FAILURE_CLASSES.iter().find_map(|(class, signatures)| {
        signatures
            .iter()
            .any(|signature| haystack.contains(signature))
            .then_some(*class)
    })
}

fn classify_text_for_harness(harness: &str, text: &str) -> Option<FailureClass> {
    let haystack = text.to_ascii_lowercase();
    let class = classify_lowercase_text(&haystack)?;
    if !matches!(class, FailureClass::Quota | FailureClass::RateLimit) {
        return Some(class);
    }
    let (quota, rate_limit): (&[&str], &[&str]) = match harness {
        "claude" => (
            &[
                "you've hit your weekly limit",
                "you've hit your limit",
                "usage limit reached",
                "out of extra usage",
            ],
            &["rate limit exceeded"],
        ),
        "codex" => (
            &[
                "you've hit your usage limit",
                "usage limit reached",
                "quota exceeded",
                "insufficient_quota",
            ],
            &["rate_limit_exceeded"],
        ),
        "pi" => (
            &[
                "quota exceeded",
                "usage limit reached",
                "insufficient_quota",
                "out of credits",
            ],
            &["rate limit exceeded"],
        ),
        _ => return None,
    };
    let haystack = text.to_ascii_lowercase();
    // Match only the phrases accepted for this harness, then derive the class
    // from the matching phrase rather than from an unaccepted occurrence.
    // Quota takes precedence when both accepted classes appear.
    if quota.iter().any(|phrase| haystack.contains(phrase)) {
        return Some(FailureClass::Quota);
    }
    if rate_limit.iter().any(|phrase| haystack.contains(phrase)) {
        return Some(FailureClass::RateLimit);
    }
    None
}

fn find_reset_marker(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let start = lower
        .find("resets at ")
        .map(|i| i + 10)
        .or_else(|| lower.find("resets ").map(|i| i + 7))?;
    let marker = text.get(start..)?.lines().next()?.trim();
    (!marker.is_empty()).then(|| {
        marker
            .trim_end_matches(['.', ',', ';'])
            .to_string()
    })
}

/// Recognize a quota response emitted by a supported coding-agent harness.
/// This deliberately matches only provider quota/limit language: connection,
/// authentication, and ordinary tool errors must not trigger another paid run.
pub fn is_quota_error(harness: &str, output: &str) -> bool {
    if !matches!(harness.trim().to_ascii_lowercase().as_str(), "claude" | "codex" | "pi") {
        return false;
    }
    matches!(
        classify_attempt(AttemptEvidence {
            harness,
            structured_output: "",
            output_tail: output,
            exit_code: Some(1),
            timed_out: false,
            tool_error_storm: false,
            tail_lines: usize::MAX,
        })
        .class,
        FailureClass::Quota | FailureClass::RateLimit
    )
}

/// Config-listed substrings that classify as agent-level errors.
/// Case-insensitive matching.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentErrorSignatures {
    pub signatures: Vec<String>,
}

/// The shipped harness failure banners. Generic tool-call errors are
/// deliberately absent: they are transient noise unless the harness reports
/// a condition that can stop the agent from continuing.
pub const DEFAULT_AGENT_ERROR_SIGNATURES: &[&str] = &[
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
    "connection error.",
    "connection refused",
    "connection timed out",
    "network error",
    "network request failed",
];

/// Maximum number of configured signatures. The shipped list is much smaller;
/// this keeps a hostile or accidental config from multiplying matching work on
/// every completed output line.
pub const MAX_AGENT_ERROR_SIGNATURES: usize = 64;

impl AgentErrorSignatures {
    /// The shipped defaults — harness failure banners relevant to live agent
    /// output. Generic authentication/permission text is intentionally left
    /// configurable: tool-call results commonly contain those words without
    /// meaning that the agent harness itself has failed.
    pub fn defaults() -> Self {
        Self {
            signatures: DEFAULT_AGENT_ERROR_SIGNATURES
                .iter()
                .map(|signature| (*signature).to_string())
                .collect(),
        }
    }

    /// True when no signatures are configured — matching is a no-op.
    pub fn is_empty(&self) -> bool {
        self.signatures.is_empty()
    }
}

/// Whether an already-lowercased `haystack` contains `needle`
/// case-insensitively. Already-lowercase ASCII signatures — the common case —
/// search without allocating; other signatures use one lowercased copy and the
/// standard substring search.
fn contains_lowercased(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    if needle.is_ascii() && !needle.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return haystack.contains(needle);
    }
    haystack.contains(&needle.to_lowercase())
}

/// Classify one output line. `None` means that the line is not an agent-level
/// error. Matching is case-insensitive substring matching.
pub fn classify_error_line(line: &str, sig: &AgentErrorSignatures) -> Option<AgentErrorKind> {
    if sig.is_empty() {
        return None;
    }

    let line = line.to_lowercase();
    sig.signatures
        .iter()
        .take(MAX_AGENT_ERROR_SIGNATURES)
        // Invalid empty entries are rejected by strict config validation. Do
        // not let one nevertheless classify every line when callers construct
        // the pure value directly or use a leniently loaded config.
        .find(|signature| !signature.trim().is_empty() && contains_lowercased(&line, signature))
        .map(|_| AgentErrorKind::HarnessBanner)
}

/// Per-session error state cleared on next normal output.
#[derive(Debug, Clone, Default)]
pub struct AgentErrorState {
    pub error_active: bool,
    pub last_signature: Option<String>,
}

impl AgentErrorState {
    /// Record a match: set `error_active` and note the matching text.
    pub fn note_error(&mut self, sig: &str) {
        self.error_active = true;
        self.last_signature = Some(sig.to_string());
    }

    /// Clear state because the agent resumed normal output.
    pub fn clear_on_resume(&mut self) {
        self.error_active = false;
        self.last_signature = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_shipped_harness_signatures() {
        let signatures = AgentErrorSignatures::defaults();
        assert_eq!(
            signatures.signatures,
            DEFAULT_AGENT_ERROR_SIGNATURES
                .iter()
                .map(|signature| (*signature).to_string())
                .collect::<Vec<_>>()
        );
        assert!(!signatures.is_empty());
    }

    #[test]
    fn quota_detection_is_harness_specific_and_ignores_generic_failures() {
        assert!(is_quota_error("claude", "You've hit your weekly limit"));
        assert!(is_quota_error("codex", "HTTP 429 rate_limit_exceeded"));
        assert!(is_quota_error("pi", "provider error: insufficient_quota"));
        assert!(!is_quota_error("claude", "connection refused"));
        assert!(!is_quota_error("codex", "authentication failed"));
        assert!(!is_quota_error(
            "pi",
            "tool call failed without a provider response"
        ));
        assert!(!is_quota_error("unknown", "quota exceeded"));
    }

    #[test]
    fn quota_compatibility_preserves_harness_specific_phrases() {
        for (harness, accepted, rejected) in [
            (
                "claude",
                "You've hit your weekly limit",
                "insufficient_quota",
            ),
            (
                "codex",
                "insufficient_quota",
                "out of extra usage",
            ),
            (
                "pi",
                "provider error: out of credits",
                "You've hit your weekly limit",
            ),
        ] {
            assert!(is_quota_error(harness, accepted), "{harness}: {accepted}");
            assert!(!is_quota_error(harness, rejected), "{harness}: {rejected}");
        }
    }

    #[test]
    fn harness_matching_does_not_promote_an_unaccepted_limit_phrase() {
        // Claude rejects `insufficient_quota`, but accepts `rate limit exceeded`;
        // the unaccepted quota phrase must not turn this into Quota.
        let result = classify_attempt(evidence(
            "claude",
            "insufficient_quota then rate limit exceeded",
            Some(1),
        ));
        assert_eq!(result.class, FailureClass::RateLimit);
    }

    fn evidence<'a>(
        harness: &'a str,
        output_tail: &'a str,
        exit_code: Option<i32>,
    ) -> AttemptEvidence<'a> {
        AttemptEvidence {
            harness,
            structured_output: "",
            output_tail,
            exit_code,
            timed_out: false,
            tool_error_storm: false,
            tail_lines: 8,
        }
    }

    #[test]
    fn attempt_classification_uses_signatures_then_observer_evidence() {
        assert_eq!(
            classify_attempt(evidence("claude", "You've hit your weekly limit", Some(1))).class,
            FailureClass::Quota
        );
        assert_eq!(
            classify_attempt(evidence("codex", "HTTP 429 rate_limit_exceeded", Some(1))).class,
            FailureClass::RateLimit
        );
        assert_eq!(
            classify_attempt(evidence("pi", "model not found", Some(1))).class,
            FailureClass::ModelUnavailable
        );
        assert_eq!(
            classify_attempt(evidence("codex", "", Some(1))).class,
            FailureClass::Crash
        );
        assert_eq!(
            classify_attempt(evidence("codex", "", Some(0))).class,
            FailureClass::None
        );
        let mut timed_out = evidence("codex", "timed out", Some(1));
        timed_out.output_tail = "ordinary output";
        timed_out.timed_out = true;
        assert_eq!(classify_attempt(timed_out).class, FailureClass::Timeout);
    }

    #[test]
    fn structured_limit_wins_over_transport_and_preserves_reset_marker() {
        let result = classify_attempt(AttemptEvidence {
            harness: "claude",
            structured_output: r#"{"type":"result","subtype":"error","is_error":true,"error":{"type":"rate_limit_exceeded","message":"connection error"},"reset_at":"2026-12-12T15:00:00+01:00"}"#,
            output_tail: "connection error",
            exit_code: Some(1),
            timed_out: false,
            tool_error_storm: false,
            tail_lines: 8,
        });
        assert_eq!(result.class, FailureClass::RateLimit);
        assert_eq!(result.reset_at.as_deref(), Some("2026-12-12T15:00:00+01:00"));
    }

    #[test]
    fn later_same_class_record_with_reset_marker_is_preserved() {
        let result = classify_attempt(AttemptEvidence {
            harness: "claude",
            structured_output: concat!(
                r#"{"type":"result","subtype":"error","is_error":true,"error":{"type":"rate_limit_exceeded","message":"rate limit exceeded"}}"#,
                "\n",
                r#"{"type":"result","subtype":"error","is_error":true,"error":{"type":"rate_limit_exceeded","message":"rate limit exceeded"},"reset_at":"2026-12-12T15:00:00+01:00"}"#,
            ),
            output_tail: "",
            exit_code: Some(1),
            timed_out: false,
            tool_error_storm: false,
            tail_lines: 8,
        });
        assert_eq!(result.class, FailureClass::RateLimit);
        assert_eq!(
            result.reset_at.as_deref(),
            Some("2026-12-12T15:00:00+01:00")
        );
    }

    #[test]
    fn structured_limit_preserves_top_level_camel_case_reset_marker() {
        for key in ["resetAt", "resetsAt", "reset_at", "resets_at"] {
            let line = format!(
                r#"{{"type":"result","subtype":"error","is_error":true,"error":{{"type":"rate_limit_exceeded","message":"slow down"}},"{key}":"2026-12-12T15:00:00Z"}}"#
            );
            let result = classify_attempt(AttemptEvidence {
                harness: "claude",
                structured_output: &line,
                output_tail: "",
                exit_code: Some(1),
                timed_out: false,
                tool_error_storm: false,
                tail_lines: 8,
            });
            assert_eq!(result.class, FailureClass::RateLimit, "{key}");
            assert_eq!(
                result.reset_at.as_deref(),
                Some("2026-12-12T15:00:00Z"),
                "{key}"
            );
        }
    }

    #[test]
    fn structured_limit_in_later_record_wins_over_earlier_transport() {
        let result = classify_attempt(AttemptEvidence {
            harness: "codex",
            structured_output: concat!(
                r#"{"type":"error","error":{"message":"connection refused"}}"#,
                "\n",
                r#"{"type":"turn.failed","error":{"code":"insufficient_quota","message":"weekly limit"}}"#,
            ),
            output_tail: "",
            exit_code: Some(1),
            timed_out: false,
            tool_error_storm: false,
            tail_lines: 8,
        });
        assert_eq!(result.class, FailureClass::Quota);
    }

    #[test]
    fn success_and_tool_events_do_not_become_failures_from_rendered_words() {
        for (harness, stream, exit_code) in [
            (
                "claude",
                r#"{"type":"result","subtype":"success","is_error":false,"result":"weekly limit"}"#,
                Some(0),
            ),
            (
                "codex",
                r#"{"type":"item.completed","item":{"type":"tool_call","result":"connection refused"}}"#,
                Some(0),
            ),
        ] {
            assert_eq!(
                classify_attempt(AttemptEvidence {
                    harness,
                    structured_output: stream,
                    output_tail: "weekly limit connection refused",
                    exit_code,
                    timed_out: false,
                    tool_error_storm: false,
                    tail_lines: 8,
                })
                .class,
                FailureClass::None
            );
        }
    }

    #[test]
    fn structured_api_error_codes_classify_without_text_signatures() {
        let result = classify_attempt(AttemptEvidence {
            harness: "claude",
            structured_output: r#"{"type":"result","subtype":"error","is_error":true,"error":{"type":"authentication_error","message":"request rejected"}}"#,
            output_tail: "",
            exit_code: Some(1),
            timed_out: false,
            tool_error_storm: false,
            tail_lines: 8,
        });
        assert_eq!(result.class, FailureClass::AuthExpired);
    }

    #[test]
    fn string_structured_error_payloads_are_classified() {
        for (payload, expected) in [
            (
                r#"{"type":"error","error":"insufficient_quota"}"#,
                FailureClass::Quota,
            ),
            (
                r#"{"type":"error","error":"rate_limit_error"}"#,
                FailureClass::RateLimit,
            ),
        ] {
            let result = classify_attempt(AttemptEvidence {
                harness: "pi",
                structured_output: payload,
                output_tail: "",
                exit_code: Some(1),
                timed_out: false,
                tool_error_storm: false,
                tail_lines: 8,
            });
            assert_eq!(result.class, expected, "{payload}");
        }
    }

    #[test]
    fn deadline_overrides_tail_signature_and_unknown_exit_fails_closed() {
        let mut timed_out = evidence("codex", "connection refused", Some(1));
        timed_out.timed_out = true;
        assert_eq!(classify_attempt(timed_out).class, FailureClass::Timeout);

        assert_ne!(
            classify_attempt(evidence("codex", "timed out after waiting", Some(1))).class,
            FailureClass::Timeout
        );
        assert_eq!(
            classify_attempt(evidence("codex", "", None)).class,
            FailureClass::Crash
        );
    }

    #[test]
    fn generic_tool_noise_does_not_become_crash_without_nonzero_exit() {
        assert_eq!(
            classify_attempt(evidence("codex", "tool call failed", Some(0))).class,
            FailureClass::None
        );
    }

    #[test]
    fn classify_known_banner_case_insensitively() {
        let signatures = AgentErrorSignatures::defaults();
        assert_eq!(
            classify_error_line("Weekly limit reached (~100% of your plan)", &signatures),
            Some(AgentErrorKind::HarnessBanner)
        );
        assert_eq!(
            classify_error_line("CONNECTION ERROR.", &signatures),
            Some(AgentErrorKind::HarnessBanner)
        );
    }

    #[test]
    fn configured_signatures_match_ascii_and_unicode_case_insensitively() {
        let signatures = AgentErrorSignatures {
            signatures: vec!["Usage LIMIT".into(), "GRENZE ÜBERSCHRITTEN".into()],
        };
        assert_eq!(
            classify_error_line("weekly usage limit reached", &signatures),
            Some(AgentErrorKind::HarnessBanner)
        );
        assert_eq!(
            classify_error_line("grenze überschritten", &signatures),
            Some(AgentErrorKind::HarnessBanner)
        );
        assert_eq!(classify_error_line("ordinary output", &signatures), None);
    }

    #[test]
    fn empty_signatures_never_classify() {
        let signatures = AgentErrorSignatures::default();
        assert!(signatures.is_empty());
        assert_eq!(
            classify_error_line("Weekly limit reached", &signatures),
            None
        );
    }

    #[test]
    fn tool_call_noise_and_stack_traces_do_not_classify() {
        let signatures = AgentErrorSignatures::defaults();
        for line in [
            "Error: Command failed with no output",
            "● Fetch(https://example.test/api)",
            "Error: permission denied",
            "Error: authentication failed",
            "thread 'main' panicked at src/main.rs:12:4",
            "    at stack_frame (worker.rs:42:9)",
        ] {
            assert_eq!(classify_error_line(line, &signatures), None, "{line}");
        }

        // An invalid empty entry is harmless even when callers construct the
        // signatures directly instead of going through strict config validation.
        let empty_entry = AgentErrorSignatures {
            signatures: vec![String::new()],
        };
        assert_eq!(classify_error_line("ordinary output", &empty_entry), None);

        // Operators can still opt into an exact harness-specific phrase
        // without reintroducing the broad shipped defaults.
        let configured = AgentErrorSignatures {
            signatures: vec!["agent authentication failed".into()],
        };
        assert_eq!(
            classify_error_line("agent authentication failed", &configured),
            Some(AgentErrorKind::HarnessBanner)
        );
    }

    #[test]
    fn state_records_and_clears_the_last_error() {
        let mut state = AgentErrorState::default();
        assert!(!state.error_active);
        assert_eq!(state.last_signature, None);

        state.note_error("weekly limit");
        assert!(state.error_active);
        assert_eq!(state.last_signature.as_deref(), Some("weekly limit"));

        state.note_error("connection refused");
        assert_eq!(state.last_signature.as_deref(), Some("connection refused"));

        state.clear_on_resume();
        assert!(!state.error_active);
        assert_eq!(state.last_signature, None);
    }
}
