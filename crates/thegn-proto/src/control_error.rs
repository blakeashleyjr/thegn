//! Stable, transport-independent error codes for the control plane.
//!
//! The HTTP adapter exposes these identifiers beside its existing human-readable
//! message. Keeping the vocabulary in core lets each transport project the same
//! error taxonomy without depending on a particular protocol.

use serde::{Deserialize, Serialize};

/// Machine-readable control-plane error identifiers. Unknown values are
/// retained as a safe generic error by older clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ControlErrorCode {
    NotFound,
    NoScope,
    Conflict,
    Unimplemented,
    Internal,
    Unauthorized,
    BadRequest,
    // Added when THE-34's code taxonomy met main's wider `ControlError` set:
    // these three variants existed as errors with no stable identifier, and
    // collapsing them into `Internal` would have defeated the point of a
    // machine-readable taxonomy. `InvalidArgument` maps onto the existing
    // `BadRequest` rather than adding a fourth synonym.
    FailedPrecondition,
    ResourceExhausted,
    Unavailable,
    /// The bearer token is genuine but has not been approved by the operator
    /// yet (`[serve] require_approval`). Distinct from [`Self::Unauthorized`]
    /// so a client keeps its token and waits instead of discarding it.
    PendingApproval,
    ActionLocal,
    ActionHostOnly,
    ActionCatalogMissing,
    /// Pairing lacks permission for a user-level view topic.
    ForbiddenTopic,
    /// The same idempotency key is still executing: wait and ask again with the
    /// same key (`409`, retryable).
    InProgress,
    /// A connection, stream or search slot limit was reached; nothing ran
    /// (`429`, retryable, with `Retry-After`).
    RateLimited,
    /// The request may or may not have taken effect (a restart interrupted it):
    /// inspect before acting again (`503`, never retryable as-is).
    OutcomeUnknown,
    /// The resource existed and was removed: stop asking (`410`).
    Gone,
    /// The operation behind this idempotency key already ran, but its reply
    /// carried a secret and was never stored, so it cannot be replayed
    /// (`409`, never retryable: do not run it again, read the resulting
    /// state, or mint a new key if a fresh one is wanted).
    AlreadyApplied,
    #[serde(other)]
    Unknown,
}

impl ControlErrorCode {
    /// Every code assigned a stable wire identifier, in serialized order.
    pub const ALL: &'static [Self] = &[
        Self::NotFound,
        Self::NoScope,
        Self::Conflict,
        Self::Unimplemented,
        Self::Internal,
        Self::Unauthorized,
        Self::BadRequest,
        Self::FailedPrecondition,
        Self::ResourceExhausted,
        Self::Unavailable,
        Self::PendingApproval,
        Self::ActionLocal,
        Self::ActionHostOnly,
        Self::ActionCatalogMissing,
        Self::ForbiddenTopic,
        Self::InProgress,
        Self::RateLimited,
        Self::OutcomeUnknown,
        Self::Gone,
        Self::AlreadyApplied,
    ];

    /// The stable wire identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::NoScope => "no_scope",
            Self::Conflict => "conflict",
            Self::Unimplemented => "unimplemented",
            Self::Internal => "internal",
            Self::Unauthorized => "unauthorized",
            Self::BadRequest => "bad_request",
            Self::FailedPrecondition => "failed_precondition",
            Self::ResourceExhausted => "resource_exhausted",
            Self::Unavailable => "unavailable",
            Self::PendingApproval => "pending_approval",
            Self::ActionLocal => "action_local",
            Self::ActionHostOnly => "action_host_only",
            Self::ActionCatalogMissing => "action_catalog_missing",
            Self::ForbiddenTopic => "forbidden_topic",
            Self::InProgress => "in_progress",
            Self::RateLimited => "rate_limited",
            Self::OutcomeUnknown => "outcome_unknown",
            Self::Gone => "gone",
            Self::AlreadyApplied => "already_applied",
            Self::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for ControlErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_error_codes_have_stable_ids() {
        let expected = [
            (ControlErrorCode::NotFound, "not_found"),
            (ControlErrorCode::NoScope, "no_scope"),
            (ControlErrorCode::Conflict, "conflict"),
            (ControlErrorCode::Unimplemented, "unimplemented"),
            (ControlErrorCode::Internal, "internal"),
            (ControlErrorCode::Unauthorized, "unauthorized"),
            (ControlErrorCode::BadRequest, "bad_request"),
            (ControlErrorCode::FailedPrecondition, "failed_precondition"),
            (ControlErrorCode::ResourceExhausted, "resource_exhausted"),
            (ControlErrorCode::Unavailable, "unavailable"),
            (ControlErrorCode::PendingApproval, "pending_approval"),
            (ControlErrorCode::ActionLocal, "action_local"),
            (ControlErrorCode::ActionHostOnly, "action_host_only"),
            (
                ControlErrorCode::ActionCatalogMissing,
                "action_catalog_missing",
            ),
            (ControlErrorCode::ForbiddenTopic, "forbidden_topic"),
            (ControlErrorCode::InProgress, "in_progress"),
            (ControlErrorCode::RateLimited, "rate_limited"),
            (ControlErrorCode::OutcomeUnknown, "outcome_unknown"),
            (ControlErrorCode::Gone, "gone"),
            (ControlErrorCode::AlreadyApplied, "already_applied"),
        ];
        assert_eq!(ControlErrorCode::ALL, &expected.map(|(code, _)| code));
        for (code, id) in expected {
            assert_eq!(code.as_str(), id);
            assert_eq!(code.to_string(), id);
            assert_eq!(serde_json::to_string(&code).unwrap(), format!("\"{id}\""));
            assert_eq!(
                serde_json::from_str::<ControlErrorCode>(&format!("\"{id}\"")).unwrap(),
                code
            );
        }
    }

    #[test]
    fn unknown_control_error_codes_are_tolerated() {
        assert_eq!(
            serde_json::from_str::<ControlErrorCode>(r#""future_code""#).unwrap(),
            ControlErrorCode::Unknown
        );
    }
}
