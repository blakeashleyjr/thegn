//! Async service contract for agent-only worker providers.
//!
//! Provider calls run outside the host event loop. The shared values and
//! capability bits live in `thegn_core::worker`; this module adds the provider
//! operations that require an async service boundary.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

#[cfg(any(test, debug_assertions))]
use thegn_core::channel::{Channel, Feature};

pub use thegn_core::worker::{
    BillingClass, ResultArtifact, WorkerCaps, WorkerError, WorkerEvent, WorkerId, WorkerSnapshot,
    WorkerSpec,
};

#[cfg(any(test, debug_assertions))]
pub mod fake;

/// Registration metadata for the scripted worker provider.
#[cfg(any(test, debug_assertions))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FakeWorkerRegistration {
    pub kind: &'static str,
}

/// Return the fake provider registration when the resolved channel admits it.
/// Explicit injection is reserved for tests that need the provider on stable.
#[cfg(any(test, debug_assertions))]
pub fn fake_worker_registration(
    channel: Channel,
    explicitly_injected_for_test: bool,
) -> Option<FakeWorkerRegistration> {
    let test_injection = cfg!(test) && explicitly_injected_for_test;
    if test_injection || Feature::CloudWorkers.allowed_in(channel) {
        Some(FakeWorkerRegistration {
            kind: "fake-worker",
        })
    } else {
        None
    }
}

/// A boxed future used by the object-safe provider contract.
pub type WorkerFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, WorkerProviderError>> + Send + 'a>>;

/// The provider operation named by a typed unsupported-verb response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkerVerb {
    Preflight,
    Spawn,
    Status,
    Events,
    Send,
    Interrupt,
    Approve,
    Cancel,
    Collect,
    Inventory,
    Archive,
}

impl WorkerVerb {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preflight => "preflight",
            Self::Spawn => "spawn",
            Self::Status => "status",
            Self::Events => "events",
            Self::Send => "send",
            Self::Interrupt => "interrupt",
            Self::Approve => "approve",
            Self::Cancel => "cancel",
            Self::Collect => "collect",
            Self::Inventory => "inventory",
            Self::Archive => "archive",
        }
    }
}

/// A service-level provider failure, including typed unsupported operations
/// and retry hints supplied by a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerProviderError {
    Worker(WorkerError),
    UnsupportedVerb(WorkerVerb),
    RetryAfter(Duration),
}

impl std::fmt::Display for WorkerProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Worker(error) => std::fmt::Display::fmt(error, f),
            Self::UnsupportedVerb(verb) => {
                write!(f, "worker verb '{}' is unsupported", verb.as_str())
            }
            Self::RetryAfter(delay) => write!(f, "worker provider asked to retry after {delay:?}"),
        }
    }
}

impl std::error::Error for WorkerProviderError {}

impl WorkerProviderError {
    /// Stable machine-readable category for provider diagnostics.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Worker(error) => error.code(),
            Self::UnsupportedVerb(_) => "unsupported_capability",
            Self::RetryAfter(_) => "retry_after",
        }
    }
}

impl From<WorkerError> for WorkerProviderError {
    fn from(value: WorkerError) -> Self {
        Self::Worker(value)
    }
}

/// Result of validating a request before provider creation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkerPreflight {
    pub warnings: Vec<String>,
}

/// One cursor-addressable event in a provider's worker history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerEventRecord {
    pub cursor: u64,
    pub event_id: String,
    pub event: WorkerEvent,
}

/// Provider-owned worker discovered during reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerInventoryItem {
    pub snapshot: WorkerSnapshot,
}

/// Inventory may be incomplete while preserving all rows that were found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerInventory {
    Complete(Vec<WorkerInventoryItem>),
    Partial {
        rows: Vec<WorkerInventoryItem>,
        reason: String,
    },
}

/// Async operations supported by an agent-only worker provider.
pub trait WorkerProvider: Send + Sync {
    fn caps(&self) -> WorkerCaps;
    fn billing_class(&self) -> BillingClass;
    fn preflight<'a>(&'a self, spec: &'a WorkerSpec) -> WorkerFuture<'a, WorkerPreflight>;
    fn spawn<'a>(&'a self, spec: &'a WorkerSpec) -> WorkerFuture<'a, WorkerId>;
    fn status<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, WorkerSnapshot>;
    fn events<'a>(
        &'a self,
        id: &'a WorkerId,
        since: u64,
    ) -> WorkerFuture<'a, Vec<WorkerEventRecord>>;
    fn send<'a>(&'a self, id: &'a WorkerId, message: &'a str) -> WorkerFuture<'a, ()>;
    fn interrupt<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, ()>;
    fn approve<'a>(&'a self, id: &'a WorkerId, request_id: &'a str) -> WorkerFuture<'a, ()>;
    fn cancel<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, ()>;
    fn collect<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, Vec<ResultArtifact>>;
    fn inventory(&self) -> WorkerFuture<'_, WorkerInventory>;
    fn archive<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, ()>;
}

/// Return a typed refusal when a capability bit is absent.
pub fn require_capability(
    caps: WorkerCaps,
    cap: WorkerCaps,
    verb: WorkerVerb,
) -> Result<(), WorkerProviderError> {
    if caps.contains(cap) {
        Ok(())
    } else {
        Err(WorkerProviderError::UnsupportedVerb(verb))
    }
}

#[cfg(test)]
mod tests {
    use super::{fake_worker_registration, Channel};

    #[test]
    fn fake_worker_is_registered_on_dev_channel() {
        assert_eq!(
            fake_worker_registration(Channel::Dev, false),
            Some(super::FakeWorkerRegistration {
                kind: "fake-worker"
            })
        );
    }

    #[test]
    fn fake_worker_is_refused_on_stable_without_test_injection() {
        assert_eq!(fake_worker_registration(Channel::Stable, false), None);
    }

    #[test]
    fn explicit_test_injection_admits_fake_worker_on_stable() {
        assert!(fake_worker_registration(Channel::Stable, true).is_some());
    }
}
