//! The action registry and dispatch exposed by `actions.list` and `actions.invoke`. The route audit is embedded
//! at build time so clients see the same classification reviewed in source.

use thegn_svc::control::{
    ActionInvokeReply, ActionInvokeReq, ActionRegistryEntry, ActionRouteKind, ActionsListReply,
    BindingSetReq, ControlApi, ControlError, ControlResult, EditorOpenRequest, FolderAssignReq,
    ForkSpec, GitDiffQuery, GitDiscardReq, GitStageLinesReq, GitSyncReq, InfoQuery,
    NotifyMarkAllReadReq, OpenSpec, PoolTargetReq, PrQueueAddReq, PrQueueRefreshReq,
    SandboxProfileSetReq, ShareStartReq, ShareStopReq, SidebarReorderReq, WorkspaceAddReq,
    WorkspaceRemoveReq, WorktreeCreateReq, WorktreeRemoveReq, ZoneAssignReq,
};

/// Every audited Catalog action has one explicit dispatch row. This is kept
/// separate from the TSV parser so adding a Catalog route without an arm is a
/// failing unit test instead of a runtime-only omission.
const CATALOG_DISPATCH: &[(&str, &str)] = &[
    ("close-worktree", "worktrees.remove"),
    ("delete-project", "workspaces.remove"),
    ("fork-session", "sessions.fork"),
    ("git-fetch", "git.sync"),
    ("git-pull", "git.sync"),
    ("git-push", "git.sync"),
    ("mark-all-read", "notify.mark_all_read"),
    ("merge-drain", "merge.drain"),
    ("move-item-down", "sidebar.reorder"),
    ("move-item-up", "sidebar.reorder"),
    ("move-worktree-to-folder", "folders.assign"),
    ("new-project", "workspaces.add"),
    ("new-worktree", "worktrees.create"),
    ("new-worktree-from-template", "worktrees.create"),
    ("open-in-ide", "editor.open"),
    ("open-info", "info.get"),
    ("paste-register", "sessions.input"),
    ("pr-queue-add", "pr_queue.add"),
    ("pr-queue-refresh", "pr_queue.refresh"),
    ("quit-kill", "sessions.kill"),
    ("rollback", "git.discard"),
    ("sandbox-profile", "worktrees.sandbox_profile_set"),
    ("share-worktree-port", "shares.start"),
    ("show-diff", "git.diff"),
    ("stop-worktree-share", "shares.stop"),
    ("switch-account", "bindings.set"),
    ("switch-bundle", "bindings.set"),
    ("switch-identity", "bindings.set"),
    ("warm-pool-decrement", "pool.target_adjust"),
    ("warm-pool-increment", "pool.target_adjust"),
    ("zone-assign", "zones.assign"),
];

/// The audited `(route, target)` of `id`, from the one process-wide table the
/// authorisation layer reads as well.
fn route_of(id: &str) -> Option<(&'static str, &'static str)> {
    thegn_core::action_authz::route(id).map(|row| (row.route, row.target))
}

fn group_for(id: &str) -> String {
    id.split('-').next().unwrap_or("general").to_owned()
}

/// Test-only mirror of the `invoke` dispatch arms, so the table test can
/// prove every Catalog capability has one.
#[cfg(test)]
fn has_catalog_dispatch(target: &str) -> bool {
    matches!(
        target,
        "worktrees.remove"
            | "workspaces.remove"
            | "sessions.fork"
            | "git.sync"
            | "git.discard"
            | "git.diff"
            | "git.stage_lines"
            | "workspaces.add"
            | "worktrees.create"
            | "worktrees.sandbox_profile_set"
            | "editor.open"
            | "folders.assign"
            | "sessions.input"
            | "sessions.kill"
            | "sidebar.reorder"
            | "pool.target_adjust"
            | "shares.start"
            | "shares.stop"
            | "notify.mark_all_read"
            | "bindings.set"
            | "info.get"
            | "pr_queue.add"
            | "pr_queue.refresh"
            | "merge.drain"
            | "zones.assign"
    )
}

pub(crate) fn list() -> ControlResult<ActionsListReply> {
    let mut actions = Vec::with_capacity(crate::keymap::ACTION_SPECS.len());
    for spec in crate::keymap::ACTION_SPECS {
        let (route, target) = route_of(spec.id).ok_or_else(|| {
            ControlError::Internal(anyhow::anyhow!(
                "action route audit missing spec {}",
                spec.id
            ))
        })?;
        let invokable = (route == "Catalog"
            && CATALOG_DISPATCH
                .iter()
                .any(|(id, capability)| *id == spec.id && *capability == target))
            || (route == "Session" && spec.id == "new-terminal");
        let route = match route {
            "Local" => ActionRouteKind::Local,
            "Session" => ActionRouteKind::Session,
            "Catalog" => ActionRouteKind::Catalog(target.to_owned()),
            "CatalogMissing" => ActionRouteKind::CatalogMissing,
            "HostOnly" => ActionRouteKind::HostOnly,
            other => {
                return Err(ControlError::Internal(anyhow::anyhow!(
                    "unknown action route {other}"
                )));
            }
        };
        actions.push(ActionRegistryEntry {
            id: spec.id.to_owned(),
            label: spec.label.to_owned(),
            group: group_for(spec.id),
            target_kind: target.to_owned(),
            route,
            contexts: Vec::new(),
            invokable,
            params_schema: None,
            default_chords: spec
                .default_chords
                .iter()
                .map(|chord| (*chord).to_owned())
                .collect(),
        });
    }
    Ok(ActionsListReply { actions })
}

