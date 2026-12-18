//! Substrate-free cloud-worker request and lifecycle model.
//!
//! Provider I/O belongs in service adapters. This module defines the values
//! and transition policy shared by those adapters and callers.

use std::fmt;
use std::future::Future;
use std::pin::Pin;

/// Optional operations an agent-only worker provider implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WorkerCaps(u16);

impl WorkerCaps {
    pub const SPAWN: Self = Self(1 << 0);
    pub const STATUS: Self = Self(1 << 1);
    pub const CANCEL: Self = Self(1 << 2);
    pub const RESULTS: Self = Self(1 << 3);
    pub const SEND_MESSAGE: Self = Self(1 << 4);
    pub const BUNDLE_INPUT: Self = Self(1 << 5);
    pub const BRANCH_OUTPUT: Self = Self(1 << 6);
    /// Replayable event log (`events(since)`).
    pub const EVENTS: Self = Self(1 << 7);
    pub const INTERRUPT: Self = Self(1 << 8);
    pub const APPROVE: Self = Self(1 << 9);
    /// Lists the provider's workers (`inventory`), for crash-window recovery.
    pub const INVENTORY: Self = Self(1 << 10);
    pub const ARCHIVE: Self = Self(1 << 11);
    /// Provider can enforce a worker network egress policy.
    pub const EGRESS_CONTROL: Self = Self(1 << 12);
    /// Provider can raise the spend limit on a live worker.
    pub const RAISE_BUDGET: Self = Self(1 << 13);
    /// Provider enforces a per-worker spend cap server-side (`set_budget`)
    /// and reports `budget_reached`. Without it thegn interrupts at the cap.
    pub const HARD_BUDGET: Self = Self(1 << 14);
    /// Ordered provider transcript is available.
    pub const TRANSCRIPT: Self = Self(1 << 15);
    /// Provider can run several attempts and pick one (best-of-N).
    pub const BEST_OF_N: Self = Self(1 << 16);
    /// Provider accepts a branch as task input.
    pub const BRANCH_INPUT: Self = Self(1 << 17);

    /// Capabilities explicitly assigned to Codex Cloud in THE-2887: it can
    /// start and inspect work, accept branch input, return a branch result, and
    /// run best-of-N, but cannot be cancelled or receive follow-up messages.
    pub const CODEX_CLOUD: Self = Self(
        Self::SPAWN.0
            | Self::STATUS.0
            | Self::RESULTS.0
            | Self::BRANCH_INPUT.0
            | Self::BRANCH_OUTPUT.0
            | Self::BEST_OF_N.0,
    );

    /// OpenAI Agents lifecycle contract from THE-2887: start, inspect, cancel,
    /// and retrieve work. Other capabilities are not advertised.
    pub const OPENAI_AGENTS: Self =
        Self(Self::SPAWN.0 | Self::STATUS.0 | Self::CANCEL.0 | Self::RESULTS.0);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// The worker provider's selected egress policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerEgressPolicy {
    /// Deny outbound network access.
    Deny,
    /// Permit unrestricted outbound network access.
    Unrestricted,
}

/// Resolve egress config for a provider. Omitted config means deny when the
/// provider advertises egress control; providers without it have no shared
/// enforceable policy decision.
pub const fn resolve_worker_egress(
    caps: WorkerCaps,
    configured: Option<WorkerEgressPolicy>,
) -> Option<WorkerEgressPolicy> {
    if !caps.contains(WorkerCaps::EGRESS_CONTROL) {
        return None;
    }
    match configured {
        Some(policy) => Some(policy),
        None => Some(WorkerEgressPolicy::Deny),
    }
}

/// Whether doctor should warn about an explicitly unrestricted worker.
pub const fn worker_egress_warning(policy: WorkerEgressPolicy) -> bool {
    matches!(policy, WorkerEgressPolicy::Unrestricted)
}

/// How a provider bills a worker request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BillingClass {
    /// Covered by an existing subscription or allocation.
    Included,
    /// Incurs usage-based charges.
    Metered,
}

