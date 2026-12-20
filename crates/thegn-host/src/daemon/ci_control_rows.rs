//! Provider-backed CI mutations exposed by the native control API.

use std::path::{Path, PathBuf};

use thegn_svc::control::{
    CiCancelReply, CiCancelReq, CiRerunReply, CiRerunReq, CiRerunScope, CiTriggerReply,
    CiTriggerReq, ControlError, ControlResult,
};

use super::service::DaemonService;

fn run_id_is_safe(run_id: &str) -> bool {
    !run_id.is_empty()
        && run_id.len() <= 20
        && run_id.as_bytes()[0] != b'0'
        && run_id.bytes().all(|b| b.is_ascii_digit())
        && run_id.parse::<u64>().is_ok_and(|id| id > 0)
}

fn scope(scope: CiRerunScope) -> thegn_core::ci::RerunScope {
    match scope {
        CiRerunScope::All => thegn_core::ci::RerunScope::All,
        CiRerunScope::Failed => thegn_core::ci::RerunScope::Failed,
        CiRerunScope::FailedOrCanceled => thegn_core::ci::RerunScope::FailedOrCanceled,
    }
}

fn require_rerun(caps: &thegn_core::ci::CiCaps, requested: CiRerunScope) -> ControlResult<()> {
    if !caps.rerun {
        return Err(ControlError::Unimplemented(
            "the configured CI provider does not support rerun",
        ));
    }
    if !caps.supports(scope(requested)) {
        return Err(ControlError::InvalidArgument(format!(
            "the configured CI provider does not support rerun scope {}",
            match requested {
                CiRerunScope::All => "all",
                CiRerunScope::Failed => "failed",
                CiRerunScope::FailedOrCanceled => "failed_or_canceled",
            }
        )));
    }
    Ok(())
}

fn require_cancel(caps: &thegn_core::ci::CiCaps) -> ControlResult<()> {
    if caps.cancel {
        Ok(())
    } else {
        Err(ControlError::Unimplemented(
            "the configured CI provider does not support cancel",
        ))
    }
}

fn require_trigger(caps: &thegn_core::ci::CiCaps) -> ControlResult<()> {
    if caps.trigger {
        Ok(())
    } else {
        Err(ControlError::Unimplemented(
            "the configured CI provider does not support trigger",
        ))
    }
}

fn perform_trigger(
    provider: &dyn thegn_svc::ci::CiProvider,
    loc: &thegn_core::remote::GitLoc,
    workflow: &str,
    inputs: &[(String, String)],
) -> ControlResult<()> {
    thegn_svc::ci::validate_workflow_selector(workflow)
        .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
    thegn_svc::ci::validate_trigger_inputs(inputs)
        .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
    require_trigger(&provider.caps())?;
    provider
        .trigger(loc, workflow, inputs)
        .map_err(provider_error)
}

fn perform_rerun(
    provider: &dyn thegn_svc::ci::CiProvider,
    loc: &thegn_core::remote::GitLoc,
    run_id: &str,
    requested: CiRerunScope,
) -> ControlResult<()> {
    require_rerun(&provider.caps(), requested)?;
    provider
        .rerun(loc, run_id, scope(requested))
        .map_err(provider_error)
}

fn perform_cancel(
    provider: &dyn thegn_svc::ci::CiProvider,
    loc: &thegn_core::remote::GitLoc,
    run_id: &str,
) -> ControlResult<()> {
    require_cancel(&provider.caps())?;
    provider.cancel(loc, run_id).map_err(provider_error)
}

fn provider_error(error: thegn_core::ci::CiError) -> ControlError {
    match error {
        thegn_core::ci::CiError::Unsupported(_) => {
            ControlError::Unimplemented("the CI provider does not support this operation")
        }
        thegn_core::ci::CiError::NotFound => ControlError::NotFound("CI run not found".into()),
        other => ControlError::FailedPrecondition(other.message()),
    }
}

