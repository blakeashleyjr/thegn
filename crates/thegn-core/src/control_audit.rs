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

/// Fixed stand-in emitted when the caller-supplied target exceeds
/// [`MAX_AUDIT_TARGET_BYTES`]. An oversized target is never truncated: a raw
/// prefix could cut a URL before the `@` that the log redactor needs to mask
/// userinfo, persisting credentials into the log.
pub const OVERSIZED_TARGET_MARKER: &str = "<oversized>";

/// `target` when it fits within [`MAX_AUDIT_TARGET_BYTES`], otherwise
/// [`OVERSIZED_TARGET_MARKER`].
pub fn bounded_target(target: &str) -> &str {
    if target.len() <= MAX_AUDIT_TARGET_BYTES {
        target
    } else {
        OVERSIZED_TARGET_MARKER
    }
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
    /// Either carried unchanged when at most [`MAX_AUDIT_TARGET_BYTES`] bytes,
    /// or replaced with [`OVERSIZED_TARGET_MARKER`] when built by
    /// [`AuditRecord::for_verb`].
    pub target: &'a str,
    /// The scope the capability requires — context for the outcome.
    pub scope: Scope,
    pub outcome: AuditOutcome,
}

impl<'a> AuditRecord<'a> {
    /// Build a record for `verb`, resolving the capability id + required scope
    /// from the catalog. `target` is the acted-on resource (or `""`); a target
    /// longer than [`MAX_AUDIT_TARGET_BYTES`] bytes becomes
    /// [`OVERSIZED_TARGET_MARKER`] rather than a truncated prefix.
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
    /// scope for) into the audit log. The record now bounds every target with a
    /// fixed marker rather than a raw prefix.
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
        assert_eq!(r.target, OVERSIZED_TARGET_MARKER);
        assert!(r.target.len() <= MAX_AUDIT_TARGET_BYTES);

        // A target one byte over the limit is replaced too, not truncated.
        let over = "c".repeat(MAX_AUDIT_TARGET_BYTES + 1);
        let r = AuditRecord::for_verb("", "", Verb::GitCommit, &over, AuditOutcome::Ok);
        assert_eq!(r.target, OVERSIZED_TARGET_MARKER);

        // A target at or under the limit is carried unchanged.
        let exact = "b".repeat(MAX_AUDIT_TARGET_BYTES);
        let r = AuditRecord::for_verb("", "", Verb::GitCommit, &exact, AuditOutcome::Ok);
        assert_eq!(r.target, exact);
    }

    /// Regression: truncating a target before redaction can cut a URL before
    /// the `@` that the log redactor needs to mask userinfo. An oversized URL
    /// whose `@` sits just past the byte cap must become the fixed marker, so
    /// no credential reaches the rendered/redacted audit text.
    #[test]
    fn oversized_target_cannot_expose_url_credentials() {
        let id = format!("https://alice:{}@example.test", "p".repeat(242));
        assert_eq!(id.find('@'), Some(MAX_AUDIT_TARGET_BYTES));
        let r = AuditRecord::for_verb(
            "pair_abc",
            "phone",
            Verb::ActionsInvoke,
            &id,
            AuditOutcome::NoScope,
        );
        assert_eq!(r.target, OVERSIZED_TARGET_MARKER);
        let rendered = format!(
            "pairing_id={} label={} capability={} scope={} resource={} outcome={}",
            r.pairing_id,
            r.label,
            r.capability,
            r.scope.as_str(),
            r.target,
            r.outcome.as_str(),
        );
        let redacted = crate::log_redact::redact_text(&rendered);
        assert!(!redacted.contains("alice"), "{redacted}");
        assert!(!redacted.contains("ppp"), "{redacted}");
        assert!(redacted.contains(OVERSIZED_TARGET_MARKER), "{redacted}");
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
    fn audit_record_target_is_bounded_and_utf8_safe() {
        let short =
            AuditRecord::for_verb("p", "l", Verb::GitCommit, "/w/feature", AuditOutcome::Ok);
        assert_eq!(short.target, "/w/feature");

        let long = "a".repeat(MAX_AUDIT_TARGET_BYTES + 44);
        let bounded = AuditRecord::for_verb("p", "l", Verb::GitCommit, &long, AuditOutcome::Ok);
        assert_eq!(bounded.target, OVERSIZED_TARGET_MARKER);
        assert!(bounded.target.len() <= MAX_AUDIT_TARGET_BYTES);

        // A three-byte character straddling the byte cap is dropped whole.
        let multibyte = "€".repeat(100);
        let bounded =
            AuditRecord::for_verb("p", "l", Verb::GitCommit, &multibyte, AuditOutcome::Ok);
        assert_eq!(bounded.target, OVERSIZED_TARGET_MARKER);
        assert!(bounded.target.is_char_boundary(bounded.target.len()));
    }
}
