//! Scripted worker provider available to tests and debug builds.

use std::sync::Mutex;
use std::time::Duration;

use thegn_core::worker::WorkerState;

use super::{
    require_capability, BillingClass, ResultArtifact, WorkerCaps, WorkerEventRecord, WorkerFuture,
    WorkerId, WorkerInventory, WorkerInventoryItem, WorkerPreflight, WorkerProvider,
    WorkerProviderError, WorkerSnapshot, WorkerSpec, WorkerVerb,
};

/// Inputs that control a fake provider instance.
#[derive(Debug, Clone)]
pub struct FakeWorkerScript {
    pub caps: WorkerCaps,
    pub billing_class: BillingClass,
    pub events: Vec<WorkerEventRecord>,
    pub artifacts: Vec<ResultArtifact>,
    pub inventory: WorkerInventory,
    pub retry_after: Option<Duration>,
}

impl Default for FakeWorkerScript {
    fn default() -> Self {
        Self {
            caps: WorkerCaps::SPAWN
                .union(WorkerCaps::STATUS)
                .union(WorkerCaps::CANCEL)
                .union(WorkerCaps::RESULTS)
                .union(WorkerCaps::SEND_MESSAGE)
                .union(WorkerCaps::BUNDLE_INPUT)
                .union(WorkerCaps::BRANCH_OUTPUT)
                .union(WorkerCaps::PREFLIGHT)
                .union(WorkerCaps::EVENTS)
                .union(WorkerCaps::INTERRUPT)
                .union(WorkerCaps::APPROVE)
                .union(WorkerCaps::INVENTORY)
                .union(WorkerCaps::ARCHIVE),
            billing_class: BillingClass::Included,
            events: Vec::new(),
            artifacts: Vec::new(),
            inventory: WorkerInventory::Complete(Vec::new()),
            retry_after: None,
        }
    }
}

/// A stateful fake used to exercise worker-provider contracts without I/O.
pub struct FakeWorkerProvider {
    script: FakeWorkerScript,
    snapshots: Mutex<Vec<WorkerSnapshot>>,
    spawned: Mutex<bool>,
}

impl FakeWorkerProvider {
    pub fn new(script: FakeWorkerScript) -> Self {
        Self {
            script,
            snapshots: Mutex::new(Vec::new()),
            spawned: Mutex::new(false),
        }
    }

    fn ensure_supported(
        &self,
        cap: WorkerCaps,
        verb: WorkerVerb,
    ) -> Result<(), WorkerProviderError> {
        require_capability(self.script.caps, cap, verb)
    }

    fn ensure_worker(&self, id: &WorkerId) -> Result<(), WorkerProviderError> {
        let snapshots = self.snapshots.lock().unwrap_or_else(|error| error.into_inner());
        if snapshots.iter().any(|snapshot| snapshot.id == *id) {
            Ok(())
        } else {
            Err(super::WorkerError::NotFound.into())
        }
    }

    fn validate_spec(
        &self,
        spec: &WorkerSpec,
        verb: WorkerVerb,
    ) -> Result<(), WorkerProviderError> {
        if let Some(bundle) = &spec.bundle_ref {
            if bundle.is_empty() {
                return Err(super::WorkerError::InvalidRequest.into());
            }
            self.ensure_supported(WorkerCaps::BUNDLE_INPUT, verb)?;
        }
        if spec.output_branch.is_some() {
            self.ensure_supported(WorkerCaps::BRANCH_OUTPUT, verb)?;
        }
        Ok(())
    }
}

impl WorkerProvider for FakeWorkerProvider {
    fn caps(&self) -> WorkerCaps {
        self.script.caps
    }

    fn billing_class(&self) -> BillingClass {
        self.script.billing_class
    }

