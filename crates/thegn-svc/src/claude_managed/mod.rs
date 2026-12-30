//! Claude Managed Agents control-plane client (raw HTTP; there is no official
//! Rust SDK and thegn deliberately takes no Anthropic SDK dependency).
//!
//! The split mirrors the other provider clients: request shaping
//! ([`client::ApiRequest`] and the body types) and response parsing
//! (`parse_*`, [`events::SseParser`], [`events::parse_event`]) are pure and
//! unit-tested; [`client::ManagedClient`] is a thin async wrapper that applies
//! the shared provider HTTP policy (no redirects, bounded bodies through
//! `response_json`, the control and transfer concurrency gates).
//!
//! Parsing is lenient on unknown fields and strict on the fields thegn relies
//! on: a missing or mistyped required field is a [`ManagedError::BetaShape`]
//! naming that field, so a beta wire change fails loudly and specifically.
//!
//! The credential never appears in `Debug`, logs or error text: [`Credential`]
//! redacts itself and server error messages are scrubbed of it.

pub mod client;
pub mod events;
pub mod files;
pub mod github;
pub mod worker;

#[cfg(any(test, feature = "test-support"))]
pub mod fake;

use std::fmt;
use std::time::Duration;

/// The public Anthropic API authority.
pub const DEFAULT_API_BASE: &str = "https://api.anthropic.com";
/// `anthropic-version` sent on every request.
pub const ANTHROPIC_VERSION: &str = "2026-10-21";
/// `anthropic-beta` value that admits the Managed Agents endpoints.
pub const MANAGED_AGENTS_BETA: &str = "managed-agents-2026-04-01";
/// `anthropic-beta` value required with an OAuth bearer (`profile:` sources).
pub const OAUTH_BETA: &str = "oauth-2025-04-20";

pub(crate) const PROVIDER: &str = "claude-managed";

/// How the client authenticates. The secret is zeroized on drop and is never
/// rendered by `Debug`.
#[derive(Clone)]
pub enum Credential {
    /// An API key, sent as `x-api-key`.
    ApiKey(zeroize::Zeroizing<String>),
    /// An OAuth access token from a `profile:` source, sent as
    /// `Authorization: Bearer` together with `anthropic-beta: oauth-2025-04-20`.
    OAuth(zeroize::Zeroizing<String>),
}

impl Credential {
    pub fn api_key(key: impl Into<String>) -> Self {
        Self::ApiKey(zeroize::Zeroizing::new(key.into()))
    }

    pub fn oauth_bearer(token: impl Into<String>) -> Self {
        Self::OAuth(zeroize::Zeroizing::new(token.into()))
    }

    pub(crate) fn secret(&self) -> &str {
        match self {
            Self::ApiKey(s) | Self::OAuth(s) => s.as_str(),
        }
    }

    pub(crate) fn is_oauth(&self) -> bool {
        matches!(self, Self::OAuth(_))
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiKey(_) => f.write_str("ApiKey(<redacted>)"),
            Self::OAuth(_) => f.write_str("OAuth(<redacted>)"),
        }
    }
}

/// A typed Managed Agents failure. Carried inside `anyhow::Error`; callers
/// `downcast_ref::<ManagedError>()` to branch on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedError {
    /// 401/403, or an `authentication_error`/`permission_error` body.
    Auth {
        operation: String,
        status: u16,
    },
    /// The organization is out of credit.
    CreditBalanceTooLow {
        operation: String,
    },
    /// 429. `retry_after` is the server's `retry-after` (delta-seconds).
    RateLimited {
        operation: String,
        retry_after: Option<Duration>,
    },
    /// The session's dollar budget is spent; only settle events are accepted
    /// until the budget is raised or removed.
    BudgetReached {
        operation: String,
    },
    NotFound {
        operation: String,
    },
    /// 409 (for example a stale agent `version`).
    Conflict {
        operation: String,
    },
    /// The response did not have the shape thegn relies on.
    BetaShape {
        operation: String,
        field: String,
    },
    /// The GitHub token is a classic PAT, which cannot be limited to one
    /// repository. Refused before any request.
    ClassicGithubToken,
    /// Any other API error. `message` is scrubbed of the credential and
    /// truncated.
    Api {
        operation: String,
        status: u16,
        kind: String,
        message: String,
    },
}

