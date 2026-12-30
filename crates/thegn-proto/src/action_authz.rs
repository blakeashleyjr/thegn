//! The one authorisation rule for `actions.invoke`.
//!
//! An action is a palette entry that routes to a capability. Invoking it must
//! never be a way around the scope the capability itself needs, so the rule is
//! "all of": the caller needs `write` (the scope of `actions.invoke`) **and**
//! the scope of the capability a Catalog action maps to. [`Scope`] derives
//! `Ord` but [`ScopeSet::allows`] is not monotone in that order (`git` does not
//! imply `write`), so the two requirements are kept as a list and checked
//! one by one; nothing here takes a `max`.
//!
//! Every transport (HTTP, the in-process handle, the tests) asks
//! [`action_requirements`] and nothing else, so a refusal is identical
//! whichever door the call came through. The route audit is parsed once into
//! a process-wide table ([`route`]).

use std::collections::HashMap;
use std::sync::LazyLock;

use crate::capability;
use crate::control::{Scope, ScopeSet, Verb, required_scope};
use crate::control_dto::ActionInvokeReq;

/// The audited route table: one `id<TAB>route<TAB>target` row per action.
const ACTION_ROUTES: &str = include_str!("../../../test/action-routes.tsv");

/// One audited route row, borrowed from the embedded table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteRow {
    /// `Local`, `Session`, `Catalog`, `CatalogMissing` or `HostOnly`.
    pub route: &'static str,
    /// The `SessionOp` variant, the capability id, or `-`.
    pub target: &'static str,
}

static ROUTES: LazyLock<HashMap<&'static str, RouteRow>> = LazyLock::new(|| {
    ACTION_ROUTES
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split('\t');
            Some((
                fields.next()?,
                RouteRow {
                    route: fields.next()?,
                    target: fields.next()?,
                },
            ))
        })
        .collect()
});

/// The audited route row for `id`, or `None` for an unknown action.
pub fn route(id: &str) -> Option<RouteRow> {
    ROUTES.get(id).copied()
}

/// Every audited `(id, row)` pair, in no particular order.
pub fn routes() -> impl Iterator<Item = (&'static str, RouteRow)> {
    ROUTES.iter().map(|(id, row)| (*id, *row))
}

/// Why the requirements of an action could not be determined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionAuthzError {
    /// A Catalog row names a capability that is not in the catalog: a build
    /// defect, never a caller error.
    CapabilityMissing(&'static str),
}

/// What a caller must hold to invoke one action, and how it is audited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionRequirements {
    /// The verb the resource-level audit record names: the capability's own
    /// verb for a Catalog action, `actions.invoke` otherwise.
    pub verb: Verb,
    /// Every scope the caller must hold (all of). Always starts with `write`.
    pub scopes: Vec<Scope>,
}

impl ActionRequirements {
    /// The first required scope `held` does not satisfy, if any.
    pub fn first_missing(&self, held: ScopeSet) -> Option<Scope> {
        self.scopes.iter().copied().find(|need| !held.allows(*need))
    }
}

/// The requirements of invoking `id`.
///
/// An unknown id needs `write` only — the dispatcher answers it with
/// `not_found`, which must not leak to a token that could not have invoked
/// anything anyway. A Catalog action needs `write` plus its capability's
/// scope.
pub fn action_requirements(id: &str) -> Result<ActionRequirements, ActionAuthzError> {
    let base = ActionRequirements {
        verb: Verb::ActionsInvoke,
        scopes: vec![required_scope(Verb::ActionsInvoke)],
    };
    let Some(row) = route(id) else {
        return Ok(base);
    };
    if row.route != "Catalog" {
        return Ok(base);
    }
    let cap =
        capability::lookup(row.target).ok_or(ActionAuthzError::CapabilityMissing(row.target))?;
    let mapped = required_scope(cap.verb);
    let mut scopes = base.scopes;
    if !scopes.contains(&mapped) {
        scopes.push(mapped);
    }
    // `POST /v1/merge/drain` also requires `may_route_merge`: for an ordinary
    // token that is `git` (or `admin`, which `ScopeSet::allows` lets satisfy
    // it) on top of `merge_add`. The action must not be the narrower door.
    if cap.verb == Verb::MergeDrain && !scopes.contains(&Scope::Git) {
        scopes.push(Scope::Git);
    }
    Ok(ActionRequirements {
        verb: cap.verb,
        scopes,
    })
}

