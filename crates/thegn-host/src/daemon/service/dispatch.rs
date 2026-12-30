//! ControlApi dispatch verbs for `DaemonService` (moved out of service.rs, THE-4491).
//!
//! Agent orchestration (THE-57). The dispatch verbs are local DB work, on
//! `spawn_blocking` like the merge verbs.

use super::*;

impl DaemonService {
    pub(super) fn dispatch_note_impl(
        &self,
        id: i64,
        req: thegn_svc::control::DispatchWorkerWriteReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::DispatchNoteReply>> {
        let secret = match thegn_core::parse_capability_token(&req.token) {
            Ok(secret) => secret,
            Err(refusal) => {
                tracing::warn!(target: "thegn::dispatch", dispatch_id = id, refusal = refusal.kind(), "worker dispatch capability refused");
                return Box::pin(async move {
                    Err(ControlError::FailedPrecondition(format!(
                        "dispatch capability refused: {}",
                        refusal.kind()
                    )))
                });
            }
        };
        if let Err(error) = thegn_core::pipeline_report::note_text(&req.text) {
            return Box::pin(async move { Err(ControlError::InvalidArgument(error.to_string())) });
        }
        Box::pin(async move {
            let outcome = self
                .with_db(move |db| {
                    let verified = db.verify_dispatch_capability(
                        &secret,
                        id,
                        thegn_core::CapabilityVerb::Note,
                        thegn_core::util::now_ms(),
                    )?;
                    match verified {
                        Err(refusal) => Ok(Err(refusal)),
                        Ok(_grant) => match db.append_dispatch_note_record(id, &req.text) {
                            Ok(note) => Ok(Ok(Ok(thegn_svc::control::DispatchNoteReply {
                                id,
                                note_id: note.id,
                                created_at_ms: note.created_at_ms,
                            }))),
                            Err(error)
                                if error
                                    .downcast_ref::<thegn_core::db::DispatchNoteQuotaExceeded>()
                                    .is_some() =>
                            {
                                Ok(Ok(Err(error.to_string())))
                            }
                            Err(error) => Err(error),
                        },
                    }
                })
                .await?;
            outcome.map_err(|refusal| {
                tracing::warn!(target: "thegn::dispatch", dispatch_id = id, refusal = refusal.kind(), "worker dispatch capability refused");
                if refusal == thegn_core::CapabilityRefusal::RowMissing {
                    ControlError::NotFound(format!("dispatch {id} does not exist"))
                } else {
                    ControlError::FailedPrecondition(format!("dispatch capability refused: {}", refusal.kind()))
                }
            })?
            .map_err(ControlError::ResourceExhausted)
        })
    }

    pub(super) fn dispatch_put_impl(
        &self,
        req: thegn_svc::control::DispatchPutReq,
    ) -> BoxFuture<'_, ControlResult<thegn_core::issue::AgentDispatch>> {
        Box::pin(async move {
            thegn_core::identity::validate_path_identity_name(&req.agent_name, "agent name", false)
                .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            thegn_core::identity::validate_path_identity_name(
                req.agent_name.trim(),
                "agent name",
                false,
            )
            .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
            if let Err(error) =
                thegn_core::pipeline_report::dispatch_text_field("issue_id", &req.issue_id)
            {
                return Err(ControlError::InvalidArgument(error.to_string()));
            }
            if let Err(error) = thegn_core::pipeline_report::dispatch_text_field(
                "worktree_path",
                &req.worktree_path,
            ) {
                return Err(ControlError::InvalidArgument(error.to_string()));
            }
            let raw_issue = req.issue_id.clone();
            let raw_worktree = req.worktree_path.clone();
            let (issue_id, worktree_path) = match tokio::task::spawn_blocking(move || {
                crate::cmd::dispatch::dispatch_identity(&raw_issue, &raw_worktree)
            })
            .await
            {
                Ok(Ok(identity)) => identity,
                Ok(Err(error)) => {
                    return Err(map_dispatch_put_error(anyhow::Error::new(
                        DispatchIdentityRefused(format!("{error:#}")),
                    )));
                }
                Err(join) => {
                    return Err(ControlError::Internal(anyhow::anyhow!(
                        "dispatch identity task join: {join}"
                    )));
                }
            };
            let stage_order = self.config.pipeline.stage_names();
            let dispatch = self
                .with_db(move |db| {
                    use thegn_core::store::NotificationStore;
                    if let Some(parent_id) = req.parent_id
                        && let Some(parent) = db.get_dispatch(parent_id)?
                        && let Err(conflict) = thegn_core::db::check_parent_stage(
                            &stage_order,
                            parent.stage.as_deref(),
                            req.stage.as_deref(),
                        )
                    {
                        return Err(anyhow::Error::new(thegn_core::db::ParentDispatchConflict {
                            parent_id,
                            reason: conflict.reason,
                        }));
                    }
                    let id = db.put_dispatch_with_parent_check_led(
                        thegn_core::issue::NewDispatch {
                            issue_id: &issue_id,
                            worktree_path: &worktree_path,
                            agent_name: &req.agent_name,
                            stage: req.stage.as_deref(),
                            parent_id: req.parent_id,
                            session_id: req.session_id.as_deref(),
                            artifact_path: req.artifact_path.as_deref(),
                            chunk_path: None,
                        },
                        req.lead
                            .as_ref()
                            .map_or(thegn_core::db::LeadProof::Unbound, |lead| lead.proof()),
                    )?;
                    db.get_dispatch(id)?
                        .ok_or_else(|| anyhow::anyhow!("dispatch {id} vanished after insert"))
                })
                .await
                .map_err(|error| match error {
                    ControlError::Internal(error) => map_dispatch_put_error(error),
                    other => other,
                })?;
            crate::daemon::lead_caps::feed::dispatch_status(&self.events, dispatch.id);
            self.views.poke(&thegn_core::view::TopicId::Pipeline);
            Ok(dispatch)
        })
    }

