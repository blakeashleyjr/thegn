//! Response classification: what should routing do with a backend's reply.
//!
//! Port of `failKind` / `classifyResponse` / `errorBodyMessage` /
//! `isAuthExhaustionReason` / `errorBodySnippet` from `main.go`.
//!
//! Cooldown ([`FailKind::Exhausted`]) is reserved for genuine availability
//! problems — rate limits (429/402), auth/credit/billing errors, and upstream
//! outages (5xx) — so the backend is skipped until it recovers. Everything else
//! that isn't a usable 2xx is [`FailKind::Soft`]: a request-specific problem
//! where the backend is healthy and only *this* request failed, so it falls
//! through now but stays eligible for the next request.

/// What routing should do with a backend's HTTP response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailKind {
    /// Usable 2xx — return it to the client.
    Serve,
    /// Request-specific failure — fall through, NO cooldown (retry next request).
    Soft,
    /// Availability failure — fall through AND cool the backend down.
    Exhausted,
}

/// Extracts an OpenAI-style error (`message` + `code` + `type`) from a response
/// body, lowercased and joined for keyword matching. Returns `None` when the
/// body has no error object. Returns `None` when the `error` member is absent or
/// null. Mirrors `errorBodyMessage`. A bare string `error`
/// (`{"error": "insufficient credits"}`, used by several
/// OpenAI-compatible gateways) is taken as the message itself, so its text
/// still reaches the availability keyword match.
pub fn error_body_message(body: &[u8]) -> Option<String> {
    error_member(body).map(|err| error_message(&err))
}

/// The non-null top-level `error` member of a JSON object body, if any.
///
/// Only that one member is materialized: every other member is skipped by the
/// parser without being built into a `serde_json::Value`, so classifying a
/// large served completion does not allocate a DOM of the whole body.
fn error_member(body: &[u8]) -> Option<serde_json::Value> {
    serde_json::from_slice::<ErrorProbe>(body)
        .ok()?
        .0
        .filter(|err| !err.is_null())
}

/// Lowercased, trimmed keyword-matching text for an `error` member: a bare
/// string is the message itself; an object joins `message`, `code`, `type`.
fn error_message(err: &serde_json::Value) -> String {
    if let Some(message) = err.as_str() {
        return message.trim().to_lowercase();
    }
    let field = |k: &str| err.get(k).and_then(|x| x.as_str()).unwrap_or("");
    let joined = format!("{} {} {}", field("message"), field("code"), field("type"));
    joined.trim().to_lowercase()
}

/// Deserializes a JSON object, keeping only its last top-level `error` member.
/// Non-object JSON fails to deserialize, like a `Value` lookup finding nothing.
struct ErrorProbe(Option<serde_json::Value>);

impl<'de> serde::Deserialize<'de> for ErrorProbe {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ProbeVisitor;

        impl<'de> serde::de::Visitor<'de> for ProbeVisitor {
            type Value = ErrorProbe;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<ErrorProbe, A::Error> {
                let mut error = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "error" {
                        error = Some(map.next_value::<serde_json::Value>()?);
                    } else {
                        map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(ErrorProbe(error))
            }
        }

        deserializer.deserialize_map(ProbeVisitor)
    }
}

/// Renders a short single-line excerpt of an upstream error body (whitespace
/// collapsed, truncated to 200 chars) for fall-through logs. Mirrors
/// `errorBodySnippet`.
pub fn error_body_snippet(body: &[u8]) -> String {
    let s = String::from_utf8_lossy(body);
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_log_message(&collapsed, 200)
}

/// Truncates a log message to `max` chars, appending an ellipsis when cut.
fn truncate_log_message(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max).collect();
    format!("{truncated}…")
}