/// The resource an invocation acts on, for the audit record. It follows the
/// field precedence the dispatcher uses: `merge-drain` prefers `args.worktree`
/// and `zone-assign` prefers `args.repo`, then the outer path; every other
/// action takes the worktree, else the path, else the session. Empty when the
/// request names none.
pub fn invoke_resource(req: &ActionInvokeReq) -> &str {
    let arg = |key: &str| req.args.get(key).and_then(|v| v.as_str());
    let preferred = match req.id.as_str() {
        "merge-drain" => arg("worktree"),
        "zone-assign" => arg("repo"),
        _ => None,
    };
    let outer = match req.id.as_str() {
        "zone-assign" => [&req.path, &req.worktree, &req.session],
        _ => [&req.worktree, &req.path, &req.session],
    };
    preferred
        .into_iter()
        .chain(outer.into_iter().filter_map(|field| field.as_deref()))
        .find(|value| !value.is_empty())
        .unwrap_or("")
}

/// Why an agent door (a plugin's `host.call` or an MCP tool) must refuse
/// `actions.invoke` for `id`, or `None` to let it through.
///
/// Both doors forward to the daemon over the implicit local-admin socket, whose
/// own `authorize_invoke` therefore sees every scope. So the door enforces, on
/// the *actual caller's* `held` scopes, every scope [`action_requirements`]
/// lists, and `door_admits` lets the door veto a mapped capability it does not
/// expose at all (an exclusion list, an opt-in interlock).
pub fn agent_invoke_refusal(
    id: &str,
    held: ScopeSet,
    door_admits: impl Fn(&'static capability::HostCapability) -> Option<String>,
) -> Option<String> {
    let Ok(need) = action_requirements(id) else {
        return Some(format!(
            "action {id} maps to a capability that does not exist"
        ));
    };
    if let Some(row) = route(id)
        && row.route == "Catalog"
        && let Some(cap) = capability::lookup(row.target)
        && let Some(why) = door_admits(cap)
    {
        return Some(format!(
            "action {id} runs {}, which this door does not expose: {why}",
            row.target
        ));
    }
    need.first_missing(held).map(|scope| {
        format!(
            "action {id} needs the {} scope, which the caller does not hold",
            scope.as_str()
        )
    })
}

/// Why an agent door must refuse `views.get` for `topic`, or `None`.
///
/// The door forwards over the local-admin socket, which passes the daemon's
/// per-topic entitlement check for user-level topics (`shares` carries
/// sensitive URLs). Only the daemon's non-user-level topics are admitted.
pub fn agent_topic_refusal(topic: &str) -> Option<&'static str> {
    use crate::view::TopicId;
    match TopicId::parse(topic) {
        TopicId::Sessions
        | TopicId::Worktrees
        | TopicId::Panel(_)
        | TopicId::PanelSection { .. }
        | TopicId::Sidebar
        | TopicId::Status
        | TopicId::Metrics
        | TopicId::Pipeline => None,
        TopicId::Unknown(_) => Some("not a known view topic"),
        _ => Some("a user-level view topic: only the operator's own clients may read it"),
    }
}

