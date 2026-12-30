//! ControlApi ci verbs for `DaemonService` (moved out of service.rs, THE-4500).

use super::*;

impl DaemonService {
    /// `ci.runs`: cache-first run history. A provider miss is deliberately
    /// isolated in `spawn_blocking`; control requests must never make the
    /// daemon's async runtime wait on `gh`/`glab`.
    pub(super) fn ci_runs_impl<'a>(
        &'a self,
        worktree: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, ControlResult<thegn_svc::control::CiRunsReply>> {
        Box::pin(async move {
            let requested = crate::ci_refresh::daemon_ci_runs_limit(limit, self.config.ci.max_runs)
                .map_err(ControlError::InvalidArgument)?;
            let path = if worktree.is_empty() {
                std::env::current_dir().map_err(|e| ControlError::Internal(e.into()))?
            } else {
                std::path::PathBuf::from(worktree)
            };
            let path_string = path.to_string_lossy().into_owned();
            self.confine_worktree(&path_string).await?;
            let location = self
                .with_db({
                    let path_string = path_string.clone();
                    move |db| {
                        use thegn_core::store::WorkspaceStore;
                        Ok(db
                            .worktrees()?
                            .into_iter()
                            .find(|row| row.worktree == path_string)
                            .map(|row| row.location)
                            .unwrap_or_default())
                    }
                })
                .await?;
            let registered_loc = thegn_core::remote::GitLoc::from_db(&path_string, Some(&location));
            if registered_loc.is_remote() && thegn_svc::bridge::for_loc(&registered_loc).is_none() {
                return Err(ControlError::Unavailable(
                    "remote CI status is unavailable while its sandbox is suspended".into(),
                ));
            }
            let worktree_key = thegn_core::remote::GitLoc::worktree_cache_key(&path);
            let branch_path = path.clone();
            let branch_location = location.clone();
            let branch_cfg = self.config.ci.clone();
            let (branch, context, repo_root, caps) = tokio::task::spawn_blocking(move || {
                let loc = thegn_core::remote::GitLoc::from_db(
                    &branch_path.to_string_lossy(),
                    Some(&branch_location),
                );
                if loc.is_remote() && thegn_svc::bridge::for_loc(&loc).is_none() {
                    return (
                        None,
                        None,
                        branch_path.clone(),
                        thegn_svc::control::CiControlCaps::default(),
                    );
                }
                let branch = loc
                    .git_out(&["rev-parse", "--abbrev-ref", "HEAD"])
                    // A detached HEAD reports the literal "HEAD": that is not a
                    // branch, so neither the provider filter nor the cache key
                    // may use it.
                    .filter(|branch| !branch.is_empty() && branch != "HEAD");
                let context = thegn_svc::ci::cache_context(&loc, &branch_cfg);
                let caps = thegn_svc::ci::provider_for(&loc, &branch_cfg)
                    .map(|provider| provider.caps())
                    .map(|caps| thegn_svc::control::CiControlCaps {
                        trigger: caps.trigger,
                        rerun_all: caps.rerun_all,
                        rerun_failed: caps.rerun_failed,
                        rerun_failed_or_canceled: caps.rerun_failed_or_canceled,
                        cancel: caps.cancel,
                    })
                    .unwrap_or_default();
                let repo_root = thegn_core::repo::main_worktree(&branch_path)
                    .unwrap_or_else(|| branch_path.clone());
                (branch, context, repo_root, caps)
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("CI runs task join: {e}")))?;
            let key = branch
                .as_deref()
                .filter(|branch| !branch.is_empty() && *branch != "HEAD")
                .map(|branch| crate::ci_refresh::repo_branch_ci_cache_key(&repo_root, branch))
                .unwrap_or_else(|| worktree_key.clone());
            let cached = self
                .with_db({
                    let key = key.clone();
                    let worktree_key = worktree_key.clone();
                    move |db| {
                        use thegn_core::store::CacheStore;
                        match db.get_ci_cache_entry(&key)? {
                            Some(entry) => Ok(Some(entry)),
                            None if key != worktree_key => db.get_ci_cache_entry(&worktree_key),
                            None => Ok(None),
                        }
                    }
                })
                .await
                .ok()
                .flatten()
                .and_then(|(json, cached_branch, fetched_at)| {
                    thegn_core::ci::decode_run_cache(&json)
                        .map(|cache| (cache, cached_branch, fetched_at))
                });
            if let Some((mut cache, cached_branch, fetched_at)) = cached.clone()
                && crate::ci_refresh::daemon_ci_cache_usable(
                    &cached_branch,
                    branch.as_deref(),
                    fetched_at,
                    thegn_core::util::now(),
                    self.config.ci.ttl_secs,
                )
                && thegn_core::ci::cache_context_matches(&cache.context, context.as_deref())
            {
                let before = cache.runs.len();
                cache
                    .runs
                    .retain(|run| thegn_svc::ci::validate_ci_id(&run.id).is_ok());
                cache.discarded_rows += before - cache.runs.len();
                cache.runs.truncate(requested);
                return Ok(thegn_svc::control::CiRunsReply {
                    worktree: path_string.clone(),
                    runs: serde_json::to_value(cache.runs).unwrap_or_default(),
                    discarded_rows: cache.discarded_rows,
                    source: "cache".into(),
                    fetched_at,
                    stale_reason: None,
                    caps,
                });
            }

            let last_good = cached.and_then(|(cache, cached_branch, fetched_at)| {
                crate::ci_refresh::daemon_ci_cache_last_good(
                    &cached_branch,
                    branch.as_deref(),
                    &cache.context,
                    context.as_deref(),
                )
                .then_some(crate::ci_refresh::LastGoodRuns { cache, fetched_at })
            });

            let cfg = self.config.ci.clone();
            // The provider list is written through as the shared repo/branch
            // cache row the panel, sidebar and log ingestion read, so fetch the
            // configured history depth and truncate only this reply.
            let fetch_limit = crate::ci_refresh::daemon_ci_provider_limit(requested, cfg.max_runs);
            let provider_path = path.clone();
            let provider_location = location.clone();
            let provider_branch = branch.clone();
            let runs_permit =
                acquire_fetch_permit(&CI_RUNS_FETCH_PERMITS, CI_RUNS_FETCH_PERMIT_WAIT)
                    .await
                    .map_err(|CiLogFetchBusy| runs_busy_error())?;
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let _cancel_on_drop = CancelOnDrop(cancel.clone());
            let fetched = tokio::task::spawn_blocking(move || {
                let _runs_permit = runs_permit;
                let loc = thegn_core::remote::GitLoc::from_db(
                    &provider_path.to_string_lossy(),
                    Some(&provider_location),
                );
                match thegn_svc::ci::provider_and_context_for_cancellable(&loc, &cfg, cancel) {
                    Some((client, context)) => (
                        Some(
                            client
                                .runs(&loc, provider_branch.as_deref(), fetch_limit)
                                .map_err(|error| anyhow::anyhow!("CI provider: {error}"))
                                .map_err(|error| format!("{error:#}")),
                        ),
                        context,
                    ),
                    None => (None, None),
                }
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("CI runs task join: {e}")))?;
            let (fetched, provider_context) = fetched;
            let reply = crate::ci_refresh::daemon_runs_outcome(
                fetched,
                last_good,
                thegn_core::util::now(),
                requested,
            )?;
            if reply.write_cache
                && let Ok(json) = serde_json::to_string(&thegn_core::ci::CiRunCache {
                    runs: reply.runs.clone(),
                    discarded_rows: reply.discarded_rows,
                    context: provider_context.clone().unwrap_or_default(),
                })
            {
                let path_for_write = path.clone();
                let branch_for_write = branch.clone();
                let context_for_write = provider_context.clone();
                let _ = self
                    .with_db(move |db| {
                        crate::ci_refresh::put_ci_cache_write_through(
                            db,
                            &path_for_write,
                            branch_for_write
                                .as_deref()
                                .filter(|branch| !branch.is_empty() && *branch != "HEAD")
                                .unwrap_or(""),
                            &json,
                            context_for_write.as_deref(),
                        )
                    })
                    .await;
            }
            if let Some(reason) = reply.stale_reason.as_deref() {
                tracing::warn!(target: "thegn::ci", reason = %reason, "ci.runs served the last good cached list");
            }
            let mut runs = reply.runs;
            runs.truncate(requested);
            Ok(thegn_svc::control::CiRunsReply {
                worktree: path_string,
                runs: serde_json::to_value(runs).unwrap_or_default(),
                discarded_rows: reply.discarded_rows,
                source: reply.source.into(),
                fetched_at: reply.fetched_at,
                stale_reason: reply.stale_reason,
                caps,
            })
        })
    }