    pub(super) fn dispatch_put_confined_impl(
        &self,
        req: thegn_svc::control::DispatchPutReq,
        _caller: LeadCaller,
    ) -> BoxFuture<'_, ControlResult<thegn_core::issue::AgentDispatch>> {
        Box::pin(async move {
            // b155 (6f): while paused the Lead can read but not spawn.
            self.refuse_while_paused().await?;
            self.dispatch_put(req).await
        })
    }

    pub(super) fn dispatch_report_impl(
        &self,
        id: i64,
        req: thegn_svc::control::DispatchWorkerWriteReq,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::DispatchReportReply>> {
        let secret = match thegn_core::parse_capability_token(&req.token) {
            Ok(secret) => secret,
            Err(refusal) => {
                tracing::warn!(target: "thegn::dispatch", dispatch_id = id, refusal = refusal.kind(), "worker dispatch capability refused");
                return Box::pin(async move {
                    Err(ControlError::FailedPrecondition(format!(
                        "dispatch capability refused: {}",
                        refusal.kind()
                    )))
                });
            }
        };
        if let Err(error) = thegn_core::pipeline_report::report_text(&req.text) {
            return Box::pin(async move { Err(ControlError::InvalidArgument(error.to_string())) });
        }
        Box::pin(async move {
            let outcome = self
                .with_db(move |db| worker_report_in_db(db, id, &secret, &req.text, &mut || {}))
                .await?;
            if outcome.is_ok() {
                crate::daemon::stage_executor::kick_row(id);
            }
            outcome.map_err(|refusal| {
                tracing::warn!(target: "thegn::dispatch", dispatch_id = id, refusal = refusal.kind(), "worker dispatch capability refused");
                if refusal == thegn_core::CapabilityRefusal::RowMissing {
                    ControlError::NotFound(format!("dispatch {id} does not exist"))
                } else {
                    ControlError::FailedPrecondition(format!("dispatch capability refused: {}", refusal.kind()))
                }
            })
        })
    }

    pub(super) fn dispatch_set_status_impl(
        &self,
        id: i64,
        status: thegn_core::issue::AgentDispatchStatus,
    ) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async move {
            self.with_db(move |db| {
                dispatch_set_status_with_proof(db, id, status, thegn_core::db::LeadProof::Unbound)
            })
            .await
            .map_err(|error| match error {
                ControlError::Internal(error) => map_dispatch_status_error(error),
                other => other,
            })?;
            crate::daemon::lead_caps::feed::dispatch_status(&self.events, id);
            self.views.poke(&thegn_core::view::TopicId::Pipeline);
            if status == thegn_core::issue::AgentDispatchStatus::Done {
                crate::daemon::stage_executor::kick_row(id);
            }
            Ok(())
        })
    }

    pub(super) fn dispatch_set_status_led_impl(
        &self,
        id: i64,
        status: thegn_core::issue::AgentDispatchStatus,
        lead: thegn_svc::control::DispatchLeadReq,
    ) -> BoxFuture<'_, ControlResult<()>> {
        Box::pin(async move {
            self.with_db(move |db| dispatch_set_status_with_proof(db, id, status, lead.proof()))
                .await
                .map_err(|error| match error {
                    ControlError::Internal(error) => map_dispatch_status_error(error),
                    other => other,
                })?;
            crate::daemon::lead_caps::feed::dispatch_status(&self.events, id);
            self.views.poke(&thegn_core::view::TopicId::Pipeline);
            if status == thegn_core::issue::AgentDispatchStatus::Done {
                crate::daemon::stage_executor::kick_row(id);
            }
            Ok(())
        })
    }

    pub(super) fn dispatches_list_impl(
        &self,
        before: Option<i64>,
        limit: usize,
    ) -> BoxFuture<'_, ControlResult<DispatchPage>> {
        Box::pin(async move {
            if limit == 0 || limit > Db::ROSTER_ACTIVE_LIMIT {
                return Err(ControlError::InvalidArgument(format!(
                    "limit must be between 1 and {}",
                    Db::ROSTER_ACTIVE_LIMIT
                )));
            }
            let cursor_label = before.map_or_else(|| "unknown".to_string(), |id| id.to_string());
            self.with_db(move |db| {
                use thegn_core::store::NotificationStore;
                if let Some(id) = before
                    && db.get_dispatch(id)?.is_none()
                {
                    return Ok(None);
                }
                let (dispatches, truncated) = db.dispatch_history_page(before, limit)?;
                let next_before = if truncated {
                    dispatches.last().map(|row| row.id)
                } else {
                    None
                };
                Ok(Some(DispatchPage {
                    dispatches,
                    truncated,
                    next_before,
                }))
            })
            .await?
            .ok_or_else(|| {
                ControlError::NotFound(format!("dispatch {cursor_label} (the before cursor)"))
            })
        })
    }
}
