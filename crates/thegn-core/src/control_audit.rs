//! The control-plane audit record — a pure, tested description of one mutating
//! control call (or auth rejection) for the `thegn::control::audit` tracing
//! target.
//!
//! The transport adapters (HTTP/gRPC) build a record from the caller's
//! [`AuthCtx`](../../thegn_svc/control/auth) + the verb and emit it via tracing,
//! which is free when no subscriber is installed and file-persisted when
//! `THEGN_LOG` is set. The record NEVER carries a token secret — only the public
//! pairing-id half is ever in scope at handler level. Keeping the field set here
//! (pure `thegn-core`) puts it under the coverage gate.

use crate::control::{Scope, Verb, required_scope};

/// The outcome of an audited control call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditOutcome {
    /// The call was authorized and dispatched.
    Ok,
    /// A previously completed idempotent request was returned without
    /// dispatching the action again.
    Replayed,
    /// The caller's token lacked the capability's required scope.
    NoScope,
    /// No credential, or an invalid/revoked/expired one.
    Unauthorized,
    /// The action itself failed after authorization.
    Error,
    /// A Lead-confined caller asked for something the Lead may not do
    /// (`thegn_core::lead_confine`).
    LeadConfined,
    /// A device credential's stored policy refused the request.
    DevicePolicy,
}

impl AuditOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            AuditOutcome::Ok => "ok",
            AuditOutcome::Replayed => "replayed",
            AuditOutcome::NoScope => "no_scope",
            AuditOutcome::Unauthorized => "unauthorized",
            AuditOutcome::Error => "error",
            AuditOutcome::LeadConfined => "lead_confined",
            AuditOutcome::DevicePolicy => "device_policy",
        }
    }
}

/// Whether a verb's invocations are audited: every call whose required scope is
/// anything other than `read`. Other read verbs are not audited; auth
/// rejections are audited separately at the adapter.
pub fn is_audited(verb: Verb) -> bool {
    required_scope(verb) != Scope::Read
}

/// Longest audit target kept in a record, in bytes. Mirrors the HTTP adapter's
/// resource cap so no transport can log an unbounded request target.
const MAX_AUDIT_TARGET_BYTES: usize = 256;

fn bounded_target(target: &str) -> &str {
    let mut end = target.len().min(MAX_AUDIT_TARGET_BYTES);
    while !target.is_char_boundary(end) {
        end -= 1;
    }
    &target[..end]
}

/// One audit record. Borrows its strings — built at the handler and emitted
/// immediately, never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord<'a> {
    /// The caller's PUBLIC pairing id — safe to log by design; never a secret.
    pub pairing_id: &'a str,
    /// The caller's human label.
    pub label: &'a str,
    /// The capability id being invoked (`<domain>.<action>`).
    pub capability: &'static str,
    /// The target resource (session id / worktree path / pairing id); may be "".
    pub target: &'a str,
    /// The scope the capability requires — context for the outcome.
    pub scope: Scope,
    pub outcome: AuditOutcome,
}

impl<'a> AuditRecord<'a> {
    /// Build a record for `verb`, resolving the capability id + required scope
    /// from the catalog. `target` is the acted-on resource (or `""`).
    pub fn for_verb(
        pairing_id: &'a str,
        label: &'a str,
        verb: Verb,
        target: &'a str,
        outcome: AuditOutcome,
    ) -> Self {
        let capability = crate::capability::for_verb(verb)
            .map(|c| c.id.as_str())
            .unwrap_or("");
        Self {
            pairing_id,
            label,
            capability,
            target: bounded_target(target),
            scope: required_scope(verb),
            outcome,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutating_and_network_fetch_verbs_are_audited() {
        assert!(is_audited(Verb::GitCommit));
        assert!(is_audited(Verb::FolderAssign));
        assert!(is_audited(Verb::WorktreeSandboxProfileSet));
        assert!(!is_audited(Verb::WorktreeSandboxProfile));
        assert!(is_audited(Verb::SendInput));
        assert!(is_audited(Verb::Shutdown));
        assert!(is_audited(Verb::PreviewFetch));
        assert!(!is_audited(Verb::ListSessions));
        assert!(!is_audited(Verb::Me));
    }

    #[test]
    fn record_resolves_capability_and_scope_and_carries_no_secret() {
        let r = AuditRecord::for_verb(
            "pair_abc",
            "phone",
            Verb::GitCommit,
            "/w/feature",
            AuditOutcome::Ok,
        );
        assert_eq!(r.capability, "git.commit");
        assert_eq!(r.scope, Scope::Git);
        assert_eq!(r.pairing_id, "pair_abc");
        assert_eq!(r.target, "/w/feature");
        assert_eq!(r.outcome.as_str(), "ok");
        // The record only ever holds the public id half — there is no field a
        // token secret could be placed in.
    }

    #[test]
    fn outcome_strings_are_stable() {
        assert_eq!(AuditOutcome::Ok.as_str(), "ok");
        assert_eq!(AuditOutcome::Replayed.as_str(), "replayed");
        assert_eq!(AuditOutcome::NoScope.as_str(), "no_scope");
        assert_eq!(AuditOutcome::Unauthorized.as_str(), "unauthorized");
        assert_eq!(AuditOutcome::Error.as_str(), "error");
        assert_eq!(AuditOutcome::LeadConfined.as_str(), "lead_confined");
    }

    #[test]
    fn device_policy_outcome_has_a_stable_string() {
        assert_eq!(AuditOutcome::DevicePolicy.as_str(), "device_policy");
    }

    #[test]
    fn audit_record_target_is_bounded_on_a_char_boundary() {
        let short =
            AuditRecord::for_verb("p", "l", Verb::GitCommit, "/w/feature", AuditOutcome::Ok);
        assert_eq!(short.target, "/w/feature");

        let long = "a".repeat(MAX_AUDIT_TARGET_BYTES + 44);
        let bounded = AuditRecord::for_verb("p", "l", Verb::GitCommit, &long, AuditOutcome::Ok);
        assert_eq!(bounded.target.len(), MAX_AUDIT_TARGET_BYTES);
        assert!(long.starts_with(bounded.target));

        // A three-byte character straddling the byte cap is dropped whole.
        let multibyte = "€".repeat(100);
        let bounded =
            AuditRecord::for_verb("p", "l", Verb::GitCommit, &multibyte, AuditOutcome::Ok);
        assert_eq!(bounded.target.len(), 255);
        assert_eq!(bounded.target.chars().count(), 85);
        assert!(multibyte.starts_with(bounded.target));
    }
}