#[cfg(test)]
fn action_args<T: serde::de::DeserializeOwned>(req: &ActionInvokeReq) -> ControlResult<T> {
    let args = if req.args.is_null() {
        serde_json::json!({})
    } else {
        req.args.clone()
    };
    serde_json::from_value(args).map_err(|error| {
        ControlError::InvalidArgument(format!("action {} has invalid args: {error}", req.id))
    })
}

fn action_object(req: &ActionInvokeReq) -> ControlResult<serde_json::Value> {
    let args = if req.args.is_null() {
        serde_json::json!({})
    } else {
        req.args.clone()
    };
    if !args.is_object() {
        return Err(ControlError::InvalidArgument(format!(
            "action {} args must be a JSON object",
            req.id
        )));
    }
    Ok(args)
}

fn action_args_with<T: serde::de::DeserializeOwned>(
    req: &ActionInvokeReq,
    field: &str,
    value: Option<&str>,
) -> ControlResult<T> {
    let mut args = if req.args.is_null() {
        serde_json::json!({})
    } else {
        req.args.clone()
    };
    if !args.is_object() {
        return Err(ControlError::InvalidArgument(format!(
            "action {} args must be a JSON object",
            req.id
        )));
    }
    if let Some(value) = value
        && args.get(field).is_none()
    {
        args[field] = value.into();
    }
    serde_json::from_value(args).map_err(|error| {
        ControlError::InvalidArgument(format!("action {} has invalid args: {error}", req.id))
    })
}

fn value<T: serde::Serialize>(value: T) -> ControlResult<serde_json::Value> {
    serde_json::to_value(value).map_err(|error| ControlError::Internal(error.into()))
}