/// Decides how routing should treat a backend's HTTP response. Mirrors
/// `classifyResponse`. Empty completions are classified [`FailKind::Soft`] by the
/// caller (detection needs the streaming flag and lives in the I/O layer).
pub fn classify_response(status_code: u16, body: &[u8]) -> (FailKind, String) {
    match status_code {
        429 => return (FailKind::Exhausted, "HTTP 429 (rate limit)".into()),
        402 => return (FailKind::Exhausted, "HTTP 402 (payment)".into()),
        401 | 403 => return (FailKind::Exhausted, format!("HTTP {status_code} (auth)")),
        _ => {}
    }

    // Parse the body once; only its `error` member is materialized.
    if let Some(err) = error_member(body) {
        let m = &error_message(&err);
        const AVAILABILITY_KEYWORDS: &[&str] = &[
            "insufficient_quota",
            "out of credits",
            "credit",
            "billing",
            "payment required",
            "rate limit",
            "rate_limit",
            "quota",
            "exhausted",
            "invalid api key",
            "unauthorized",
            "forbidden",
            "model is not supported",
            "not supported when using",
        ];
        let bare_string_error = err.is_string();
        let clear_bare_string_signals: &[&str] = &[
            "insufficient credit",
            "insufficient_quota",
            "insufficient quota",
            "out of credit",
            "credit balance",
            "credits exhausted",
            "billing issue",
            "billing error",
            "payment required",
            "rate limit exceeded",
            "rate_limit_exceeded",
            "too many requests",
            "quota exceeded",
            "quota exhausted",
            "invalid api key",
            "unauthorized",
            "forbidden",
        ];
        let availability = if bare_string_error {
            clear_bare_string_signals.iter().any(|kw| m.contains(kw))
        } else {
            AVAILABILITY_KEYWORDS.iter().any(|kw| m.contains(kw))
        };
        if availability {
            return (
                FailKind::Exhausted,
                format!("HTTP {status_code} (upstream availability error)"),
            );
        }
        // An error body on a 2xx that isn't account/availability related is
        // request-specific — fall through without a cooldown.
        if (200..300).contains(&status_code) {
            return (FailKind::Soft, m.clone());
        }
    }

    if status_code >= 500 {
        return (
            FailKind::Exhausted,
            format!("HTTP {status_code} (upstream outage)"),
        );
    }

    // Any other non-2xx status (4xx client errors and 1xx/3xx redirects): never
    // serve it as a completion, and fall through without cooling down the lane.
    if !(200..300).contains(&status_code) {
        let snippet = error_body_snippet(body);
        return if snippet.is_empty() {
            (FailKind::Soft, format!("HTTP {status_code}"))
        } else {
            (FailKind::Soft, format!("HTTP {status_code}: {snippet}"))
        };
    }

    (FailKind::Serve, String::new())
}

/// Whether an exhaustion reason is auth-class (401/403 or an auth/credential
/// message) rather than a transient rate limit/outage or payment problem.
/// Mirrors `isAuthExhaustionReason`.
pub fn is_auth_exhaustion_reason(reason: &str) -> bool {
    let r = reason.to_lowercase();
    r.contains("(auth)")
        || contains_status_code(&r, "401")
        || contains_status_code(&r, "403")
        || r.contains("unauthorized")
        || r.contains("forbidden")
        || r.contains("invalid api key")
}

