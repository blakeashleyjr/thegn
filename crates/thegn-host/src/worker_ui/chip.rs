//! The worker state chip: one short label per row, derived from the ledger
//! state plus the runtime facts the ledger state alone cannot express.

use thegn_core::worker::{WorkerError, WorkerState};

/// What a worker row says it is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WorkerChip {
    Running,
    Idle,
    WaitingApproval,
    PausedBudget,
    Retrying,
    ResultWaiting,
    Done,
    Failed,
    Unknown,
}

impl WorkerChip {
    /// The label shown on rows and in the pane header.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Idle => "idle",
            Self::WaitingApproval => "waiting for approval",
            Self::PausedBudget => "paused: budget",
            Self::Retrying => "retrying",
            Self::ResultWaiting => "result waiting",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    /// Whether the chip asks the operator to do something.
    pub(crate) const fn needs_operator(self) -> bool {
        matches!(
            self,
            Self::WaitingApproval | Self::PausedBudget | Self::ResultWaiting | Self::Failed
        )
    }
}

/// The inputs the chip is derived from.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct WorkerFacts {
    /// Ledger state; `None` when the row's state could not be read (or the
    /// worker is only a create intent whose outcome is unknown).
    pub state: Option<WorkerState>,
    /// An approval request is open (`CloudWorkerRow::waiting_approval`).
    pub waiting_approval: bool,
    /// The result was collected (`CloudWorkerRow::collected`).
    pub collected: bool,
    /// The provider can return results (`WorkerCaps::RESULTS`).
    pub has_results: bool,
    /// The worker stopped because it reached its budget.
    pub budget_paused: bool,
    /// The driver is backing off after a transient or rate-limited poll.
    pub retrying: bool,
    /// The worker finished its turn and is waiting for a message.
    pub awaiting_input: bool,
}

impl WorkerFacts {
    /// The chip for these facts. Terminal outcomes win over transient ones;
    /// a pending operator action wins over plain activity.
    pub(crate) fn chip(&self) -> WorkerChip {
        let Some(state) = self.state else {
            return WorkerChip::Unknown;
        };
        match state {
            WorkerState::PausedBudget => WorkerChip::PausedBudget,
            WorkerState::Failed if self.budget_paused => WorkerChip::PausedBudget,
            WorkerState::Failed => WorkerChip::Failed,
            WorkerState::Completed if self.has_results && !self.collected => {
                WorkerChip::ResultWaiting
            }
            WorkerState::Completed | WorkerState::Cancelled => WorkerChip::Done,
            WorkerState::Queued | WorkerState::Starting | WorkerState::Running => {
                if self.waiting_approval {
                    WorkerChip::WaitingApproval
                } else if self.budget_paused {
                    WorkerChip::PausedBudget
                } else if self.retrying {
                    WorkerChip::Retrying
                } else if state == WorkerState::Queued || self.awaiting_input {
                    WorkerChip::Idle
                } else {
                    WorkerChip::Running
                }
            }
        }
    }
}

/// Whether a ledger note records a budget stop. The runtime writes notes as
/// `<stable code>: <safe summary>`, so the stable `budget_exceeded` code is
/// the only thing matched.
pub(crate) fn note_is_budget_stop(note: Option<&str>) -> bool {
    note.is_some_and(|note| {
        note.split(':')
            .next()
            .is_some_and(|code| code.trim() == WorkerError::BudgetExceeded.code())
    })
}