    /// `ci.logs`: cache-first bounded log read. On a miss the provider call,
    /// including its job-detail lookup, lives in the blocking lane and the
    /// redacted/tail-capped entry is written only as a best-effort cache side
    /// effect.
    pub(super) fn ci_logs_impl<'a>(
        &'a self,
        worktree: &'a str,
        run_id: &'a str,
        job_id: &'a str,
        tail_lines: Option<usize>,
    ) -> BoxFuture<'a, ControlResult<thegn_svc::control::CiLogsReply>> {
        Box::pin(async move {
            thegn_svc::ci::validate_ci_id(run_id)
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            thegn_svc::ci::validate_ci_id(job_id)
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            if tail_lines == Some(0) {
                return Err(ControlError::InvalidArgument(
                    "tail_lines must be at least 1".into(),
                ));
            }
            let path = if worktree.is_empty() {
                std::env::current_dir().map_err(|e| ControlError::Internal(e.into()))?
            } else {
                std::path::PathBuf::from(worktree)
            };
            let path_string = path.to_string_lossy().into_owned();
            self.confine_worktree(&path_string).await?;
            let key = thegn_core::remote::GitLoc::worktree_cache_key(&path);
            let run_id_owned = run_id.to_string();
            let job_id_owned = job_id.to_string();
            let flight = CI_LOG_FLIGHTS
                .enter(
                    (key.clone(), run_id_owned.clone(), job_id_owned.clone()),
                    crate::ci_refresh::MAX_LOG_INGEST_WALL,
                )
                .await
                .map_err(|CiLogFlightBusy| {
                    ControlError::Unavailable(format!(
                        "another ci.logs request for run {run_id_owned} job {job_id_owned} is still fetching; retry shortly"
                    ))
                })?;
            let _permit = acquire_fetch_permit(&CI_LOG_FETCH_PERMITS, CI_LOG_FETCH_PERMIT_WAIT)
                .await
                .map_err(|CiLogFetchBusy| {
                    ControlError::Unavailable(format!(
                        "{MAX_CONCURRENT_CI_LOG_FETCHES} CI log fetches are already running; retry ci.logs for run {run_id_owned} job {job_id_owned} shortly"
                    ))
                })?;
            let cfg = self.config.ci.clone();
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let _cancel_on_drop = CancelOnDrop(cancel.clone());
            let identity_path = path.clone();
            let identity_run = run_id_owned.clone();
            let identity_job = job_id_owned.clone();
            let detail_cancel = cancel.clone();
            let (client, current_context, identity) = tokio::task::spawn_blocking(move || {
                let deadline = std::time::Instant::now() + CI_LOGS_OPERATION_DEADLINE;
                let loc = thegn_core::remote::GitLoc::for_worktree(&identity_path);
                let (client, context) = thegn_svc::ci::provider_and_context_for_deadline(
                    &loc,
                    &cfg,
                    detail_cancel,
                    Some(deadline),
                )?;
                let detail = client
                    .run_detail(&loc, &identity_run)
                    .map_err(|error| error.to_string());
                let identity =
                    crate::ci_refresh::log_fill_identity(&detail, &identity_run, &identity_job);
                Some((client, context, identity))
            })
            .await
            .map_err(|e| {
                ControlError::Internal(anyhow::anyhow!("CI logs identity task join: {e}"))
            })?
            .ok_or_else(crate::ci_refresh::daemon_no_provider_error)?;
            let identity_resolved = identity.resolved;
            let cached = if self.config.ci.log_cache_runs > 0 && identity_resolved {
                self.with_db({
                    let key = key.clone();
                    let run_id = run_id_owned.clone();
                    let job_id = job_id_owned.clone();
                    let attempt = identity.attempt;
                    move |db| {
                        use thegn_core::store::CacheStore;
                        db.get_ci_log_for_attempt(&key, &run_id, &job_id, attempt)
                    }
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            };
            let cached = cached.filter(|entry| {
                crate::ci_refresh::served_log_cache_hit(
                    entry,
                    &run_id_owned,
                    &job_id_owned,
                    current_context.as_deref(),
                )
            });
            if let Some(mut entry) = cached {
                let (text, truncated) = thegn_core::ci_log::served_window(
                    &entry.text,
                    tail_lines,
                    self.config.ci.log_tail_lines,
                    self.config.ci.log_max_bytes,
                );
                entry.text = text;
                entry.redacted = true;
                entry.truncated |= truncated;
                let fetched_at = entry.fetched_at;
                let truncated = entry.truncated;
                let redacted = entry.redacted;
                let redaction_changed = entry.redaction_changed;
                return Ok(thegn_svc::control::CiLogsReply {
                    worktree: path_string.clone(),
                    run_id: run_id_owned,
                    job_id: job_id_owned,
                    logs: vec![serde_json::to_value(entry).unwrap_or_default()],
                    source: "cache".into(),
                    fetched_at,
                    truncated,
                    redacted,
                    redaction_changed,
                    warnings: Vec::new(),
                });
            }

            let context = current_context;
            let provider_path = path.clone();
            let run_for_provider = run_id_owned.clone();
            let job_for_provider = job_id_owned.clone();
            let flight_for_provider = flight;
            let log_tail_lines = self.config.ci.log_tail_lines;
            let log_max_bytes = self.config.ci.log_max_bytes;
            let (mut entry, warnings, _flight) = tokio::task::spawn_blocking(move || {
                let flight = flight_for_provider;
                let loc = thegn_core::remote::GitLoc::for_worktree(&provider_path);
                let raw = client
                    .logs(&loc, &run_for_provider, &job_for_provider)
                    .map_err(|error| anyhow::anyhow!("CI provider: {error}"))?;
                let raw_truncated = raw.truncated;
                let mut entry = thegn_core::ci_log::CiLogEntry::new(
                    thegn_core::remote::GitLoc::worktree_cache_key(&provider_path),
                    run_for_provider,
                    job_for_provider,
                    identity.job_name,
                    &raw.text,
                    log_tail_lines.min(thegn_core::ci_log::HARD_MAX_LOG_LINES),
                    log_max_bytes.min(thegn_core::ci_log::HARD_MAX_LOG_BYTES),
                    thegn_core::util::now(),
                );
                entry.truncated |= raw_truncated;
                entry.head_sha = identity.head_sha;
                entry.attempt = identity.attempt;
                entry.context = context.unwrap_or_default();
                let warnings = identity
                    .warnings
                    .iter()
                    .map(|warning| thegn_svc::lsp::sanitize_for_terminal(warning))
                    .collect();
                Ok::<_, anyhow::Error>((entry, warnings, flight))
            })
            .await
            .map_err(|e| ControlError::Internal(anyhow::anyhow!("CI logs task join: {e}")))?
            .map_err(ControlError::Internal)?;

            if self.config.ci.log_cache_runs > 0
                && identity_resolved
                && thegn_core::ci_log::cacheable_log_entry(&entry)
            {
                let entry_for_write = entry.clone();
                let _ = self
                    .with_db(move |db| {
                        use thegn_core::store::CacheStore;
                        db.put_ci_log(&entry_for_write)
                    })
                    .await;
            }
            let (text, truncated) = thegn_core::ci_log::served_window(
                &entry.text,
                tail_lines,
                self.config.ci.log_tail_lines,
                self.config.ci.log_max_bytes,
            );
            entry.text = text;
            entry.redacted = true;
            entry.truncated |= truncated;
            let fetched_at = entry.fetched_at;
            let truncated = entry.truncated;
            let redacted = entry.redacted;
            let redaction_changed = entry.redaction_changed;
            Ok(thegn_svc::control::CiLogsReply {
                worktree: path_string,
                run_id: run_id_owned,
                job_id: job_id_owned,
                logs: vec![serde_json::to_value(entry).unwrap_or_default()],
                source: "provider".into(),
                fetched_at,
                truncated,
                redacted,
                redaction_changed,
                warnings,
            })
        })
    }
}
