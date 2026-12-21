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

/// Longest `target` an audit record carries, in bytes. The target is
/// caller-supplied (a session id, a worktree path, an action id) and reaches
/// the record before, or without, a successful authorization, so it is bounded
/// here rather than by each adapter: one request must not be able to write a
/// request-body-sized line into the audit log.
pub const MAX_AUDIT_TARGET_BYTES: usize = 256;

/// `target` cut to at most [`MAX_AUDIT_TARGET_BYTES`], on a char boundary.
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
    /// At most [`MAX_AUDIT_TARGET_BYTES`] when built by [`AuditRecord::for_verb`].
    pub target: &'a str,
    /// The scope the capability requires — context for the outcome.
    pub scope: Scope,
    pub outcome: AuditOutcome,
}

impl<'a> AuditRecord<'a> {
    /// Build a record for `verb`, resolving the capability id + required scope
    /// from the catalog. `target` is the acted-on resource (or `""`),
    /// truncated to [`MAX_AUDIT_TARGET_BYTES`].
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

    /// Regression: the HTTP adapter capped only some of its audit targets, and
    /// the in-process and Lead paths none, so an authenticated caller could
    /// write a request-body-sized `resource` (an `actions.invoke` id it has no
    /// scope for) into the audit log. The record now bounds every target.
    #[test]
    fn record_bounds_an_oversized_target() {
        let huge = "a".repeat(2 * 1024 * 1024);
        let r = AuditRecord::for_verb(
            "pair_abc",
            "phone",
            Verb::ActionsInvoke,
            &huge,
            AuditOutcome::NoScope,
        );
        assert_eq!(r.target.len(), MAX_AUDIT_TARGET_BYTES);
        assert!(huge.starts_with(r.target));

        // A multi-byte char straddling the limit is dropped whole, never split.
        let straddling = format!("{}{}tail", "a".repeat(MAX_AUDIT_TARGET_BYTES - 1), '\u{e9}');
        let r = AuditRecord::for_verb("", "", Verb::FolderAssign, &straddling, AuditOutcome::Ok);
        assert_eq!(r.target.len(), MAX_AUDIT_TARGET_BYTES - 1);
        assert!(r.target.bytes().all(|b| b == b'a'));

        // A target at or under the limit is carried unchanged.
        let exact = "b".repeat(MAX_AUDIT_TARGET_BYTES);
        let r = AuditRecord::for_verb("", "", Verb::GitCommit, &exact, AuditOutcome::Ok);
        assert_eq!(r.target, exact);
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
}