pub(crate) async fn invoke(
    api: &dyn ControlApi,
    req: ActionInvokeReq,
) -> ControlResult<ActionInvokeReply> {
    // Record every attempt before route validation so refused and unknown ids
    // are visible too. Do not include args: they can contain paths and text.
    tracing::info!(action_id = %req.id, "control action invoke requested");
    let Some((route, target)) = validate_action_route(&req.id)? else {
        return Err(ControlError::NotFound(format!(
            "unknown action id: {}",
            req.id
        )));
    };
    let result = if route == "Catalog" {
        if !CATALOG_DISPATCH
            .iter()
            .any(|(id, cap)| *id == req.id && *cap == target)
        {
            return Err(ControlError::Internal(anyhow::anyhow!(
                "Catalog action {} has no matching dispatch row",
                req.id
            )));
        }
        match target {
            "worktrees.remove" => value(
                api.worktree_remove(action_args_with::<WorktreeRemoveReq>(
                    &req,
                    "worktree",
                    req.worktree.as_deref(),
                )?)
                .await?,
            )?,
            "workspaces.remove" => value(
                api.workspace_remove(action_args_with::<WorkspaceRemoveReq>(
                    &req,
                    "repo",
                    req.path.as_deref(),
                )?)
                .await?,
            )?,
            "sessions.fork" => value(
                api.fork(action_args_with::<ForkSpec>(
                    &req,
                    "session",
                    req.session.as_deref(),
                )?)
                .await?,
            )?,
            "git.sync" => {
                let mut args = action_object(&req)?;
                let action_op = match req.id.as_str() {
                    "git-push" => "push",
                    "git-pull" => "pull",
                    "git-fetch" => "fetch",
                    _ => {
                        return Err(ControlError::Internal(anyhow::anyhow!(
                            "unknown git.sync action {}",
                            req.id
                        )));
                    }
                };
                if let Some(op) = args.get("op")
                    && op.as_str() != Some(action_op)
                {
                    return Err(ControlError::InvalidArgument(format!(
                        "action {} only supports op={action_op}",
                        req.id
                    )));
                }
                if args.get("worktree").is_none()
                    && let Some(worktree) = &req.worktree
                {
                    args["worktree"] = worktree.clone().into();
                }
                args["op"] = action_op.into();
                let typed: GitSyncReq = serde_json::from_value(args).map_err(|e| {
                    ControlError::InvalidArgument(format!(
                        "action {} has invalid args: {e}",
                        req.id
                    ))
                })?;
                value(api.git_sync(typed).await?)?
            }
            "git.diff" => {
                let mut args = action_object(&req)?;
                if args.get("worktree").is_none()
                    && let Some(worktree) = &req.worktree
                {
                    args["worktree"] = worktree.clone().into();
                }
                if args.get("path").is_none()
                    && let Some(path) = &req.path
                {
                    args["path"] = path.clone().into();
                }
                let typed: GitDiffQuery = serde_json::from_value(args).map_err(|e| {
                    ControlError::InvalidArgument(format!(
                        "action {} has invalid args: {e}",
                        req.id
                    ))
                })?;
                value(api.git_diff(typed).await?)?
            }
            "git.discard" => value(
                api.git_discard(action_args_with::<GitDiscardReq>(
                    &req,
                    "worktree",
                    req.worktree.as_deref(),
                )?)
                .await?,
            )?,
            "git.stage_lines" => value(
                api.git_stage_lines(action_args_with::<GitStageLinesReq>(
                    &req,
                    "worktree",
                    req.worktree.as_deref(),
                )?)
                .await?,
            )?,
            "workspaces.add" => value(
                api.workspace_add(action_args_with::<WorkspaceAddReq>(
                    &req,
                    "path",
                    req.path.as_deref(),
                )?)
                .await?,
            )?,
            "worktrees.create" => value(
                api.worktree_create(action_args_with::<WorktreeCreateReq>(
                    &req,
                    "repo",
                    req.path.as_deref(),
                )?)
                .await?,
            )?,
            "worktrees.sandbox_profile_set" => {
                let typed = action_args_with::<SandboxProfileSetReq>(
                    &req,
                    "worktree",
                    req.worktree.as_deref(),
                )?;
                value(api.set_worktree_sandbox_profile(typed).await?)?
            }
            "editor.open" => {
                let mut typed = action_args_with::<EditorOpenRequest>(
                    &req,
                    "worktree",
                    req.worktree.as_deref(),
                )?;
                if typed.path.is_none() {
                    typed.path.clone_from(&req.path);
                }
                if typed.worktree.is_empty() {
                    typed
                        .worktree
                        .clone_from(&req.worktree.clone().unwrap_or_default());
                }
                let target = typed.target().map_err(|error| {
                    ControlError::InvalidArgument(format!(
                        "action {} has invalid target: {error}",
                        req.id
                    ))
                })?;
                api.open_editor(target).await?;
                serde_json::json!({"queued": true})
            }
            "folders.assign" => {
                api.folder_assign(action_args_with::<FolderAssignReq>(
                    &req,
                    "worktree",
                    req.worktree.as_deref(),
                )?)
                .await?;
                serde_json::json!({"ok": true})
            }
            "sessions.input" => {
                let session = req.session.as_deref().ok_or_else(|| {
                    ControlError::InvalidArgument("action sessions.input requires session".into())
                })?;
                let text = req
                    .args
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        ControlError::InvalidArgument(
                            "action sessions.input requires string args.text".into(),
                        )
                    })?;
                api.paste(session, text.to_owned()).await?;
                serde_json::json!({"sent": true})
            }
            "sessions.kill" => {
                let session = req.session.as_deref().ok_or_else(|| {
                    ControlError::InvalidArgument("action sessions.kill requires session".into())
                })?;
                api.kill(session).await?;
                serde_json::json!({"killed": true})
            }
            "sidebar.reorder" => {
                // The id names a direction; the daemon enforces it against the
                // current order, so "up" cannot be used to move a row down.
                let direction = if req.id == "move-item-up" {
                    "up"
                } else {
                    "down"
                };
                let mut args = action_object(&req)?;
                if let Some(pinned) = args.get("direction")
                    && pinned.as_str() != Some(direction)
                {
                    return Err(ControlError::InvalidArgument(format!(
                        "action {} only moves {direction}",
                        req.id
                    )));
                }
                args["direction"] = direction.into();
                let typed: SidebarReorderReq = serde_json::from_value(args).map_err(|e| {
                    ControlError::InvalidArgument(format!(
                        "action {} has invalid args: {e}",
                        req.id
                    ))
                })?;
                api.sidebar_reorder(typed).await?;
                serde_json::json!({"ok": true})
            }
            "pool.target_adjust" => {
                let expected_delta = if req.id == "warm-pool-increment" {
                    1
                } else {
                    -1
                };
                let mut args = action_object(&req)?;
                if let Some(delta) = args.get("delta")
                    && delta.as_i64() != Some(expected_delta)
                {
                    return Err(ControlError::InvalidArgument(format!(
                        "action {} requires delta={expected_delta}",
                        req.id
                    )));
                }
                if args.get("worktree").is_none()
                    && let Some(worktree) = &req.worktree
                {
                    args["worktree"] = worktree.clone().into();
                }
                args["delta"] = expected_delta.into();
                let typed: PoolTargetReq = serde_json::from_value(args).map_err(|e| {
                    ControlError::InvalidArgument(format!(
                        "action {} has invalid args: {e}",
                        req.id
                    ))
                })?;
                value(api.pool_target_adjust(typed).await?)?
            }
            // `port` (and optionally `reach`) come from the caller's prompt;
            // the worktree defaults to the one the action was invoked on.
            "shares.start" => value(
                api.shares_start(action_args_with::<ShareStartReq>(
                    &req,
                    "worktree",
                    req.worktree.as_deref(),
                )?)
                .await?,
            )?,
            "shares.stop" => value(
                api.shares_stop(action_args_with::<ShareStopReq>(
                    &req,
                    "worktree",
                    req.worktree.as_deref(),
                )?)
                .await?,
            )?,
            "notify.mark_all_read" => {
                api.notify_mark_all_read(action_args_with::<NotifyMarkAllReadReq>(
                    &req,
                    "worktree",
                    req.worktree.as_deref(),
                )?)
                .await?;
                serde_json::json!({"ok": true})
            }
            // The dispatcher has no caller identity, so this door always gets
            // the redacted report; the full one is `GET /v1/info` as the local
            // admin or an `admin` pairing.
            "info.get" => {
                let mut args = action_object(&req)?;
                if args.get("worktree").is_none()
                    && args.get("workspace").is_none()
                    && let Some(worktree) = &req.worktree
                {
                    args["worktree"] = worktree.clone().into();
                }
                if args.get("worktree").is_none()
                    && args.get("workspace").is_none()
                    && let Some(path) = &req.path
                {
                    args["workspace"] = path.clone().into();
                }
                let typed: InfoQuery = serde_json::from_value(args).map_err(|e| {
                    ControlError::InvalidArgument(format!(
                        "action {} has invalid args: {e}",
                        req.id
                    ))
                })?;
                value(api.info_get(typed, false).await?)?
            }
            "pr_queue.add" => value(
                api.pr_queue_add(action_args_with::<PrQueueAddReq>(
                    &req,
                    "worktree",
                    req.worktree.as_deref(),
                )?)
                .await?,
            )?,
            "pr_queue.refresh" => value(
                api.pr_queue_refresh(action_args_with::<PrQueueRefreshReq>(
                    &req,
                    "repo",
                    req.path.as_deref().or(req.worktree.as_deref()),
                )?)
                .await?,
            )?,
            "bindings.set" => {
                let typed =
                    action_args_with::<BindingSetReq>(&req, "worktree", req.worktree.as_deref())?;
                let expected = match req.id.as_str() {
                    "switch-account" => thegn_svc::control::BindingKind::Account,
                    "switch-bundle" => thegn_svc::control::BindingKind::Bundle,
                    "switch-identity" => thegn_svc::control::BindingKind::Identity,
                    _ => {
                        return Err(ControlError::Internal(anyhow::anyhow!(
                            "unknown bindings.set action {}",
                            req.id
                        )));
                    }
                };
                if typed.kind != expected {
                    return Err(ControlError::InvalidArgument(format!(
                        "action {} has mismatched binding kind",
                        req.id
                    )));
                }
                value(api.bindings_set(typed).await?)?
            }
            // The daemon's drain request validates its own shape; the action
            // only supplies the focused worktree when the caller named none.
            "merge.drain" => {
                let mut args = action_object(&req)?;
                if args.get("worktree").is_none()
                    && let Some(worktree) = &req.worktree
                {
                    args["worktree"] = worktree.clone().into();
                }
                api.merge_drain(args).await?
            }
            // Same explicit assign-or-clear check as `POST /v1/zones/assign`,
            // before the daemon is asked.
            "zones.assign" => {
                let typed = action_args_with::<ZoneAssignReq>(
                    &req,
                    "repo",
                    req.path.as_deref().or(req.worktree.as_deref()),
                )?;
                typed.action()?;
                value(api.zone_assign(typed).await?)?
            }
            _ => {
                return Err(ControlError::Internal(anyhow::anyhow!(
                    "action dispatch target {target} is not implemented"
                )));
            }
        }
    } else if route == "Session" {
        match req.id.as_str() {
            // This action is the SessionOp equivalent of opening a terminal;
            // it reuses the same daemon open method as `sessions.open`.
            "new-terminal" => {
                let mut spec =
                    action_args_with::<OpenSpec>(&req, "worktree", req.worktree.as_deref())?;
                spec.remote_composed = req.remote_composed;
                value(api.open(spec).await?)?
            }
            _ => {
                return Err(ControlError::Unimplemented(
                    "action_session_operation_unavailable",
                ));
            }
        }
    } else {
        return Err(ControlError::Unimplemented("action_route_unknown"));
    };
    Ok(ActionInvokeReply { id: req.id, result })
}