    fn preflight<'a>(&'a self, spec: &'a WorkerSpec) -> WorkerFuture<'a, WorkerPreflight> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::PREFLIGHT, WorkerVerb::Preflight)?;
            self.validate_spec(spec, WorkerVerb::Preflight)?;
            Ok(WorkerPreflight::default())
        })
    }

    fn spawn<'a>(&'a self, spec: &'a WorkerSpec) -> WorkerFuture<'a, WorkerId> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::SPAWN, WorkerVerb::Spawn)?;
            self.validate_spec(spec, WorkerVerb::Spawn)?;
            if let Some(delay) = self.script.retry_after {
                return Err(WorkerProviderError::RetryAfter(delay));
            }
            let mut spawned = self.spawned.lock().unwrap_or_else(|error| error.into_inner());
            if *spawned {
                return Err(super::WorkerError::InvalidRequest.into());
            }
            *spawned = true;
            let id = WorkerId("fake-worker-1".into());
            self.snapshots
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(WorkerSnapshot {
                    id: id.clone(),
                    state: WorkerState::Queued,
                    message: None,
                });
            Ok(id)
        })
    }

    fn status<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, WorkerSnapshot> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::STATUS, WorkerVerb::Status)?;
            let snapshots = self.snapshots.lock().unwrap_or_else(|error| error.into_inner());
            snapshots
                .iter()
                .find(|snapshot| snapshot.id == *id)
                .cloned()
                .ok_or_else(|| super::WorkerError::NotFound.into())
        })
    }

    fn events<'a>(
        &'a self,
        id: &'a WorkerId,
        since: u64,
    ) -> WorkerFuture<'a, Vec<WorkerEventRecord>> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::EVENTS, WorkerVerb::Events)?;
            self.ensure_worker(id)?;
            Ok(self
                .script
                .events
                .iter()
                .filter(|record| record.cursor > since)
                .cloned()
                .collect())
        })
    }

    fn send<'a>(&'a self, id: &'a WorkerId, _message: &'a str) -> WorkerFuture<'a, ()> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::SEND_MESSAGE, WorkerVerb::Send)?;
            self.ensure_worker(id)
        })
    }

    fn interrupt<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, ()> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::INTERRUPT, WorkerVerb::Interrupt)?;
            self.ensure_worker(id)
        })
    }

    fn approve<'a>(&'a self, id: &'a WorkerId, _request_id: &'a str) -> WorkerFuture<'a, ()> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::APPROVE, WorkerVerb::Approve)?;
            self.ensure_worker(id)
        })
    }

    fn cancel<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, ()> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::CANCEL, WorkerVerb::Cancel)?;
            let mut snapshots = self.snapshots.lock().unwrap_or_else(|error| error.into_inner());
            let snapshot = snapshots
                .iter_mut()
                .find(|snapshot| snapshot.id == *id)
                .ok_or_else(|| super::WorkerError::NotFound)?;
            snapshot.state = WorkerState::Cancelled;
            Ok(())
        })
    }

    fn collect<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, Vec<ResultArtifact>> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::RESULTS, WorkerVerb::Collect)?;
            self.ensure_worker(id)?;
            Ok(self.script.artifacts.clone())
        })
    }

    fn inventory(&self) -> WorkerFuture<'_, WorkerInventory> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::INVENTORY, WorkerVerb::Inventory)?;
            match &self.script.inventory {
                WorkerInventory::Complete(rows) => {
                    let mut rows = rows.clone();
                    let snapshots = self
                        .snapshots
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    rows.extend(
                        snapshots
                            .iter()
                            .cloned()
                            .map(|snapshot| WorkerInventoryItem { snapshot }),
                    );
                    Ok(WorkerInventory::Complete(rows))
                }
                partial => Ok(partial.clone()),
            }
        })
    }

    fn archive<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, ()> {
        Box::pin(async move {
            self.ensure_supported(WorkerCaps::ARCHIVE, WorkerVerb::Archive)?;
            self.ensure_worker(id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::worker::{WorkerEvent, WorkerState};

    fn spec(bundle_ref: Option<&str>) -> WorkerSpec {
        WorkerSpec {
            env: "test".into(),
            prompt: "do the task".into(),
            model: None,
            effort: None,
            budget_usd: None,
            bundle_ref: bundle_ref.map(str::to_owned),
            output_branch: None,
            billing: BillingClass::Included,
        }
    }

    #[tokio::test]
    async fn scripted_events_are_returned_after_the_requested_cursor() {
        let script = FakeWorkerScript {
            events: vec![
                WorkerEventRecord {
                    cursor: 1,
                    event_id: "event-1".into(),
                    event: WorkerEvent::Output { text: "first".into() },
                },
                WorkerEventRecord {
                    cursor: 2,
                    event_id: "event-2".into(),
                    event: WorkerEvent::Output { text: "second".into() },
                },
            ],
            ..FakeWorkerScript::default()
        };
        let provider = FakeWorkerProvider::new(script);
        let id = provider.spawn(&spec(None)).await.unwrap();
        let events = provider.events(&id, 1).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_id, "event-2");
    }

    #[tokio::test]
    async fn approval_event_exposes_id_accepted_by_approve() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            events: vec![WorkerEventRecord {
                cursor: 1,
                event_id: "approval-event".into(),
                event: WorkerEvent::ApprovalRequested {
                    request_id: "approval-7".into(),
                },
            }],
            ..FakeWorkerScript::default()
        });
        let id = provider.spawn(&spec(None)).await.unwrap();
        let events = provider.events(&id, 0).await.unwrap();
        let WorkerEvent::ApprovalRequested { request_id } = &events[0].event else {
            panic!("expected approval request event");
        };
        provider.approve(&id, request_id).await.unwrap();
    }

    #[tokio::test]
    async fn absent_capability_returns_a_typed_unsupported_verb() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            caps: WorkerCaps::SPAWN,
            ..FakeWorkerScript::default()
        });
        let error = provider.status(&WorkerId("unknown".into())).await.unwrap_err();
        assert_eq!(error, WorkerProviderError::UnsupportedVerb(WorkerVerb::Status));
        assert_eq!(error.code(), "unsupported_capability");
    }

    #[tokio::test]
    async fn bundle_input_requires_its_independent_capability() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            caps: WorkerCaps::PREFLIGHT,
            ..FakeWorkerScript::default()
        });
        let error = provider.preflight(&spec(Some("bundle-a"))).await.unwrap_err();
        assert_eq!(error, WorkerProviderError::UnsupportedVerb(WorkerVerb::Preflight));
    }

    #[tokio::test]
    async fn scripted_bundle_input_passes_preflight_and_spawn() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript::default());
        provider.preflight(&spec(Some("bundle-a"))).await.unwrap();
        let id = provider.spawn(&spec(Some("bundle-a"))).await.unwrap();
        assert_eq!(id.0, "fake-worker-1");
    }

    #[tokio::test]
    async fn collect_returns_scripted_bundle_metadata_with_results_capability() {
        let artifact = ResultArtifact {
            name: "result.tar".into(),
            media_type: "application/x-tar".into(),
            uri: "bundle://result-1".into(),
        };
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            caps: WorkerCaps::SPAWN.union(WorkerCaps::RESULTS),
            artifacts: vec![artifact.clone()],
            ..FakeWorkerScript::default()
        });
        let id = provider.spawn(&spec(None)).await.unwrap();
        assert_eq!(provider.collect(&id).await.unwrap(), vec![artifact]);
    }

    #[tokio::test]
    async fn direct_spawn_rejects_an_empty_bundle_reference() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript::default());
        let error = provider.spawn(&spec(Some(""))).await.unwrap_err();
        assert_eq!(
            error,
            WorkerProviderError::Worker(super::super::WorkerError::InvalidRequest)
        );
    }

    #[tokio::test]
    async fn missing_bundle_capability_takes_precedence_over_retry_after() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            caps: WorkerCaps::SPAWN,
            retry_after: Some(Duration::from_secs(17)),
            ..FakeWorkerScript::default()
        });
        let error = provider.spawn(&spec(Some("bundle-a"))).await.unwrap_err();
        assert_eq!(error, WorkerProviderError::UnsupportedVerb(WorkerVerb::Spawn));
    }

    #[tokio::test]
    async fn missing_branch_capability_takes_precedence_over_retry_after() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            caps: WorkerCaps::SPAWN,
            retry_after: Some(Duration::from_secs(17)),
            ..FakeWorkerScript::default()
        });
        let mut request = spec(None);
        request.output_branch = Some("result-branch".into());
        let error = provider.spawn(&request).await.unwrap_err();
        assert_eq!(error, WorkerProviderError::UnsupportedVerb(WorkerVerb::Spawn));
    }

    #[tokio::test]
    async fn partial_inventory_preserves_rows_and_reason() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            inventory: WorkerInventory::Partial {
                rows: vec![WorkerInventoryItem {
                    snapshot: WorkerSnapshot {
                        id: WorkerId("found".into()),
                        state: WorkerState::Running,
                        message: None,
                    },
                }],
                reason: "provider listing truncated".into(),
            },
            ..FakeWorkerScript::default()
        });
        let report = provider.inventory().await.unwrap();
        match report {
            WorkerInventory::Partial { rows, reason } => {
                assert_eq!(rows.len(), 1);
                assert_eq!(reason, "provider listing truncated");
            }
            WorkerInventory::Complete(_) => panic!("expected partial inventory"),
        }
    }

    #[tokio::test]
    async fn retry_after_is_preserved_as_a_typed_delay() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript {
            retry_after: Some(Duration::from_secs(17)),
            ..FakeWorkerScript::default()
        });
        let error = provider.spawn(&spec(None)).await.unwrap_err();
        assert_eq!(error, WorkerProviderError::RetryAfter(Duration::from_secs(17)));
    }

    #[tokio::test]
    async fn default_complete_inventory_includes_spawned_workers() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript::default());
        let id = provider.spawn(&spec(None)).await.unwrap();
        let WorkerInventory::Complete(rows) = provider.inventory().await.unwrap() else {
            panic!("expected complete inventory");
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].snapshot.id, id);
    }

    #[tokio::test]
    async fn cancel_updates_the_reported_worker_state() {
        let provider = FakeWorkerProvider::new(FakeWorkerScript::default());
        let id = provider.spawn(&spec(None)).await.unwrap();
        provider.cancel(&id).await.unwrap();
        assert_eq!(
            provider.status(&id).await.unwrap().state,
            WorkerState::Cancelled
        );
    }
}