impl fmt::Display for ManagedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auth { operation, status } => write!(
                f,
                "{PROVIDER}: {operation}: credentials refused (HTTP {status})"
            ),
            Self::CreditBalanceTooLow { operation } => write!(
                f,
                "{PROVIDER}: {operation}: credit balance too low; add credit to the organization"
            ),
            Self::RateLimited {
                operation,
                retry_after: Some(after),
            } => write!(
                f,
                "{PROVIDER}: {operation}: rate limited; retry after {}s",
                after.as_secs()
            ),
            Self::RateLimited {
                operation,
                retry_after: None,
            } => write!(f, "{PROVIDER}: {operation}: rate limited; retry later"),
            Self::BudgetReached { operation } => write!(
                f,
                "{PROVIDER}: {operation}: session budget reached; raise or remove the budget"
            ),
            Self::NotFound { operation } => write!(f, "{PROVIDER}: {operation}: not found"),
            Self::Conflict { operation } => write!(
                f,
                "{PROVIDER}: {operation}: conflict with the resource's current state"
            ),
            Self::BetaShape { operation, field } => write!(
                f,
                "{PROVIDER}: {operation}: unexpected response shape (field `{field}`); the beta API may have changed"
            ),
            Self::ClassicGithubToken => write!(
                f,
                "{PROVIDER}: github_token is a classic PAT; use a fine-grained token scoped to Contents read/write on one repository"
            ),
            Self::Api {
                operation,
                status,
                kind,
                message,
            } => {
                write!(f, "{PROVIDER}: {operation}: HTTP {status} {kind}")?;
                if !message.is_empty() {
                    write!(f, ": {message}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ManagedError {}

/// Longest server message kept in [`ManagedError::Api`].
const MESSAGE_CAP: usize = 200;

/// Replace every occurrence of `secret` in `text`, then cap its length.
pub(crate) fn scrub(text: &str, secret: &str) -> String {
    let replaced = if secret.is_empty() {
        text.to_string()
    } else {
        text.replace(secret, "<redacted>")
    };
    let mut out: String = replaced.chars().take(MESSAGE_CAP).collect();
    if replaced.chars().count() > MESSAGE_CAP {
        out.push('…');
    }
    out
}

/// Parse a `retry-after` header (delta-seconds only).
pub(crate) fn parse_retry_after(value: Option<&str>) -> Option<Duration> {
    let text = value?.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok().map(Duration::from_secs)
}

/// Map a non-success response to a [`ManagedError`]. Pure: `body` is the
/// decoded error envelope (`Null` when absent or undecodable).
pub(crate) fn classify_error(
    operation: &str,
    status: u16,
    retry_after: Option<&str>,
    body: &serde_json::Value,
    secret: &str,
) -> ManagedError {
    let error = body.get("error").unwrap_or(&serde_json::Value::Null);
    let kind = error
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let message = error
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let code = error
        .get("details")
        .and_then(|d| d.get("error_code"))
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let lower = message.to_ascii_lowercase();
    let operation = operation.to_string();

    if status == 401
        || status == 403
        || kind == "authentication_error"
        || kind == "permission_error"
    {
        return ManagedError::Auth { operation, status };
    }
    if kind == "billing_error" || lower.contains("credit balance") {
        return ManagedError::CreditBalanceTooLow { operation };
    }
    if status == 429 || kind == "rate_limit_error" {
        return ManagedError::RateLimited {
            operation,
            retry_after: parse_retry_after(retry_after),
        };
    }
    if code == "budget_reached"
        || kind == "budget_reached_error"
        || (lower.contains("budget") && lower.contains("reached"))
    {
        return ManagedError::BudgetReached { operation };
    }
    if status == 404 || kind == "not_found_error" {
        return ManagedError::NotFound { operation };
    }
    if status == 409 || kind == "conflict_error" {
        return ManagedError::Conflict { operation };
    }
    ManagedError::Api {
        operation,
        status,
        kind: if kind.is_empty() {
            "error".to_string()
        } else {
            scrub(kind, secret)
        },
        message: scrub(message, secret),
    }
}

/// Required-field kinds for [`require`].
#[derive(Clone, Copy)]
pub(crate) enum Field {
    Str,
    U64,
    Array,
}

/// Check that `value` is an object carrying each named field with the given
/// kind; the first failure names the field.
pub(crate) fn require(
    operation: &str,
    value: &serde_json::Value,
    fields: &[(&str, Field)],
) -> Result<(), ManagedError> {
    let shape = |field: &str| ManagedError::BetaShape {
        operation: operation.to_string(),
        field: field.to_string(),
    };
    if !value.is_object() {
        return Err(shape("<root>"));
    }
    for (name, kind) in fields {
        let v = value.get(*name).ok_or_else(|| shape(name))?;
        let ok = match kind {
            Field::Str => v.is_string(),
            Field::U64 => v.is_u64(),
            Field::Array => v.is_array(),
        };
        if !ok {
            return Err(shape(name));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KEY: &str = "sk-ant-api03-SECRETSECRETSECRET";

    #[test]
    fn credential_debug_redacts_both_kinds() {
        let api = format!("{:?}", Credential::api_key(KEY));
        let oauth = format!("{:?}", Credential::oauth_bearer(KEY));
        assert!(!api.contains(KEY) && api.contains("redacted"));
        assert!(!oauth.contains(KEY) && oauth.contains("redacted"));
    }

    fn envelope(kind: &str, message: &str) -> serde_json::Value {
        json!({"type": "error", "error": {"type": kind, "message": message}, "request_id": "req_1"})
    }

    #[test]
    fn error_mapping_table() {
        let op = "op";
        let cases: Vec<(u16, Option<&str>, serde_json::Value, ManagedError)> = vec![
            (
                401,
                None,
                envelope("authentication_error", "invalid x-api-key"),
                ManagedError::Auth {
                    operation: op.into(),
                    status: 401,
                },
            ),
            (
                403,
                None,
                envelope("permission_error", "nope"),
                ManagedError::Auth {
                    operation: op.into(),
                    status: 403,
                },
            ),
            (
                400,
                None,
                envelope(
                    "invalid_request_error",
                    "Your credit balance is too low to access the Anthropic API.",
                ),
                ManagedError::CreditBalanceTooLow {
                    operation: op.into(),
                },
            ),
            (
                402,
                None,
                envelope("billing_error", "pay up"),
                ManagedError::CreditBalanceTooLow {
                    operation: op.into(),
                },
            ),
            (
                429,
                Some("7"),
                envelope("rate_limit_error", "slow down"),
                ManagedError::RateLimited {
                    operation: op.into(),
                    retry_after: Some(Duration::from_secs(7)),
                },
            ),
            (
                429,
                Some("Wed, 21 Oct 2026 07:28:00 GMT"),
                serde_json::Value::Null,
                ManagedError::RateLimited {
                    operation: op.into(),
                    retry_after: None,
                },
            ),
            (
                400,
                None,
                json!({"error": {"type": "invalid_request_error", "message": "x", "details": {"error_code": "budget_reached"}}}),
                ManagedError::BudgetReached {
                    operation: op.into(),
                },
            ),
            (
                400,
                None,
                envelope(
                    "invalid_request_error",
                    "Session budget reached; only settle events are accepted",
                ),
                ManagedError::BudgetReached {
                    operation: op.into(),
                },
            ),
            (
                404,
                None,
                envelope("not_found_error", "no such session"),
                ManagedError::NotFound {
                    operation: op.into(),
                },
            ),
            (
                409,
                None,
                envelope("conflict_error", "stale version"),
                ManagedError::Conflict {
                    operation: op.into(),
                },
            ),
            (
                529,
                None,
                envelope("overloaded_error", "busy"),
                ManagedError::Api {
                    operation: op.into(),
                    status: 529,
                    kind: "overloaded_error".into(),
                    message: "busy".into(),
                },
            ),
            (
                500,
                None,
                serde_json::Value::Null,
                ManagedError::Api {
                    operation: op.into(),
                    status: 500,
                    kind: "error".into(),
                    message: String::new(),
                },
            ),
        ];
        for (status, after, body, want) in cases {
            assert_eq!(
                classify_error(op, status, after, &body, KEY),
                want,
                "status {status} body {body}"
            );
        }
    }

    #[test]
    fn api_error_text_never_carries_the_key() {
        let body = envelope("invalid_request_error", &format!("bad key {KEY} given"));
        let err = classify_error("create session", 400, None, &body, KEY);
        let text = format!("{err} {err:?}");
        assert!(!text.contains(KEY), "{text}");
        assert!(text.contains("<redacted>"));
    }

    #[test]
    fn require_names_the_missing_or_mistyped_field() {
        let v = json!({"id": "agent_1", "version": "two"});
        let err = require(
            "get agent",
            &v,
            &[("id", Field::Str), ("version", Field::U64)],
        )
        .unwrap_err();
        assert_eq!(
            err,
            ManagedError::BetaShape {
                operation: "get agent".into(),
                field: "version".into()
            }
        );
        assert!(err.to_string().contains("`version`"));
        let err = require("x", &json!([]), &[("id", Field::Str)]).unwrap_err();
        assert!(matches!(err, ManagedError::BetaShape { field, .. } if field == "<root>"));
    }

    #[test]
    fn scrub_caps_long_messages() {
        let long = "a".repeat(500);
        let out = scrub(&long, KEY);
        assert_eq!(out.chars().count(), MESSAGE_CAP + 1);
    }
}
