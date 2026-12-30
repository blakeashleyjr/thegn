//! The authorise-and-audit step of `actions.invoke`, shared by every transport.
//!
//! HTTP and the in-process [`ControlHandle`](../../../thegn_host) both call
//! [`authorize_invoke`] with the caller's [`AuthCtx`]; neither carries its own
//! copy of the rule. The requirement list comes from
//! [`thegn_core::action_authz::action_requirements`] (all of `write` and the
//! mapped capability's scope), so a git-only token, a write-only token and a
//! read token are refused identically whichever door they use.
//!
//! Two audit records are emitted on success, both through the caller's sink so
//! each transport keeps its own log plumbing:
//!
//! 1. `actions.invoke` naming the action id (who invoked what), and
//! 2. for a Catalog action whose mapped verb is itself audited, the mapped verb
//!    (`git.sync`, `worktrees.remove`, ...) naming the worktree, repo or
//!    session acted on, exactly as the direct route would have recorded it.

use thegn_core::action_authz::{ActionAuthzError, action_requirements, invoke_resource};
use thegn_core::control::{RouteToHostTokenBinding, Verb};
use thegn_core::control_audit::{AuditOutcome, is_audited};

use super::auth::AuthCtx;
use super::{ActionInvokeReq, ControlError};

/// Authorise `req` for `ctx`, emitting its audit records through `audit`.
///
/// `Err(NoScope { need })` names the first required scope the caller lacks; the
/// refusal is audited as `no_scope` against the action id. A caller that holds
/// every scope gets two records (see the module docs) and `Ok`.
pub fn authorize_invoke(
    ctx: &AuthCtx,
    req: &ActionInvokeReq,
    audit: &mut dyn FnMut(Verb, &str, AuditOutcome),
) -> Result<(), ControlError> {
    let needs = action_requirements(&req.id).map_err(|error| match error {
        ActionAuthzError::CapabilityMissing(capability) => ControlError::Internal(anyhow::anyhow!(
            "action {} routes to {capability}, which is not in the capability catalog",
            req.id
        )),
    })?;
    if let Some(need) = needs.first_missing(ctx.scopes) {
        audit(Verb::ActionsInvoke, &req.id, AuditOutcome::NoScope);
        return Err(ControlError::NoScope { need });
    }
    // `POST /v1/merge/drain` refuses a route-to-host token outright: its
    // binding narrows `merge.add` to one worktree and grants no drain.
    if needs.verb == Verb::MergeDrain && RouteToHostTokenBinding::parse_label(&ctx.label).is_some()
    {
        audit(Verb::ActionsInvoke, &req.id, AuditOutcome::NoScope);
        return Err(ControlError::FailedPrecondition("confined token".into()));
    }
    audit(Verb::ActionsInvoke, &req.id, AuditOutcome::Ok);
    if needs.verb != Verb::ActionsInvoke && is_audited(needs.verb) {
        audit(needs.verb, invoke_resource(req), AuditOutcome::Ok);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::control::{Scope, ScopeSet};

    fn ctx(scopes: &[Scope]) -> AuthCtx {
        AuthCtx {
            pairing_id: "0123456789abcdef".into(),
            label: "test".into(),
            scopes: ScopeSet::of(scopes),
            device: None,
            lead_confined: false,
            allow_topics: Vec::new(),
            admitted: None,
            same_user_peer: false,
        }
    }

    fn req(id: &str, worktree: Option<&str>) -> ActionInvokeReq {
        ActionInvokeReq {
            id: id.into(),
            worktree: worktree.map(Into::into),
            session: None,
            path: None,
            args: serde_json::Value::Null,
            remote_composed: false,
        }
    }

    type Records = Vec<(Verb, String, AuditOutcome)>;

    fn run(ctx: &AuthCtx, req: &ActionInvokeReq) -> (Result<(), ControlError>, Records) {
        let mut seen = Vec::new();
        let result = authorize_invoke(ctx, req, &mut |verb, target, outcome| {
            seen.push((verb, target.to_owned(), outcome));
        });
        (result, seen)
    }

    #[test]
    fn a_git_only_token_is_refused_for_want_of_write() {
        let (result, seen) = run(&ctx(&[Scope::Git]), &req("git-fetch", Some("/w")));
        assert!(matches!(
            result,
            Err(ControlError::NoScope { need: Scope::Write })
        ));
        assert_eq!(
            seen,
            vec![(
                Verb::ActionsInvoke,
                "git-fetch".to_owned(),
                AuditOutcome::NoScope
            )]
        );
    }

    #[test]
    fn a_write_only_token_is_refused_for_want_of_the_mapped_scope() {
        let (result, _) = run(&ctx(&[Scope::Write]), &req("git-fetch", Some("/w")));
        assert!(matches!(
            result,
            Err(ControlError::NoScope { need: Scope::Git })
        ));
    }

    #[test]
    fn a_read_token_is_refused_every_action() {
        for id in ["git-fetch", "mark-all-read", "help", "new-terminal"] {
            let (result, _) = run(&ctx(&[Scope::Read]), &req(id, None));
            assert!(
                matches!(result, Err(ControlError::NoScope { need: Scope::Write })),
                "{id}"
            );
        }
    }

    #[test]
    fn a_sufficient_token_is_audited_against_the_action_and_the_resource() {
        let (result, seen) = run(
            &ctx(&[Scope::Write, Scope::Git]),
            &req("git-push", Some("/repo/wt")),
        );
        result.unwrap();
        assert_eq!(
            seen,
            vec![
                (Verb::ActionsInvoke, "git-push".to_owned(), AuditOutcome::Ok),
                (Verb::GitSync, "/repo/wt".to_owned(), AuditOutcome::Ok),
            ]
        );
    }

    #[test]
    fn an_action_that_maps_to_a_write_verb_is_audited_once_per_verb() {
        let (result, seen) = run(&ctx(&[Scope::Write]), &req("mark-all-read", None));
        result.unwrap();
        assert_eq!(seen[0].0, Verb::ActionsInvoke);
        assert_eq!(seen[1].0, Verb::NotifyMarkAllRead);
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn merge_drain_refuses_a_route_to_host_token() {
        let mut confined = ctx(&[Scope::Write, Scope::MergeAdd, Scope::Git]);
        confined.label = RouteToHostTokenBinding {
            owner: "provider/account/sandbox".into(),
            worktree: "/w".into(),
        }
        .label();
        let (result, seen) = run(&confined, &req("merge-drain", Some("/w")));
        assert!(matches!(result, Err(ControlError::FailedPrecondition(_))));
        assert_eq!(
            seen,
            vec![(
                Verb::ActionsInvoke,
                "merge-drain".to_owned(),
                AuditOutcome::NoScope
            )]
        );
        let ordinary = ctx(&[Scope::Write, Scope::MergeAdd, Scope::Git]);
        let (result, _) = run(&ordinary, &req("merge-drain", Some("/w")));
        result.unwrap();
    }
}
