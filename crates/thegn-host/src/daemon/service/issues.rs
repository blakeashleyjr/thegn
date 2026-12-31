//! ControlApi issues verbs for `DaemonService` (moved out of service.rs, THE-4491).
//!
//! Agent orchestration (THE-57). Issue verbs route through `IssueRouter` (the
//! same provider seam the panel hydrates from), built per-call from `[issues]`
//! config: the reqwest calls are async and this is already on the daemon
//! runtime.

use super::*;
use thegn_core::seam::SeamError as _;

impl DaemonService {
    pub(super) fn issues_comment_impl<'a>(
        &'a self,
        id: &'a str,
        body: &'a str,
        repo: Option<&'a str>,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            let shown_id: String = id.chars().take(256).collect();
            let issues_cfg = self.issue_config_for_repo(repo).await?;
            if plugin_issue_namespace(id).is_some() {
                return Err(ControlError::FailedPrecondition(
                    "issues.comment is not enabled for plugin providers".into(),
                ));
            }
            let router = crate::plugin_providers::daemon_issue_router(&issues_cfg);
            match account {
                Some(account) => {
                    let issue_ref = control_issue_ref(id, account)?;
                    router.add_comment_ref(&issue_ref, body).await
                }
                None => router.add_comment(id, body).await,
            }
            .map_err(|e| issue_router_control_error("comment", &shown_id, e))
        })
    }

    pub(super) fn issues_comment_confined_impl<'a>(
        &'a self,
        id: &'a str,
        body: &'a str,
        repo: Option<&'a str>,
        account: Option<&'a str>,
        caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<()>> {
        Box::pin(async move {
            let canonical = serde_json::json!({
                "body": body,
                "repo": repo,
                "account": account,
            });
            crate::daemon::lead_caps::outward::gate(self, "issues.comment", id, canonical, &caller)
                .await?;
            self.issues_comment(id, body, repo, account).await
        })
    }

    pub(super) fn issues_create_impl<'a>(
        &'a self,
        draft: &'a thegn_core::issue::IssueDraft,
        repo: Option<&'a str>,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        Box::pin(async move {
            let issues_cfg = self.issue_config_for_repo(repo).await?;
            let (router, target) =
                thegn_svc::issue::IssueRouter::for_create(&issues_cfg, None, "linear", account)
                    .map_err(|error| issue_router_control_error("create", "tracker", error))?;
            router
                .create_issue_on(&target, draft)
                .await
                .map_err(|error| issue_router_control_error("create", "tracker", error))
        })
    }

    pub(super) fn issues_create_confined_impl<'a>(
        &'a self,
        draft: &'a thegn_core::issue::IssueDraft,
        repo: Option<&'a str>,
        account: Option<&'a str>,
        caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        Box::pin(async move {
            let body = serde_json::json!({ "draft": draft, "repo": repo, "account": account });
            crate::daemon::lead_caps::outward::gate(
                self,
                "issues.create",
                "tracker",
                body,
                &caller,
            )
            .await?;
            self.issues_create(draft, repo, account).await
        })
    }

    pub(super) fn issues_get_impl<'a>(
        &'a self,
        id: &'a str,
        repo: Option<&'a str>,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::IssueDetail>> {
        Box::pin(async move {
            let shown_id: String = id.chars().take(256).collect();
            let issues_cfg = self.issue_config_for_repo(repo).await?;
            let router = crate::plugin_providers::daemon_issue_router(&issues_cfg);
            require_live_plugin_issue(&router, id)?;
            let result = match account {
                Some(account) => {
                    let issue_ref = control_issue_ref(id, account)?;
                    router.get_issue_ref(&issue_ref).await
                }
                None => router.get_issue(id).await,
            };
            result.map_err(|e| issue_router_control_error("get", &shown_id, e))
        })
    }

    pub(super) fn issues_list_impl<'a>(
        &'a self,
        filter: &'a thegn_core::issue::IssueFilter,
        repo: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<IssueListing>> {
        Box::pin(async move {
            if filter.assignee_me || filter.repo.is_some() {
                return Err(ControlError::InvalidArgument(
                    "issues.list does not support assignee_me or the IssueFilter repository field; use the separate repo argument for configuration scope".into(),
                ));
            }
            if filter.cursor.as_deref() == Some("") {
                return Err(ControlError::InvalidArgument(
                    "issues.list cursor must not be empty".into(),
                ));
            }
            let issues_cfg = self.issue_config_for_repo(repo).await?;
            let router = crate::plugin_providers::daemon_issue_router(&issues_cfg);
            let has_linear_filter = filter.team.is_some() || !filter.labels.is_empty();
            let accounts: Vec<_> = router
                .list_accounts()
                .into_iter()
                .filter(|account| !has_linear_filter || account.provider == "linear")
                .collect();
            let account_keys: Vec<_> = accounts
                .iter()
                .map(|account| (account.provider.clone(), account.account.clone()))
                .collect();
            let filters = normalized_issue_list_filters(filter)?;
            let config_bytes = serde_json::to_vec(&issues_cfg)
                .map_err(|error| ControlError::Internal(anyhow::anyhow!(error)))?;
            use sha2::Digest as _;
            let config_digest = thegn_core::util::hex_lower(sha2::Sha256::digest(config_bytes));
            let cursor_state = match filter.cursor.as_deref() {
                Some(token) => {
                    let state = issue_list_cursor_decode(token)?;
                    if !issue_list_cursor_scope_matches(
                        &state,
                        repo,
                        &account_keys,
                        &filters,
                        &config_digest,
                    ) {
                        return Err(ControlError::InvalidArgument(
                            "issues.list cursor scope changed".into(),
                        ));
                    }
                    Some(state)
                }
                None => None,
            };
            if accounts.is_empty() {
                if cursor_state.is_some() {
                    return Err(ControlError::InvalidArgument(
                        "issues.list cursor scope changed".into(),
                    ));
                }
                if has_linear_filter {
                    return Err(issue_router_control_error(
                        "list",
                        "filters",
                        thegn_svc::issue::IssueError::unsupported(
                            "no configured Linear account permits the requested team pin",
                        ),
                    ));
                }
                return Err(ControlError::Unimplemented("no issue tracker configured"));
            }
            let mut state = match filter.cursor.as_deref() {
                Some(_) => cursor_state.ok_or_else(|| {
                    ControlError::InvalidArgument("issues.list cursor is invalid".into())
                })?,
                None => IssueListCursor {
                    version: 1,
                    workspace: repo.map(str::to_owned),
                    accounts: account_keys,
                    filters,
                    config_digest,
                    positions: (0..accounts.len())
                        .map(|_| IssueListAccountPosition {
                            provider_cursor: None,
                            complete: false,
                            seen_cursors: Vec::new(),
                            pages_read: 0,
                        })
                        .collect(),
                    incomplete: Vec::new(),
                    failures: Vec::new(),
                    traversal_index: 0,
                    buffered: Vec::new(),
                },
            };

            let limit = if filter.limit == 0 {
                ISSUE_LIST_DEFAULT_LIMIT
            } else {
                filter.limit
            };
            let mut issues = take_buffered_issues(&mut state.buffered, limit);
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
            let mut provider_reads = 0usize;
            let mut unsupported_accounts = 0usize;
            while issues.len() < limit && provider_reads < 4 {
                while state.traversal_index < accounts.len()
                    && state.positions[state.traversal_index].complete
                {
                    state.traversal_index += 1;
                }
                if state.traversal_index >= accounts.len() {
                    break;
                }
                let index = state.traversal_index;
                let account = &accounts[index];
                let position = &mut state.positions[index];
                let continuation = position.provider_cursor.as_deref();
                provider_reads += 1;
                let page_result = tokio::time::timeout_at(
                    deadline,
                    router.list_account_page(account, filter, limit.clamp(1, 200), continuation),
                )
                .await;
                match page_result {
                    Ok(Ok(page)) => {
                        position.pages_read += 1;
                        state.buffered.extend(page.issues.into_iter().filter_map(|issue| {
                            match thegn_svc::issue::validate_issue_identity(&issue) {
                                Ok(()) => Some(issue),
                                Err(error) => {
                                    tracing::warn!(target: "thegn::daemon::service", account = %account.display_account, error = %error, "issues.list page identity rejected");
                                    None
                                }
                            }
                        }));
                        if let Some(next) = page.next_cursor {
                            let cursor_fingerprint =
                                thegn_core::util::hex_lower(sha2::Sha256::digest(next.as_bytes()));
                            if position.seen_cursors.contains(&cursor_fingerprint)
                                || position.pages_read >= ISSUE_LIST_ACCOUNT_PAGE_BUDGET
                            {
                                state.incomplete.push(IssueListGap {
                                    account: account.display_account.clone(),
                                    provider: account.provider.clone(),
                                    kind: "partial".into(),
                                    reason: if position.pages_read >= ISSUE_LIST_ACCOUNT_PAGE_BUDGET
                                    {
                                        "provider account page budget exhausted".into()
                                    } else {
                                        "provider continuation cycled".into()
                                    },
                                });
                                position.complete = true;
                                position.provider_cursor = None;
                                state.traversal_index += 1;
                            } else {
                                position.seen_cursors.push(cursor_fingerprint);
                                position.provider_cursor = Some(next);
                            }
                        } else {
                            position.complete = true;
                            state.traversal_index += 1;
                        }
                    }
                    Ok(Err(thegn_svc::issue::IssueError::PartialList {
                        issues: rows,
                        reason,
                    })) => {
                        state.buffered.extend(rows.into_iter().filter_map(|issue| {
                            thegn_svc::issue::validate_issue_identity(&issue)
                                .ok()
                                .map(|_| issue)
                        }));
                        state.incomplete.push(IssueListGap {
                            account: account.display_account.clone(),
                            provider: account.provider.clone(),
                            kind: "partial".into(),
                            reason: reason.to_string(),
                        });
                        position.complete = true;
                        position.provider_cursor = None;
                        state.traversal_index += 1;
                    }
                    Ok(Err(error @ thegn_svc::issue::IssueError::Unsupported(_))) => {
                        unsupported_accounts += 1;
                        state.failures.push(IssueListFailure {
                            account: account.display_account.clone(),
                            provider: account.provider.clone(),
                            class: error.class(),
                        });
                        let reason = error.to_string();
                        state.incomplete.push(IssueListGap {
                            account: account.display_account.clone(),
                            provider: account.provider.clone(),
                            kind: "failed".into(),
                            reason,
                        });
                        position.complete = true;
                        state.traversal_index += 1;
                    }
                    Ok(Err(error)) => {
                        state.failures.push(IssueListFailure {
                            account: account.display_account.clone(),
                            provider: account.provider.clone(),
                            class: error.class(),
                        });
                        let reason = error.to_string();
                        state.incomplete.push(IssueListGap {
                            account: account.display_account.clone(),
                            provider: account.provider.clone(),
                            kind: "failed".into(),
                            reason,
                        });
                        position.complete = true;
                        state.traversal_index += 1;
                    }
                    Err(_) => {
                        state.failures.push(IssueListFailure {
                            account: account.display_account.clone(),
                            provider: account.provider.clone(),
                            class: thegn_core::seam::ErrorClass::Transient,
                        });
                        state.incomplete.push(IssueListGap {
                            account: account.display_account.clone(),
                            provider: account.provider.clone(),
                            kind: "failed".into(),
                            reason: "issues.list request deadline exceeded".into(),
                        });
                        position.complete = true;
                        state.traversal_index += 1;
                    }
                }
                let remaining = limit.saturating_sub(issues.len());
                issues.extend(take_buffered_issues(&mut state.buffered, remaining));
            }
            if has_linear_filter && issues.is_empty() && unsupported_accounts == accounts.len() {
                return Err(issue_router_control_error(
                    "list",
                    "filters",
                    thegn_svc::issue::IssueError::unsupported(
                        "no configured Linear account permits the requested team or labels",
                    ),
                ));
            }
            if state.positions.iter().all(|position| position.complete)
                && issues.is_empty()
                && state.incomplete.len() == accounts.len()
                && state.incomplete.iter().all(|gap| gap.kind == "failed")
            {
                return Err(issue_list_all_failed_error(&state.failures));
            }
            let cursor = (state.positions.iter().any(|position| !position.complete)
                || !state.buffered.is_empty())
            .then(|| issue_list_cursor_encode(&state))
            .transpose()?;
            Ok(IssueListing {
                issues,
                complete: cursor.is_none() && state.incomplete.is_empty(),
                cursor,
                incomplete: state.incomplete,
            })
        })
    }

    pub(super) fn issues_update_impl<'a>(
        &'a self,
        id: &'a str,
        patch: &'a thegn_core::issue::IssuePatch,
        repo: Option<&'a str>,
        account: Option<&'a str>,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        Box::pin(async move {
            let shown_id: String = id.chars().take(256).collect();
            let issues_cfg = self.issue_config_for_repo(repo).await?;
            if plugin_issue_namespace(id).is_some() {
                return Err(ControlError::FailedPrecondition(
                    "issues.update is not enabled for plugin providers".into(),
                ));
            }
            let router = crate::plugin_providers::daemon_issue_router(&issues_cfg);
            match account {
                Some(account) => {
                    let issue_ref = control_issue_ref(id, account)?;
                    router.update_issue_ref(&issue_ref, patch).await
                }
                None => router.update_issue(id, patch).await,
            }
            .map_err(|e| issue_router_control_error("update", &shown_id, e))
        })
    }

    pub(super) fn issues_update_confined_impl<'a>(
        &'a self,
        id: &'a str,
        patch: &'a thegn_core::issue::IssuePatch,
        repo: Option<&'a str>,
        account: Option<&'a str>,
        caller: LeadCaller,
    ) -> BoxFuture<'a, ControlResult<thegn_core::issue::Issue>> {
        Box::pin(async move {
            let body = serde_json::json!({
                "patch": patch,
                "repo": repo,
                "account": account,
            });
            crate::daemon::lead_caps::outward::gate(self, "issues.update", id, body, &caller)
                .await?;
            self.issues_update(id, patch, repo, account).await
        })
    }
}