impl BillingClass {
    /// Stable storage spelling; `parse` is its inverse.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Included => "included",
            Self::Metered => "metered",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "included" => Some(Self::Included),
            "metered" => Some(Self::Metered),
            _ => None,
        }
    }

    /// The stricter of two classes: metered if either is.
    #[must_use]
    pub const fn strictest(self, other: Self) -> Self {
        match (self, other) {
            (Self::Included, Self::Included) => Self::Included,
            _ => Self::Metered,
        }
    }
}

/// Lifecycle state of a cloud worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkerState {
    Queued,
    Starting,
    Running,
    /// Stopped at its spend cap (provider `budget_reached`, or thegn's own
    /// interrupt); `worker budget --raise` resumes it.
    PausedBudget,
    Completed,
    Failed,
    Cancelled,
}

impl WorkerState {
    /// Stable storage spelling; `parse` is its inverse.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::PausedBudget => "paused_budget",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "queued" => Self::Queued,
            "starting" => Self::Starting,
            "running" => Self::Running,
            "paused_budget" => Self::PausedBudget,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }

    pub const fn is_terminal(self) -> bool {
        self.legal_transitions().is_empty()
    }

    /// The states this state may transition to. Terminal states have no exits.
    pub const fn legal_transitions(self) -> &'static [WorkerState] {
        use WorkerState::*;
        match self {
            Queued => &[Starting, Cancelled, Failed],
            Starting => &[Running, Cancelled, Failed],
            Running => &[Completed, Cancelled, Failed, PausedBudget],
            PausedBudget => &[Running, Completed, Cancelled, Failed],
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
    /// Turn cap passed to the provider (`None` = provider default).
    pub max_turns: Option<u32>,
    /// Wall-clock limit; thegn cancels the worker once it is exceeded.
    pub timeout_secs: Option<u64>,
    pub bundle_ref: Option<String>,
    pub output_branch: Option<String>,
    pub billing: BillingClass,
}

/// Optional model, effort, and budget defaults for one scope.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorkerDefaults {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub budget_usd: Option<f64>,
}

/// Resolve worker request values in per-spawn, per-environment, global order.
pub fn resolve_worker_defaults(
    per_spawn: &WorkerDefaults,
    per_environment: &WorkerDefaults,
    global: &WorkerDefaults,
) -> WorkerDefaults {
    WorkerDefaults {
        model: per_spawn
            .model
            .clone()
            .or_else(|| per_environment.model.clone())
            .or_else(|| global.model.clone()),
        effort: per_spawn
            .effort
            .clone()
            .or_else(|| per_environment.effort.clone())
            .or_else(|| global.effort.clone()),
        budget_usd: per_spawn
            .budget_usd
            .or(per_environment.budget_usd)
            .or(global.budget_usd),
    }
}

/// Opaque provider worker identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkerId(pub String);

/// Current provider-neutral worker status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerSnapshot {
    pub id: WorkerId,
    pub state: WorkerState,
    pub message: Option<String>,
}

/// Boxed async operation used to keep provider I/O out of the core runtime.
pub type WorkerFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, WorkerError>> + Send + 'a>>;

