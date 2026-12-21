//! Worker notifications. Each fires on the transition into its condition, not
//! while the condition holds, so a redraw or a reconnect never repeats one.
//!
//! Kinds reuse the existing agent notification kinds so routing rules, DND and
//! push sinks treat a cloud worker like any other agent.

use thegn_core::notification::NotificationKind;

use super::chip::WorkerChip;
use super::row::WorkerRowView;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WorkerNotice {
    ResultReady,
    BudgetPaused,
    ApprovalNeeded,
    Failed,
}

impl WorkerNotice {
    pub(crate) const fn kind(self) -> NotificationKind {
        match self {
            Self::ResultReady => NotificationKind::AgentDone,
            Self::BudgetPaused | Self::ApprovalNeeded => NotificationKind::AgentAttention,
            Self::Failed => NotificationKind::AgentFailed,
        }
    }

    const fn for_chip(chip: WorkerChip) -> Option<Self> {
        match chip {
            WorkerChip::ResultWaiting => Some(Self::ResultReady),
            WorkerChip::PausedBudget => Some(Self::BudgetPaused),
            WorkerChip::WaitingApproval => Some(Self::ApprovalNeeded),
            WorkerChip::Failed => Some(Self::Failed),
            _ => None,
        }
    }

    /// The notification text (no provider prose: ids and our own words only).
    pub(crate) fn message(self, row: &WorkerRowView) -> String {
        let who = row.who();
        match self {
            Self::ResultReady => format!("Worker {} ({who}) finished; result ready", row.id),
            Self::BudgetPaused => format!(
                "Worker {} ({who}) paused at its budget ({})",
                row.id,
                row.spend()
            ),
            Self::ApprovalNeeded => format!("Worker {} ({who}) needs an approval", row.id),
            Self::Failed => format!("Worker {} ({who}) failed", row.id),
        }
    }

    /// Notification source reference for one worker.
    pub(crate) fn source_ref(row: &WorkerRowView) -> String {
        format!("worker:{}", row.id)
    }
}

/// The notice for a chip change, if the new chip is a notifiable condition
/// that was not already showing.
pub(crate) fn transition(previous: Option<WorkerChip>, next: WorkerChip) -> Option<WorkerNotice> {
    if previous == Some(next) {
        return None;
    }
    WorkerNotice::for_chip(next)
}

/// Per-worker last-seen chips. `seed` records the chips present when the UI
/// (re)attaches without notifying, so a restart or reconnect does not replay
/// notices for conditions the operator was already told about.
#[derive(Debug, Default)]
pub(crate) struct NoticeTracker {
    last: std::collections::HashMap<String, WorkerChip>,
}

impl NoticeTracker {
    pub(crate) fn seed<'a>(&mut self, rows: impl IntoIterator<Item = &'a WorkerRowView>) {
        for row in rows {
            self.last.insert(row.id.clone(), row.chip);
        }
    }

    /// Record `row`'s chip and return the notice its change calls for.
    pub(crate) fn observe(&mut self, row: &WorkerRowView) -> Option<WorkerNotice> {
        let previous = self.last.insert(row.id.clone(), row.chip);
        transition(previous, row.chip)
    }

    /// Forget a worker that left the roster (archived).
    pub(crate) fn forget(&mut self, worker: &str) {
        self.last.remove(worker);
    }
}