fn validate_action_route(id: &str) -> ControlResult<Option<(&'static str, &'static str)>> {
    let Some((route, target)) = route_of(id) else {
        return Ok(None);
    };
    if matches!(route, "Local" | "HostOnly" | "CatalogMissing") {
        let code = match route {
            "Local" => thegn_svc::control::ControlErrorCode::ActionLocal,
            "HostOnly" => thegn_svc::control::ControlErrorCode::ActionHostOnly,
            _ => thegn_svc::control::ControlErrorCode::ActionCatalogMissing,
        };
        return Err(ControlError::ActionRouteRefused {
            code,
            action: id.to_owned(),
        });
    }
    Ok(Some((route, target)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::BoxFuture;
    use std::sync::Arc;
    use thegn_svc::control::{
        AttachKind, AttachReply, GitSyncReply, SessionInfo, WorktreeRemoveReply,
    };

    #[test]
    fn every_action_spec_has_exactly_one_route_row_and_each_row_is_real() {
        let rows: std::collections::HashMap<_, _> = thegn_core::action_authz::routes().collect();
        let specs: std::collections::HashSet<_> =
            crate::keymap::ACTION_SPECS.iter().map(|s| s.id).collect();
        assert_eq!(
            specs.len(),
            crate::keymap::ACTION_SPECS.len(),
            "duplicate action spec id"
        );
        assert_eq!(
            rows.len(),
            include_str!("../../../../test/action-routes.tsv")
                .lines()
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .count(),
            "duplicate action route id"
        );
        for id in &specs {
            assert!(
                rows.contains_key(id),
                "action spec {id} has no route audit row"
            );
        }
        for id in rows.keys() {
            assert!(specs.contains(id), "route audit names unknown action {id}");
        }
    }

    #[test]
    fn action_route_audit_is_sorted_by_id() {
        let ids: Vec<&str> = include_str!("../../../../test/action-routes.tsv")
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.split('\t').next().unwrap_or(""))
            .collect();
        assert_eq!(ids.len(), crate::keymap::ACTION_SPECS.len());
        if let Some(pair) = ids.windows(2).find(|w| w[0] >= w[1]) {
            panic!(
                "test/action-routes.tsv is not strictly sorted by id: {} before {}",
                pair[0], pair[1]
            );
        }
    }

    /// Actions `actions.invoke` can run: the Catalog rows with a dispatch arm
    /// plus `new-terminal`. Raise the floor when a route moves to Catalog;
    /// never lower it.
    const IMPLEMENTED_FLOOR: usize = 32;

    /// The audited actions still waiting on a daemon verb (one per verb of the
    /// E2-E10 lanes). A lane that lands a verb removes its id here and raises
    /// [`IMPLEMENTED_FLOOR`].
    const CATALOG_MISSING: &[&str] = &[
        "branch-from-issue",
        "clone-open",
        "connect-root",
        "integrate",
        "jump-lead",
        "new-environment",
        "paste-image",
        "pr-review-task-handle",
        "retry-pullbacks",
        "save-layout",
        "setup-wizard",
        "sweep-merged",
        "toolchain-install",
    ];

    #[test]
    fn the_invokable_count_never_shrinks_and_missing_verbs_are_pinned() {
        let actions = list().unwrap().actions;
        let invokable = actions.iter().filter(|a| a.invokable).count();
        assert!(
            invokable >= IMPLEMENTED_FLOOR,
            "{invokable} invokable actions, floor {IMPLEMENTED_FLOOR}"
        );
        let mut missing_sorted: Vec<&str> = actions
            .iter()
            .filter(|a| matches!(a.route, ActionRouteKind::CatalogMissing))
            .map(|a| a.id.as_str())
            .collect();
        missing_sorted.sort_unstable();
        assert_eq!(missing_sorted, CATALOG_MISSING);
        let targets: std::collections::HashSet<_> = CATALOG_MISSING
            .iter()
            .map(|id| route_of(id).unwrap().1)
            .collect();
        assert_eq!(
            targets.len(),
            CATALOG_MISSING.len(),
            "one CatalogMissing row per missing verb"
        );
    }

    #[test]
    fn catalog_dispatch_table_covers_every_catalog_route_exactly_once() {
        let catalog: Vec<_> = thegn_core::action_authz::routes()
            .filter_map(|(id, row)| (row.route == "Catalog").then_some((id, row.target)))
            .collect();
        let mut dispatch = CATALOG_DISPATCH.to_vec();
        dispatch.sort_unstable();
        let mut expected = catalog;
        expected.sort_unstable();
        assert_eq!(
            dispatch, expected,
            "every Catalog route needs one dispatch arm"
        );
        for (_, cap) in dispatch {
            assert!(
                thegn_core::capability::lookup(cap).is_some(),
                "unknown action capability {cap}"
            );
            assert!(
                has_catalog_dispatch(cap),
                "Catalog capability {cap} has no dispatch arm"
            );
        }
    }

    #[test]
    fn actions_list_marks_only_implemented_routes_invokable() {
        let actions = list().unwrap().actions;
        let find = |id: &str| actions.iter().find(|action| action.id == id).unwrap();
        assert!(find("new-terminal").invokable);
        assert!(find("git-push").invokable);
        assert!(!find("focus-panel").invokable);
        assert_eq!(find("git-push").params_schema.as_deref(), None);
    }

    #[test]
    fn refusal_codes_are_stable_for_every_non_dispatchable_route() {
        for (id, expected) in [
            ("help", thegn_svc::control::ControlErrorCode::ActionLocal),
            (
                "media-next",
                thegn_svc::control::ControlErrorCode::ActionLocal,
            ),
            (
                "media-chapter-next",
                thegn_svc::control::ControlErrorCode::ActionHostOnly,
            ),
            (
                "clone-open",
                thegn_svc::control::ControlErrorCode::ActionCatalogMissing,
            ),
        ] {
            let error = validate_action_route(id).unwrap_err();
            assert_eq!(error.code(), expected, "{id}");
        }
        assert!(matches!(
            validate_action_route("not-a-real-action"),
            Ok(None)
        ));
        assert_eq!(
            invoke_refusal_code("not-a-real-action"),
            thegn_svc::control::ControlErrorCode::NotFound
        );
        assert_eq!(
            ControlError::NotFound("unknown action id".into()).code(),
            thegn_svc::control::ControlErrorCode::NotFound
        );
        assert_eq!(
            thegn_svc::control::ControlErrorCode::ActionLocal.as_str(),
            "action_local"
        );
        assert_eq!(
            thegn_svc::control::ControlErrorCode::ActionHostOnly.as_str(),
            "action_host_only"
        );
        assert_eq!(
            thegn_svc::control::ControlErrorCode::ActionCatalogMissing.as_str(),
            "action_catalog_missing"
        );
    }

    fn invoke_refusal_code(id: &str) -> thegn_svc::control::ControlErrorCode {
        match validate_action_route(id) {
            Ok(None) => ControlError::NotFound(format!("unknown action id: {id}")).code(),
            Ok(Some(_)) => ControlError::Unimplemented("dispatch test only").code(),
            Err(error) => error.code(),
        }
    }

    #[test]
    fn malformed_action_params_use_the_stable_bad_request_code() {
        let req = ActionInvokeReq {
            id: "git-push".into(),
            worktree: None,
            session: None,
            path: None,
            args: serde_json::json!({"op": "not-an-operation"}),
            remote_composed: false,
        };
        assert_eq!(
            action_args::<GitSyncReq>(&req).unwrap_err().code(),
            thegn_svc::control::ControlErrorCode::BadRequest
        );
    }

    /// `seen` records the arguments of the verbs whose reply would not show
    /// them (`merge.drain`, `zones.assign`).
    #[derive(Default)]
    struct ActionApi {
        seen: std::sync::Mutex<Vec<(&'static str, serde_json::Value)>>,
    }

    impl ControlApi for ActionApi {
        fn detach_attachment<'a>(
            &'a self,
            _client_id: &'a str,
            _session: &'a str,
            _attachment_id: u64,
        ) -> BoxFuture<'a, ControlResult<()>> {
            panic!("unused")
        }

        fn launch_catalog(
            &self,
        ) -> BoxFuture<'_, ControlResult<thegn_svc::control::LaunchCatalogReply>> {
            panic!("unused")
        }

        fn launch_open(
            &self,
            _req: thegn_svc::control::LaunchOpenReq,
        ) -> BoxFuture<'_, ControlResult<thegn_svc::control::LaunchOpenReply>> {
            panic!("unused")
        }

        fn list_sessions(&self) -> BoxFuture<'_, ControlResult<Vec<SessionInfo>>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn open(&self, spec: OpenSpec) -> BoxFuture<'_, ControlResult<SessionInfo>> {
            self.seen
                .lock()
                .unwrap()
                .push(("sessions.open", spec.remote_composed.into()));
            Box::pin(async {
                Ok(SessionInfo {
                    id: "session-1".into(),
                    ..Default::default()
                })
            })
        }

        fn detach<'a>(
            &'a self,
            _client_id: &'a str,
            _session: &'a str,
        ) -> BoxFuture<'a, ControlResult<()>> {
            panic!("unused")
        }
        fn send_input<'a>(
            &'a self,
            _session: &'a str,
            _bytes: Vec<u8>,
        ) -> BoxFuture<'a, ControlResult<()>> {
            panic!("unused")
        }
        fn resize<'a>(
            &'a self,
            _session: &'a str,
            _rows: u16,
            _cols: u16,
        ) -> BoxFuture<'a, ControlResult<()>> {
            panic!("unused")
        }
        fn snapshot<'a>(
            &'a self,
            _session: &'a str,
        ) -> BoxFuture<'a, ControlResult<thegn_core::control_wire::EventFrame>> {
            panic!("unused")
        }
        fn kill<'a>(&'a self, _session: &'a str) -> BoxFuture<'a, ControlResult<()>> {
            panic!("unused")
        }
        fn open_worktree<'a>(
            &'a self,
            _repo: &'a str,
            _branch: Option<&'a str>,
        ) -> BoxFuture<'a, ControlResult<()>> {
            panic!("unused")
        }
        fn git_status<'a>(
            &'a self,
            _worktree: &'a str,
        ) -> BoxFuture<'a, ControlResult<Vec<thegn_svc::control::GitFileStatus>>> {
            panic!("unused")
        }
        fn git_stage<'a>(
            &'a self,
            _worktree: &'a str,
            _paths: &'a [String],
        ) -> BoxFuture<'a, ControlResult<()>> {
            panic!("unused")
        }
        fn git_commit<'a>(
            &'a self,
            _worktree: &'a str,
            _message: &'a str,
        ) -> BoxFuture<'a, ControlResult<String>> {
            panic!("unused")
        }
        fn merge_add<'a>(&'a self, _worktree: &'a str) -> BoxFuture<'a, ControlResult<String>> {
            panic!("unused")
        }
        fn merge_clear<'a>(&'a self, _worktree: &'a str) -> BoxFuture<'a, ControlResult<usize>> {
            panic!("unused")
        }
        fn merge_list<'a>(
            &'a self,
            _worktree: &'a str,
        ) -> BoxFuture<'a, ControlResult<Vec<thegn_core::db::MergeQueueRow>>> {
            panic!("unused")
        }
        fn pr_status(&self) -> BoxFuture<'_, ControlResult<Vec<thegn_svc::control::PrStatusRow>>> {
            panic!("unused")
        }
        fn notify_push(
            &self,
            _note: thegn_svc::control::PushedNote,
        ) -> BoxFuture<'_, ControlResult<i64>> {
            panic!("unused")
        }
        fn lease_status(&self) -> BoxFuture<'_, ControlResult<Vec<thegn_core::store::LeaseRow>>> {
            panic!("unused")
        }

        fn attach<'a>(
            &'a self,
            _client_id: &'a str,
            _session: &'a str,
            _kind: AttachKind,
            _rows: u16,
            _cols: u16,
            _history: bool,
        ) -> BoxFuture<'a, ControlResult<AttachReply>> {
            Box::pin(async { Err(ControlError::Unimplemented("unused test attach")) })
        }

        fn subscribe(
            &self,
        ) -> tokio::sync::broadcast::Receiver<Arc<thegn_core::control_wire::EventFrame>> {
            let (tx, rx) = tokio::sync::broadcast::channel(1);
            drop(tx);
            rx
        }

        fn shutdown(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }

        fn git_sync(&self, req: GitSyncReq) -> BoxFuture<'_, ControlResult<GitSyncReply>> {
            Box::pin(async move {
                Ok(GitSyncReply {
                    op: req.op,
                    note: Some(req.worktree),
                })
            })
        }

        fn worktree_remove(
            &self,
            req: WorktreeRemoveReq,
        ) -> BoxFuture<'_, ControlResult<WorktreeRemoveReply>> {
            Box::pin(async move {
                Ok(WorktreeRemoveReply {
                    worktree: req.worktree,
                    deleted_files: req.delete_files,
                })
            })
        }

        fn sidebar_reorder(&self, _req: SidebarReorderReq) -> BoxFuture<'_, ControlResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn notify_mark_all_read(
            &self,
            _req: NotifyMarkAllReadReq,
        ) -> BoxFuture<'_, ControlResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn merge_drain(
            &self,
            req: serde_json::Value,
        ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
            self.seen.lock().unwrap().push(("merge.drain", req));
            Box::pin(async { Ok(serde_json::json!({"started": true})) })
        }

        fn zone_assign(
            &self,
            req: ZoneAssignReq,
        ) -> BoxFuture<'_, ControlResult<thegn_svc::control::ZoneAssignReply>> {
            self.seen
                .lock()
                .unwrap()
                .push(("zones.assign", serde_json::to_value(&req).unwrap()));
            Box::pin(async move {
                Ok(thegn_svc::control::ZoneAssignReply {
                    repo: req.repo,
                    zone: req.zone,
                })
            })
        }
    }

    fn req(id: &str, worktree: Option<&str>, args: serde_json::Value) -> ActionInvokeReq {
        ActionInvokeReq {
            id: id.into(),
            worktree: worktree.map(str::to_owned),
            session: None,
            path: None,
            args,
            remote_composed: false,
        }
    }

    /// THE-4789: the open an action becomes keeps the provenance the transport
    /// recorded, whatever the args say.
    #[tokio::test]
    async fn new_terminal_carries_the_transports_provenance_into_the_open() {
        let api = ActionApi::default();
        for remote_composed in [true, false] {
            let args = serde_json::json!({
                "argv": ["sh"], "rows": 24, "cols": 80, "remote_composed": !remote_composed,
            });
            let mut request = req("new-terminal", None, args);
            request.remote_composed = remote_composed;
            invoke(&api, request).await.unwrap();
        }
        let seen = api.seen.lock().unwrap();
        assert_eq!(
            *seen,
            vec![
                ("sessions.open", serde_json::json!(true)),
                ("sessions.open", serde_json::json!(false)),
            ]
        );
    }

    #[tokio::test]
    async fn catalog_mutating_families_and_session_route_dispatch_happily() {
        let api = ActionApi::default();
        let git = invoke(
            &api,
            req("git-push", Some("/work/tree"), serde_json::json!({})),
        )
        .await
        .unwrap();
        assert_eq!(git.result["op"], "push");
        let removed = invoke(
            &api,
            req("close-worktree", Some("/work/tree"), serde_json::json!({})),
        )
        .await
        .unwrap();
        assert_eq!(removed.result["worktree"], "/work/tree");
        let reordered = invoke(
            &api,
            req(
                "move-item-up",
                None,
                serde_json::json!({"kind":"workspace", "repo":"/repo"}),
            ),
        )
        .await
        .unwrap();
        assert_eq!(reordered.result["ok"], true);
        let wrong_way = invoke(
            &api,
            req(
                "move-item-up",
                None,
                serde_json::json!({"kind":"workspace", "repo":"/repo", "direction":"down"}),
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(
            wrong_way.code(),
            thegn_svc::control::ControlErrorCode::BadRequest
        );
        let notified = invoke(&api, req("mark-all-read", None, serde_json::json!({})))
            .await
            .unwrap();
        assert_eq!(notified.result["ok"], true);
        let session = invoke(
            &api,
            req(
                "new-terminal",
                None,
                serde_json::json!({"argv":["sh"],"rows":24,"cols":80}),
            ),
        )
        .await
        .unwrap();
        assert_eq!(session.result["id"], "session-1");
    }

    #[tokio::test]
    async fn invoke_refuses_local_host_only_and_missing_catalog_and_rejects_unknown_ids() {
        let api = ActionApi::default();
        for (id, expected) in [
            ("help", thegn_svc::control::ControlErrorCode::ActionLocal),
            (
                "media-next",
                thegn_svc::control::ControlErrorCode::ActionLocal,
            ),
            (
                "media-chapter-next",
                thegn_svc::control::ControlErrorCode::ActionHostOnly,
            ),
            (
                "clone-open",
                thegn_svc::control::ControlErrorCode::ActionCatalogMissing,
            ),
            (
                "not-a-real-action",
                thegn_svc::control::ControlErrorCode::NotFound,
            ),
        ] {
            let error = invoke(&api, req(id, None, serde_json::json!({})))
                .await
                .unwrap_err();
            assert_eq!(error.code(), expected, "{id}");
        }
        let bad = invoke(
            &api,
            req(
                "git-push",
                Some("/work/tree"),
                serde_json::json!({"op":"not-an-operation"}),
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(bad.code(), thegn_svc::control::ControlErrorCode::BadRequest);
    }

    #[tokio::test]
    async fn merge_drain_and_zone_assign_dispatch_to_their_verbs() {
        let api = ActionApi::default();
        let drained = invoke(
            &api,
            req("merge-drain", Some("/w"), serde_json::Value::Null),
        )
        .await
        .unwrap();
        assert_eq!(drained.result["started"], true);
        let mut assign = req("zone-assign", None, serde_json::json!({"zone": "dev"}));
        assign.path = Some("/r".into());
        let assigned = invoke(&api, assign).await.unwrap();
        assert_eq!(assigned.result["repo"], "/r");
        assert_eq!(assigned.result["zone"], "dev");
        let mut neither = req("zone-assign", None, serde_json::json!({}));
        neither.path = Some("/r".into());
        let refused = invoke(&api, neither).await.unwrap_err();
        assert_eq!(
            refused.code(),
            thegn_svc::control::ControlErrorCode::BadRequest
        );
        let seen = api.seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "the refused assign never reached the API");
        assert_eq!(
            seen[0],
            ("merge.drain", serde_json::json!({"worktree": "/w"}))
        );
        assert_eq!(seen[1].0, "zones.assign");
        assert_eq!(seen[1].1["repo"], "/r");
        assert_eq!(seen[1].1["zone"], "dev");
    }
}
