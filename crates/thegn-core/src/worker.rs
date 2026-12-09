//! Substrate-free cloud-worker request and lifecycle model.
//!
//! Provider I/O belongs in service adapters. This module defines the values
//! and transition policy shared by those adapters and callers.

use std::fmt;

/// Optional operations an agent-only worker provider implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WorkerCaps(u16);

impl WorkerCaps {
    pub const SPAWN: Self = Self(1 << 0);
    pub const STATUS: Self = Self(1 << 1);
    pub const CANCEL: Self = Self(1 << 2);
    pub const RESULTS: Self = Self(1 << 3);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// How a provider bills a worker request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BillingClass {
    /// Covered by an existing subscription or allocation.
    Included,
    /// Incurs usage-based charges.
    Metered,
}

/// Lifecycle state of a cloud worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkerState {
    Queued,
    Starting,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl WorkerState {
    /// The states this state may transition to. Terminal states have no exits.
    pub const fn legal_transitions(self) -> &'static [WorkerState] {
        use WorkerState::*;
        match self {
            Queued => &[Starting, Cancelled, Failed],
            Starting => &[Running, Cancelled, Failed],
            Running => &[Completed, Cancelled, Failed],
            Completed | Failed | Cancelled => &[],
        }
    }

    pub const fn can_transition_to(self, next: WorkerState) -> bool {
        let legal = self.legal_transitions();
        let mut i = 0;
        while i < legal.len() {
            if legal[i] as u8 == next as u8 {
                return true;
            }
            i += 1;
        }
        false
    }
}

/// A validated request to start an agent-only worker.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerSpec {
    pub env: String,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub budget_usd: Option<f64>,
    pub billing: BillingClass,
}

/// A value-only pointer to a worker-produced result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultArtifact {
    pub name: String,
    pub media_type: String,
    pub uri: String,
}

/// Provider-neutral worker lifecycle event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerEvent {
    StateChanged {
        state: WorkerState,
        message: Option<String>,
    },
    Output {
        text: String,
    },
    Artifact(ResultArtifact),
}

/// Stable worker error categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkerError {
    UnsupportedCapability,
    InvalidRequest,
    NotFound,
    NotAuthorized,
    BudgetExceeded,
    ProviderUnavailable,
    InvalidTransition,
    Failed,
}

impl WorkerError {
    /// Stable machine-readable code; do not change existing spellings.
    pub const fn code(self) -> &'static str {
        match self {
            Self::UnsupportedCapability => "unsupported_capability",
            Self::InvalidRequest => "invalid_request",
            Self::NotFound => "not_found",
            Self::NotAuthorized => "not_authorized",
            Self::BudgetExceeded => "budget_exceeded",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::InvalidTransition => "invalid_transition",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for WorkerError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_state_transition_table_is_terminal_and_ordered() {
        use WorkerState::*;
        assert_eq!(Queued.legal_transitions(), &[Starting, Cancelled, Failed]);
        assert_eq!(Starting.legal_transitions(), &[Running, Cancelled, Failed]);
        assert_eq!(Running.legal_transitions(), &[Completed, Cancelled, Failed]);
        assert!(Completed.legal_transitions().is_empty());
        assert!(Failed.legal_transitions().is_empty());
        assert!(Cancelled.legal_transitions().is_empty());
        assert!(Queued.can_transition_to(Starting));
        assert!(!Queued.can_transition_to(Running));
        assert!(!Completed.can_transition_to(Running));
    }

    #[test]
    fn worker_error_codes_are_stable_snake_case() {
        assert_eq!(
            WorkerError::UnsupportedCapability.code(),
            "unsupported_capability"
        );
        assert_eq!(WorkerError::BudgetExceeded.to_string(), "budget_exceeded");
    }
}