/// Narrow a daemon `hello` reply to the caller's own grant. The daemon reports
/// the scopes of the socket it was reached on (local admin for the doors
/// above); the caller must see what it may itself do, never more than the
/// daemon said (so a scoped upstream connection still narrows it).
pub fn clamp_hello_scopes(mut reply: serde_json::Value, held: ScopeSet) -> serde_json::Value {
    if let Some(scopes) = reply
        .get_mut("scopes")
        .and_then(serde_json::Value::as_array_mut)
    {
        scopes.retain(|scope| {
            serde_json::from_value::<Scope>(scope.clone()).is_ok_and(|scope| held.allows(scope))
        });
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(scopes: &[Scope]) -> ScopeSet {
        ScopeSet::of(scopes)
    }

    #[test]
    fn a_git_mapped_action_needs_write_and_git_and_neither_alone_is_enough() {
        let need = action_requirements("git-fetch").unwrap();
        assert_eq!(need.verb, Verb::GitSync);
        assert_eq!(need.scopes, vec![Scope::Write, Scope::Git]);
        assert_eq!(need.first_missing(held(&[Scope::Git])), Some(Scope::Write));
        assert_eq!(need.first_missing(held(&[Scope::Write])), Some(Scope::Git));
        assert_eq!(need.first_missing(held(&[Scope::Read])), Some(Scope::Write));
        assert_eq!(need.first_missing(held(&[Scope::Write, Scope::Git])), None);
        assert_eq!(need.first_missing(held(&[Scope::Admin])), None);
    }

    #[test]
    fn a_write_mapped_action_needs_write_only() {
        let need = action_requirements("mark-all-read").unwrap();
        assert_eq!(need.scopes, vec![Scope::Write]);
        assert_eq!(need.first_missing(held(&[Scope::Write])), None);
        assert_eq!(need.first_missing(held(&[Scope::Git])), Some(Scope::Write));
    }

    #[test]
    fn an_admin_mapped_action_needs_admin_on_top_of_write() {
        let need = action_requirements("sandbox-profile").unwrap();
        assert_eq!(need.scopes, vec![Scope::Write, Scope::Admin]);
        assert_eq!(
            need.first_missing(held(&[Scope::Write, Scope::Git])),
            Some(Scope::Admin)
        );
    }

    #[test]
    fn merge_drain_needs_git_on_top_of_merge_add_like_the_direct_route() {
        let need = action_requirements("merge-drain").unwrap();
        assert_eq!(need.verb, Verb::MergeDrain);
        assert_eq!(need.scopes, vec![Scope::Write, Scope::MergeAdd, Scope::Git]);
        assert_eq!(
            need.first_missing(held(&[Scope::Write, Scope::MergeAdd])),
            Some(Scope::Git)
        );
        assert_eq!(
            need.first_missing(held(&[Scope::Write, Scope::MergeAdd, Scope::Git])),
            None
        );
        assert_eq!(need.first_missing(held(&[Scope::Admin])), None);
    }

    #[test]
    fn a_zone_assign_action_needs_write_and_git() {
        let need = action_requirements("zone-assign").unwrap();
        assert_eq!(need.verb, Verb::ZoneAssign);
        assert_eq!(need.scopes, vec![Scope::Write, Scope::Git]);
    }

    #[test]
    fn local_unknown_and_session_actions_need_write_only() {
        for id in ["help", "zzz-nope", "new-terminal", "media-next"] {
            let need = action_requirements(id).unwrap();
            assert_eq!(need.verb, Verb::ActionsInvoke, "{id}");
            assert_eq!(need.scopes, vec![Scope::Write], "{id}");
        }
    }

    #[test]
    fn every_audited_catalog_row_names_a_real_capability() {
        let mut catalog_rows = 0;
        for (id, row) in routes() {
            let need = action_requirements(id).unwrap_or_else(|e| panic!("{id}: {e:?}"));
            assert_eq!(need.scopes[0], Scope::Write, "{id}");
            if row.route == "Catalog" {
                catalog_rows += 1;
                assert_eq!(
                    need.verb,
                    capability::lookup(row.target).unwrap().verb,
                    "{id}"
                );
            }
        }
        assert!(catalog_rows > 0);
    }

    #[test]
    fn the_resource_is_the_worktree_then_the_path_then_the_session() {
        let req =
            |worktree: Option<&str>, path: Option<&str>, session: Option<&str>| ActionInvokeReq {
                id: "x".into(),
                worktree: worktree.map(Into::into),
                session: session.map(Into::into),
                path: path.map(Into::into),
                args: serde_json::Value::Null,
                remote_composed: false,
            };
        assert_eq!(
            invoke_resource(&req(Some("/w"), Some("/p"), Some("s"))),
            "/w"
        );
        assert_eq!(invoke_resource(&req(None, Some("/p"), Some("s"))), "/p");
        assert_eq!(invoke_resource(&req(Some(""), None, Some("s"))), "s");
        assert_eq!(invoke_resource(&req(None, None, None)), "");
    }

    #[test]
    fn an_agent_door_enforces_every_mapped_scope_on_the_real_caller() {
        let open = |_: &'static capability::HostCapability| None;
        let write = held(&[Scope::Write]);
        // Write alone cannot reach a Git- or Admin-mapped action.
        let git = agent_invoke_refusal("git-fetch", write, open).unwrap();
        assert!(git.contains("git scope"), "{git}");
        let write_git = held(&[Scope::Write, Scope::Git]);
        let admin = agent_invoke_refusal("sandbox-profile", write_git, open).unwrap();
        assert!(admin.contains("admin scope"), "{admin}");
        // A write-mapped action passes, and so does a fully scoped caller.
        assert_eq!(agent_invoke_refusal("mark-all-read", write, open), None);
        assert_eq!(agent_invoke_refusal("git-fetch", write_git, open), None);
        // The door's own exclusion wins even for a caller holding every scope.
        let veto = |cap: &'static capability::HostCapability| {
            (cap.id.as_str() == "worktrees.sandbox_profile_set").then(|| "excluded".to_owned())
        };
        let all = held(&[Scope::Write, Scope::Git, Scope::Admin]);
        let why = agent_invoke_refusal("sandbox-profile", all, veto).unwrap();
        assert!(why.contains("excluded"), "{why}");
    }

    #[test]
    fn an_agent_door_reads_only_non_user_level_view_topics() {
        for ok in [
            "sessions",
            "worktrees",
            "status",
            "panel:%2Frepo%2Fwt",
            "panel:/repo/wt",
        ] {
            assert_eq!(agent_topic_refusal(ok), None, "{ok}");
        }
        for denied in [
            "shares",
            "config",
            "usage",
            "notifications",
            "plugins",
            "zzz",
            "calendar:2026-12",
        ] {
            assert!(agent_topic_refusal(denied).is_some(), "{denied}");
        }
    }

    #[test]
    fn a_hello_reply_reports_the_callers_grant_not_the_sockets() {
        let reply = serde_json::json!({
            "proto": 1,
            "scopes": ["read", "write", "git", "merge_add", "exec", "admin"],
        });
        let clamped = clamp_hello_scopes(reply.clone(), held(&[Scope::Read]));
        assert_eq!(clamped["scopes"], serde_json::json!(["read"]));
        let clamped = clamp_hello_scopes(reply, held(&[Scope::Write, Scope::Git]));
        assert_eq!(
            clamped["scopes"],
            serde_json::json!(["read", "write", "git", "merge_add"])
        );
        assert_eq!(clamped["proto"], 1);
    }

    #[test]
    fn merge_drain_and_zone_assign_audit_the_target_dispatch_acts_on() {
        let req =
            |id: &str, worktree: Option<&str>, path: Option<&str>, args: serde_json::Value| {
                ActionInvokeReq {
                    id: id.into(),
                    worktree: worktree.map(Into::into),
                    session: None,
                    path: path.map(Into::into),
                    args,
                    remote_composed: false,
                }
            };
        let drain_args = serde_json::json!({ "worktree": "/b" });
        assert_eq!(
            invoke_resource(&req("merge-drain", None, None, drain_args.clone())),
            "/b"
        );
        assert_eq!(
            invoke_resource(&req("merge-drain", Some("/a"), None, drain_args)),
            "/b"
        );
        assert_eq!(
            invoke_resource(&req(
                "merge-drain",
                Some("/a"),
                None,
                serde_json::Value::Null
            )),
            "/a"
        );
        let zone_args = serde_json::json!({ "repo": "/r" });
        assert_eq!(
            invoke_resource(&req("zone-assign", None, None, zone_args.clone())),
            "/r"
        );
        assert_eq!(
            invoke_resource(&req("zone-assign", Some("/w"), Some("/p"), zone_args)),
            "/r"
        );
        assert_eq!(
            invoke_resource(&req(
                "zone-assign",
                Some("/w"),
                Some("/p"),
                serde_json::Value::Null
            )),
            "/p"
        );
        assert_eq!(
            invoke_resource(&req(
                "zone-assign",
                Some("/w"),
                None,
                serde_json::Value::Null
            )),
            "/w"
        );
    }
}