/// Provider adapter contract. Capability checks happen before invoking an
/// operation; unsupported operations return `UnsupportedCapability`.
pub trait WorkerProvider: Send + Sync {
    fn capabilities(&self) -> WorkerCaps;
    fn spawn<'a>(&'a self, spec: &'a WorkerSpec) -> WorkerFuture<'a, WorkerId>;
    fn status<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, WorkerSnapshot>;
    fn cancel<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, ()>;
    fn results<'a>(&'a self, id: &'a WorkerId) -> WorkerFuture<'a, Vec<ResultArtifact>>;
    fn send_message<'a>(&'a self, id: &'a WorkerId, message: &'a str) -> WorkerFuture<'a, ()>;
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
    /// Every per-env or global worker slot is held.
    CapacityExhausted,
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
            Self::CapacityExhausted => "capacity_exhausted",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::InvalidTransition => "invalid_transition",
            Self::Failed => "failed",
        }
    }

    /// Safe summary for people. This deliberately does not reuse the stable
    /// machine code or include provider-supplied prose.
    pub const fn message(self) -> &'static str {
        match self {
            Self::UnsupportedCapability => "This worker provider does not support that operation.",
            Self::InvalidRequest => "The worker request is invalid.",
            Self::NotFound => "The requested worker was not found.",
            Self::NotAuthorized => "The worker operation is not authorized.",
            Self::BudgetExceeded => "The worker request exceeds its configured budget.",
            Self::CapacityExhausted => "Every worker slot is in use.",
            Self::ProviderUnavailable => "The worker provider is unavailable.",
            Self::InvalidTransition => "The worker cannot make that state transition.",
            Self::Failed => "The worker operation failed.",
        }
    }
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for WorkerError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_state_transition_table_is_terminal_and_ordered() {
        use WorkerState::*;
        let matrix = [
            (Queued, &[Starting, Cancelled, Failed][..]),
            (Starting, &[Running, Cancelled, Failed][..]),
            (Running, &[Completed, Cancelled, Failed, PausedBudget][..]),
            (PausedBudget, &[Running, Completed, Cancelled, Failed][..]),
            (Completed, &[][..]),
            (Failed, &[][..]),
            (Cancelled, &[][..]),
        ];
        for (state, allowed) in matrix {
            assert_eq!(state.legal_transitions(), allowed);
            for next in [
                Queued,
                Starting,
                Running,
                PausedBudget,
                Completed,
                Failed,
                Cancelled,
            ] {
                assert_eq!(state.can_transition_to(next), allowed.contains(&next));
            }
        }
    }

    #[test]
    fn worker_error_codes_are_stable_snake_case() {
        for (error, code) in [
            (WorkerError::UnsupportedCapability, "unsupported_capability"),
            (WorkerError::InvalidRequest, "invalid_request"),
            (WorkerError::NotFound, "not_found"),
            (WorkerError::NotAuthorized, "not_authorized"),
            (WorkerError::BudgetExceeded, "budget_exceeded"),
            (WorkerError::CapacityExhausted, "capacity_exhausted"),
            (WorkerError::ProviderUnavailable, "provider_unavailable"),
            (WorkerError::InvalidTransition, "invalid_transition"),
            (WorkerError::Failed, "failed"),
        ] {
            assert_eq!(error.code(), code);
            assert!(!error.message().is_empty());
            assert_ne!(error.to_string(), code);
        }
    }

    #[test]
    fn paused_budget_round_trips_and_is_resumable_not_terminal() {
        let state = WorkerState::PausedBudget;
        assert_eq!(WorkerState::parse(state.as_str()), Some(state));
        assert!(!state.is_terminal());
        assert!(WorkerState::Running.can_transition_to(state));
        assert!(state.can_transition_to(WorkerState::Running));
        for billing in [BillingClass::Included, BillingClass::Metered] {
            assert_eq!(BillingClass::parse(billing.as_str()), Some(billing));
        }
        assert_eq!(
            BillingClass::Included.strictest(BillingClass::Metered),
            BillingClass::Metered
        );
    }

    #[test]
    fn provider_capability_bits_are_independent() {
        let caps = WorkerCaps::SEND_MESSAGE.union(WorkerCaps::BUNDLE_INPUT);
        assert!(caps.contains(WorkerCaps::SEND_MESSAGE));
        assert!(caps.contains(WorkerCaps::BUNDLE_INPUT));
        assert!(!caps.contains(WorkerCaps::BRANCH_OUTPUT));
    }

    #[test]
    fn egress_control_defaults_to_deny_and_flags_explicit_unrestricted() {
        let caps = WorkerCaps::EGRESS_CONTROL;
        assert_eq!(
            resolve_worker_egress(caps, None),
            Some(WorkerEgressPolicy::Deny)
        );
        assert!(!worker_egress_warning(WorkerEgressPolicy::Deny));
        assert_eq!(
            resolve_worker_egress(caps, Some(WorkerEgressPolicy::Unrestricted)),
            Some(WorkerEgressPolicy::Unrestricted)
        );
        assert!(worker_egress_warning(WorkerEgressPolicy::Unrestricted));
        assert_eq!(resolve_worker_egress(WorkerCaps::default(), None), None);
    }

    #[test]
    fn cloud_worker_caps_are_provider_specific() {
        assert!(WorkerCaps::CODEX_CLOUD.contains(WorkerCaps::SPAWN));
        assert!(WorkerCaps::CODEX_CLOUD.contains(WorkerCaps::STATUS));
        assert!(WorkerCaps::CODEX_CLOUD.contains(WorkerCaps::RESULTS));
        assert!(WorkerCaps::CODEX_CLOUD.contains(WorkerCaps::BRANCH_INPUT));
        assert!(WorkerCaps::CODEX_CLOUD.contains(WorkerCaps::BRANCH_OUTPUT));
        assert!(WorkerCaps::CODEX_CLOUD.contains(WorkerCaps::BEST_OF_N));
        assert!(!WorkerCaps::CODEX_CLOUD.contains(WorkerCaps::CANCEL));
        assert!(!WorkerCaps::CODEX_CLOUD.contains(WorkerCaps::SEND_MESSAGE));
        assert!(!WorkerCaps::CODEX_CLOUD.contains(WorkerCaps::BUNDLE_INPUT));
        assert!(!WorkerCaps::CODEX_CLOUD.contains(WorkerCaps::INTERRUPT));
        assert!(!WorkerCaps::CODEX_CLOUD.contains(WorkerCaps::APPROVE));
        assert!(!WorkerCaps::CODEX_CLOUD.contains(WorkerCaps::TRANSCRIPT));

        assert!(WorkerCaps::OPENAI_AGENTS.contains(WorkerCaps::SPAWN));
        assert!(WorkerCaps::OPENAI_AGENTS.contains(WorkerCaps::STATUS));
        assert!(WorkerCaps::OPENAI_AGENTS.contains(WorkerCaps::CANCEL));
        assert!(WorkerCaps::OPENAI_AGENTS.contains(WorkerCaps::RESULTS));
        assert!(!WorkerCaps::OPENAI_AGENTS.contains(WorkerCaps::SEND_MESSAGE));
        assert!(!WorkerCaps::OPENAI_AGENTS.contains(WorkerCaps::BUNDLE_INPUT));
        assert!(!WorkerCaps::OPENAI_AGENTS.contains(WorkerCaps::BRANCH_OUTPUT));
        assert!(!WorkerCaps::OPENAI_AGENTS.contains(WorkerCaps::BRANCH_INPUT));
        assert!(!WorkerCaps::OPENAI_AGENTS.contains(WorkerCaps::INTERRUPT));
        assert!(!WorkerCaps::OPENAI_AGENTS.contains(WorkerCaps::APPROVE));
        assert!(!WorkerCaps::OPENAI_AGENTS.contains(WorkerCaps::TRANSCRIPT));
        assert!(!WorkerCaps::OPENAI_AGENTS.contains(WorkerCaps::BEST_OF_N));
    }

    #[test]
    fn worker_defaults_resolve_per_spawn_then_environment_then_global() {
        let resolved = resolve_worker_defaults(
            &WorkerDefaults {
                model: Some("spawn-model".into()),
                budget_usd: Some(0.0),
                ..Default::default()
            },
            &WorkerDefaults {
                model: Some("env-model".into()),
                effort: Some("high".into()),
                budget_usd: Some(5.0),
            },
            &WorkerDefaults {
                model: Some("global-model".into()),
                effort: Some("medium".into()),
                budget_usd: Some(20.0),
            },
        );
        assert_eq!(resolved.model.as_deref(), Some("spawn-model"));
        assert_eq!(resolved.effort.as_deref(), Some("high"));
        assert_eq!(resolved.budget_usd, Some(0.0));
    }
}