/// Whether `code` appears in `haystack` as a standalone number, not as part of
/// a longer digit run (a request id `req_14012` or a port `4030` is not a 401
/// or a 403).
fn contains_status_code(haystack: &str, code: &str) -> bool {
    let bytes = haystack.as_bytes();
    haystack.match_indices(code).any(|(start, _)| {
        let end = start + code.len();
        let word_before =
            start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let word_after = bytes
            .get(end)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
        !word_before && !word_after
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_clean_2xx() {
        let (k, reason) = classify_response(200, br#"{"choices":[]}"#);
        assert_eq!(k, FailKind::Serve);
        assert!(reason.is_empty());
    }

    #[test]
    fn rate_limit_codes_exhaust() {
        let (k, r) = classify_response(429, br#"{"error":{"message":"slow down"}}"#);
        assert_eq!(k, FailKind::Exhausted);
        assert!(r.contains("rate limit"));
        // Upstream body text never reaches the reason (it is shown on /healthz).
        assert!(!r.contains("slow down"));
        let (k, _) = classify_response(402, b"");
        assert_eq!(k, FailKind::Exhausted);
    }

    #[test]
    fn auth_codes_exhaust() {
        let (k, r) = classify_response(401, b"");
        assert_eq!(k, FailKind::Exhausted);
        assert!(r.contains("auth"));
        assert_eq!(classify_response(403, b"").0, FailKind::Exhausted);
    }

    #[test]
    fn exhausted_health_reason_does_not_include_upstream_error_text() {
        let payload = br#"{"error":"Bearer private-fixture"}"#;
        let (kind, reason) = classify_response(401, payload);
        assert_eq!(kind, FailKind::Exhausted);
        assert_eq!(reason, "HTTP 401 (auth)");
        assert!(!reason.contains("private-fixture"));
    }

    #[test]
    fn bare_string_field_mentions_are_soft_but_credit_exhaustion_exhausts() {
        let (kind, _) = classify_response(
            400,
            br#"{"error":"tool field credit_card_number must be a string"}"#,
        );
        assert_eq!(kind, FailKind::Soft);
        let (kind, _) =
            classify_response(400, br#"{"error":"quota_limit field must be a number"}"#);
        assert_eq!(kind, FailKind::Soft);
        let (kind, _) =
            classify_response(400, br#"{"error":"Insufficient credits for this account"}"#);
        assert_eq!(kind, FailKind::Exhausted);
    }

    #[test]
    fn outage_request_id_does_not_change_health_backoff_class() {
        let (kind, reason) = classify_response(503, b"request req_14012 failed");
        assert_eq!(kind, FailKind::Exhausted);
        assert_eq!(reason, "HTTP 503 (upstream outage)");
        assert!(!reason.contains("req_14012"));
    }

    #[test]
    fn availability_keyword_in_body_exhausts() {
        let (k, _) = classify_response(200, br#"{"error":{"message":"insufficient_quota"}}"#);
        assert_eq!(k, FailKind::Exhausted);
    }

    #[test]
    fn unrelated_2xx_error_is_soft() {
        let (k, m) = classify_response(200, br#"{"error":{"message":"weird thing"}}"#);
        assert_eq!(k, FailKind::Soft);
        assert_eq!(m, "weird thing");
    }

    #[test]
    fn server_error_exhausts_without_exposing_body() {
        let (k, r) = classify_response(503, b"upstream  is   down");
        assert_eq!(k, FailKind::Exhausted);
        assert_eq!(r, "HTTP 503 (upstream outage)");
    }

    #[test]
    fn other_4xx_is_soft() {
        let (k, r) = classify_response(400, br#"bad request body"#);
        assert_eq!(k, FailKind::Soft);
        assert!(r.contains("400"));
    }

    #[test]
    fn auth_reason_detection() {
        assert!(is_auth_exhaustion_reason("HTTP 401 (auth)"));
        assert!(is_auth_exhaustion_reason("invalid api key"));
        assert!(is_auth_exhaustion_reason("Forbidden"));
        assert!(!is_auth_exhaustion_reason("HTTP 429 (rate limit)"));
    }

    #[test]
    fn auth_reason_ignores_status_digits_inside_longer_numbers() {
        // An outage whose body snippet carries a request id or port with "401"
        // or "403" inside it is not an auth failure.
        assert!(!is_auth_exhaustion_reason(
            "HTTP 503 (upstream outage): request req_14012 failed"
        ));
        assert!(!is_auth_exhaustion_reason(
            "HTTP 502 (upstream outage): connect to 10.0.0.1:4030 refused"
        ));
        assert!(!is_auth_exhaustion_reason(
            "HTTP 503 (upstream outage): request req_401 failed"
        ));
        assert!(is_auth_exhaustion_reason("quota exhausted 401 unpaid"));
        assert!(is_auth_exhaustion_reason("error 403"));
    }

    #[test]
    fn string_error_body_is_classified_by_its_text() {
        let body = br#"{"error":"Insufficient credits for this request"}"#;
        assert_eq!(
            error_body_message(body).as_deref(),
            Some("insufficient credits for this request")
        );
        let (k, r) = classify_response(200, body);
        assert_eq!(k, FailKind::Exhausted);
        assert_eq!(r, "HTTP 200 (upstream availability error)");
        let (k, r) = classify_response(200, br#"{"error":"bad tool schema"}"#);
        assert_eq!(k, FailKind::Soft);
        assert_eq!(r, "bad tool schema");
    }

    #[test]
    fn error_body_message_none_for_null_or_missing() {
        assert!(error_body_message(br#"{"error": null}"#).is_none());
        assert!(error_body_message(br#"{"foo": 1}"#).is_none());
        assert!(error_body_message(b"not json").is_none());
    }

    #[test]
    fn server_error_without_body_has_no_snippet() {
        let (k, r) = classify_response(500, b"");
        assert_eq!(k, FailKind::Exhausted);
        assert_eq!(r, "HTTP 500 (upstream outage)");
    }

    #[test]
    fn other_4xx_without_body() {
        let (k, r) = classify_response(404, b"");
        assert_eq!(k, FailKind::Soft);
        assert_eq!(r, "HTTP 404");
    }

    #[test]
    fn redirect_is_soft_not_served() {
        let (k, r) = classify_response(302, b"");
        assert_eq!(k, FailKind::Soft);
        assert_eq!(r, "HTTP 302");
        let (k, _) = classify_response(304, b"");
        assert_eq!(k, FailKind::Soft);
    }

    #[test]
    fn classification_skips_unrelated_members_without_materializing_them() {
        // Only the `error` member is built into a `Value`; every other member
        // is skipped. A full-DOM parse of the body hits serde_json's 128-level
        // recursion limit on the unrelated `pad` member and loses the error,
        // serving an exhausted lane's reply as a completion.
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        let body = format!(r#"{{"pad":{deep},"error":{{"message":"insufficient_quota"}}}}"#);
        assert_eq!(
            error_body_message(body.as_bytes()).as_deref(),
            Some("insufficient_quota")
        );
        assert_eq!(
            classify_response(200, body.as_bytes()).0,
            FailKind::Exhausted
        );
        // A large served completion with no error member is still served.
        let choices = "{\"text\":\"token\"},".repeat(10_000);
        let ok = format!(r#"{{"id":"x","choices":[{choices}{{}}],"usage":{{}}}}"#);
        assert_eq!(classify_response(200, ok.as_bytes()).0, FailKind::Serve);
        // Duplicate keys keep the last value, as a `Value` object does; a
        // non-object body and a null error carry no message.
        let dup = br#"{"error":"insufficient credits","error":null}"#;
        assert!(error_body_message(dup).is_none());
        assert!(error_body_message(br#"[{"error":"quota"}]"#).is_none());
        assert!(error_body_message(br#""error""#).is_none());
        assert_eq!(classify_response(200, br#"[1]"#).0, FailKind::Serve);
    }

    #[test]
    fn snippet_truncates() {
        let long = "x".repeat(500);
        let s = error_body_snippet(long.as_bytes());
        assert!(s.chars().count() <= 201); // 200 + ellipsis
        assert!(s.ends_with('…'));
    }
}