impl DaemonService {
    pub(crate) async fn native_ci_trigger(
        &self,
        req: CiTriggerReq,
    ) -> ControlResult<CiTriggerReply> {
        thegn_svc::ci::validate_workflow_selector(&req.workflow)
            .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
        thegn_svc::ci::validate_trigger_inputs(&req.inputs)
            .map_err(|error| ControlError::InvalidArgument(error.to_string()))?;
        self.confine_worktree(&req.worktree).await?;
        let worktree = req.worktree.clone();
        let workflow = req.workflow.clone();
        let inputs = req.inputs.clone();
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || -> ControlResult<()> {
            let path = PathBuf::from(&worktree);
            let loc = thegn_core::remote::GitLoc::for_worktree_op(&path, "ci.trigger")
                .map_err(ControlError::FailedPrecondition)?;
            let Some(provider) = thegn_svc::ci::provider_for(&loc, &config.ci) else {
                return Err(ControlError::Unimplemented(
                    "no CI provider is configured for this worktree",
                ));
            };
            perform_trigger(provider.as_ref(), &loc, &workflow, &inputs)
        })
        .await
        .map_err(|error| {
            ControlError::Internal(anyhow::anyhow!("ci.trigger task join: {error}"))
        })??;
        self.views
            .poke(&thegn_core::view::TopicId::Panel(req.worktree));
        Ok(CiTriggerReply {
            workflow: req.workflow,
            note: None,
        })
    }

    pub(crate) async fn native_ci_rerun(&self, req: CiRerunReq) -> ControlResult<CiRerunReply> {
        if !run_id_is_safe(&req.run_id) {
            return Err(ControlError::InvalidArgument(
                "ci.rerun run_id must be a numeric provider run id".into(),
            ));
        }
        self.confine_worktree(&req.worktree).await?;
        let worktree = req.worktree.clone();
        let run_id = req.run_id.clone();
        let requested = req.scope;
        let config = self.config.clone();
        let result = tokio::task::spawn_blocking(move || -> ControlResult<CiRerunReply> {
            let path = PathBuf::from(&worktree);
            let loc = thegn_core::remote::GitLoc::for_worktree_op(&path, "ci.rerun")
                .map_err(ControlError::FailedPrecondition)?;
            let Some(provider) = thegn_svc::ci::provider_for(&loc, &config.ci) else {
                return Err(ControlError::Unimplemented(
                    "no CI provider is configured for this worktree",
                ));
            };
            perform_rerun(provider.as_ref(), &loc, &run_id, requested)?;
            Ok(CiRerunReply {
                run_id,
                scope_used: requested,
                note: None,
            })
        })
        .await
        .map_err(|error| {
            ControlError::Internal(anyhow::anyhow!("ci.rerun task join: {error}"))
        })??;
        self.views
            .poke(&thegn_core::view::TopicId::Panel(req.worktree));
        Ok(result)
    }

    pub(crate) async fn native_ci_cancel(&self, req: CiCancelReq) -> ControlResult<CiCancelReply> {
        if !run_id_is_safe(&req.run_id) {
            return Err(ControlError::InvalidArgument(
                "ci.cancel run_id must be a numeric provider run id".into(),
            ));
        }
        self.confine_worktree(&req.worktree).await?;
        let worktree = req.worktree.clone();
        let run_id = req.run_id.clone();
        let config = self.config.clone();
        let result = tokio::task::spawn_blocking(move || -> ControlResult<CiCancelReply> {
            let path = Path::new(&worktree);
            let loc = thegn_core::remote::GitLoc::for_worktree_op(path, "ci.cancel")
                .map_err(ControlError::FailedPrecondition)?;
            let Some(provider) = thegn_svc::ci::provider_for(&loc, &config.ci) else {
                return Err(ControlError::Unimplemented(
                    "no CI provider is configured for this worktree",
                ));
            };
            perform_cancel(provider.as_ref(), &loc, &run_id)?;
            Ok(CiCancelReply {
                run_id,
                canceled: true,
            })
        })
        .await
        .map_err(|error| {
            ControlError::Internal(anyhow::anyhow!("ci.cancel task join: {error}"))
        })??;
        self.views
            .poke(&thegn_core::view::TopicId::Panel(req.worktree));
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        perform_cancel, perform_rerun, perform_trigger, require_cancel, require_rerun,
        require_trigger, run_id_is_safe,
    };
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use thegn_core::ci::{CiCaps, CiError, CiLog, CiRun, CiState, CiWorkflow, RerunScope};
    use thegn_core::remote::GitLoc;
    use thegn_svc::ci::{CiProvider, CiRunDetail, CiRunList};
    use thegn_svc::control::{CiRerunScope, ControlError};

    struct FakeCi {
        caps: CiCaps,
        calls: AtomicUsize,
    }

    impl thegn_core::seam::Probe for FakeCi {
        fn probe(&self) -> thegn_core::seam::ProbeReport {
            thegn_core::seam::ProbeReport::new("ci", "fake", thegn_core::seam::Availability::Ready)
        }
    }

    impl CiProvider for FakeCi {
        fn system(&self) -> thegn_core::ci::CiSystem {
            thegn_core::ci::CiSystem::GithubActions
        }
        fn runs(&self, _: &GitLoc, _: Option<&str>, _: usize) -> Result<CiRunList, CiError> {
            Ok(CiRunList {
                runs: vec![],
                discarded_rows: 0,
            })
        }
        fn run_detail(&self, _: &GitLoc, _: &str) -> Result<CiRunDetail, CiError> {
            Ok(CiRunDetail {
                run: CiRun {
                    id: "7".into(),
                    state: CiState::Running,
                    ..CiRun::default()
                },
                discarded_jobs: 0,
                incomplete: None,
            })
        }
        fn logs(&self, _: &GitLoc, _: &str, _: &str) -> Result<CiLog, CiError> {
            Err(CiError::NotFound)
        }
        fn workflows(&self, _: &GitLoc) -> Result<Vec<CiWorkflow>, CiError> {
            Ok(vec![])
        }
        fn trigger(&self, _: &GitLoc, _: &str, _: &[(String, String)]) -> Result<(), CiError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn rerun(&self, _: &GitLoc, _: &str, _: RerunScope) -> Result<(), CiError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn cancel(&self, _: &GitLoc, _: &str) -> Result<(), CiError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn caps(&self) -> CiCaps {
            self.caps
        }
    }

    #[test]
    fn ids_are_bounded_numeric_provider_ids() {
        assert!(run_id_is_safe("123"));
        assert!(!run_id_is_safe(""));
        assert!(!run_id_is_safe("-1"));
        assert!(!run_id_is_safe("0"));
        assert!(!run_id_is_safe("01"));
        assert!(!run_id_is_safe("123abc"));
        assert!(!run_id_is_safe(&"1".repeat(21)));
    }

    #[test]
    fn caps_gate_each_operation_and_each_rerun_scope() {
        assert!(matches!(
            require_rerun(&CiCaps::default(), CiRerunScope::All),
            Err(ControlError::Unimplemented(_))
        ));
        let github = CiCaps {
            rerun: true,
            rerun_all: true,
            rerun_failed: true,
            cancel: true,
            ..CiCaps::default()
        };
        assert!(require_rerun(&github, CiRerunScope::All).is_ok());
        assert!(require_rerun(&github, CiRerunScope::Failed).is_ok());
        assert!(matches!(
            require_rerun(&github, CiRerunScope::FailedOrCanceled),
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(require_cancel(&github).is_ok());
        assert!(matches!(
            require_trigger(&CiCaps::default()),
            Err(ControlError::Unimplemented(_))
        ));
        assert!(
            require_trigger(&CiCaps {
                trigger: true,
                ..CiCaps::default()
            })
            .is_ok()
        );
        assert!(matches!(
            require_cancel(&CiCaps::default()),
            Err(ControlError::Unimplemented(_))
        ));

        let gitlab = CiCaps {
            rerun: true,
            rerun_failed_or_canceled: true,
            ..CiCaps::default()
        };
        for (requested, supported) in [
            (CiRerunScope::All, false),
            (CiRerunScope::Failed, false),
            (CiRerunScope::FailedOrCanceled, true),
        ] {
            assert_eq!(require_rerun(&gitlab, requested).is_ok(), supported);
        }
    }

    #[test]
    fn fake_provider_is_called_only_for_advertised_operations() {
        let loc = GitLoc::for_worktree_op(Path::new("/tmp/repo"), "test").unwrap();
        let provider = FakeCi {
            caps: CiCaps {
                rerun: true,
                rerun_all: true,
                cancel: true,
                ..CiCaps::default()
            },
            calls: AtomicUsize::new(0),
        };
        assert!(perform_rerun(&provider, &loc, "7", CiRerunScope::All).is_ok());
        assert!(perform_cancel(&provider, &loc, "7").is_ok());
        assert!(matches!(
            perform_trigger(&provider, &loc, "build.yml", &[]),
            Err(ControlError::Unimplemented(_))
        ));
        assert!(matches!(
            perform_rerun(&provider, &loc, "7", CiRerunScope::Failed),
            Err(ControlError::InvalidArgument(_))
        ));
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);

        let trigger_provider = FakeCi {
            caps: CiCaps {
                trigger: true,
                ..CiCaps::default()
            },
            calls: AtomicUsize::new(0),
        };
        assert!(perform_trigger(&trigger_provider, &loc, "build.yml", &[]).is_ok());
        assert!(matches!(
            perform_trigger(&trigger_provider, &loc, "../outside.yml", &[]),
            Err(ControlError::InvalidArgument(_))
        ));
        assert_eq!(trigger_provider.calls.load(Ordering::SeqCst), 1);

        let absent = FakeCi {
            caps: CiCaps::default(),
            calls: AtomicUsize::new(0),
        };
        assert!(matches!(
            perform_rerun(&absent, &loc, "7", CiRerunScope::All),
            Err(ControlError::Unimplemented(_))
        ));
        assert!(matches!(
            perform_cancel(&absent, &loc, "7"),
            Err(ControlError::Unimplemented(_))
        ));
        assert_eq!(absent.calls.load(Ordering::SeqCst), 0);
    }
}
