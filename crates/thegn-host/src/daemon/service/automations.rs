//! ControlApi automations verbs for `DaemonService` (moved out of service.rs, THE-4491).

use super::*;

impl DaemonService {
    pub(super) fn automations_enable_impl(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(crate::daemon::lead_caps::automations::enable(self, req))
    }

    pub(super) fn automations_halt_impl(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(crate::daemon::lead_caps::halt::halt(self, req))
    }

    pub(super) fn automations_list_impl(
        &self,
    ) -> BoxFuture<'_, ControlResult<Vec<thegn_svc::control::AutomationRuleInfo>>> {
        let cfg = Arc::clone(&self.config);
        Box::pin(async move {
            let effective = cfg.effective_automations();
            let rules = effective
                .compiled_rules()
                .map_err(|errors| ControlError::Conflict(errors.join("\n")))?;
            let profile = cfg.active_profile().is_some();
            let mut rows = self
                .with_db(move |db| {
                    use thegn_core::store::AutomationStore;
                    Ok(rules
                        .into_iter()
                        .map(|rule| thegn_svc::control::AutomationRuleInfo {
                            recent_outcome: db
                                .automation_runs(Some(&rule.id), 1)
                                .ok()
                                .and_then(|rows| rows.into_iter().next())
                                .map(|row| row.outcome),
                            name: rule.id,
                            enabled: rule.enabled,
                            trusted_layer: if profile { "global+profile" } else { "global" }.into(),
                            event: rule.event.as_str().into(),
                            action: rule.action.cap,
                            inert_reason: if !effective.enabled {
                                Some("automations disabled".into())
                            } else if !rule.enabled {
                                Some("rule disabled".into())
                            } else {
                                None
                            },
                        })
                        .collect::<Vec<_>>())
                })
                .await?;
            rows.extend(crate::daemon::lead_caps::automations::list_lead_rules(self).await?);
            // THE-2196: autopilot, visible as a read-only rule per repo.
            rows.extend(crate::daemon::lead_caps::automations::list_autopilot_rules(self).await?);
            Ok(rows)
        })
    }

    pub(super) fn automations_pause_impl(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(crate::daemon::lead_caps::automations_pause::pause(
            self, req,
        ))
    }

    pub(super) fn automations_put_impl(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(crate::daemon::lead_caps::automations::put(self, req))
    }

    pub(super) fn automations_resume_impl(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(crate::daemon::lead_caps::automations_pause::resume(
            self, req,
        ))
    }

    pub(super) fn automations_rm_impl(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(crate::daemon::lead_caps::automations::rm(self, req))
    }

    pub(super) fn automations_runs_impl(
        &self,
        req: serde_json::Value,
    ) -> BoxFuture<'_, ControlResult<serde_json::Value>> {
        Box::pin(crate::daemon::lead_caps::automations::runs(self, req))
    }

    pub(super) fn automations_test_impl(
        &self,
        request: thegn_svc::control::AutomationTestRequest,
    ) -> BoxFuture<'_, ControlResult<thegn_svc::control::AutomationTestReply>> {
        let cfg = Arc::clone(&self.config);
        Box::pin(async move {
            let event: thegn_core::automation::AutomationEvent =
                serde_json::from_value(request.event).map_err(|error| {
                    ControlError::Conflict(format!("invalid event fixture: {error}"))
                })?;
            event.validate_required_facts().map_err(|error| {
                ControlError::Conflict(format!("invalid event fixture: {error}"))
            })?;
            let rules = cfg
                .effective_automations()
                .compiled_rules()
                .map_err(|errors| ControlError::Conflict(errors.join("\n")))?;
            let rule = match rules.into_iter().find(|rule| rule.id == request.rule) {
                Some(rule) => rule,
                None => crate::daemon::lead_caps::automations::find_rule(self, &request.rule)
                    .await?
                    .ok_or_else(|| {
                        ControlError::NotFound(format!("automation rule {}", request.rule))
                    })?,
            };
            let decisions = thegn_core::automation::evaluate(
                std::slice::from_ref(&rule),
                &event,
                &thegn_core::automation::EvaluationState::new(),
                request.at.unwrap_or(event.occurred_at),
            );
            Ok(thegn_svc::control::AutomationTestReply {
                rule: rule.id,
                decisions: serde_json::to_value(decisions).map_err(anyhow::Error::from)?,
                executed: false,
            })
        })
    }
}
