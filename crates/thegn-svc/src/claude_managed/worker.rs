//! Worker lifecycle values shared by the Claude Managed Agents adapter.

use thegn_core::worker::WorkerState;

use super::events::StopReason;

/// Map a Managed Agents session status to the worker ledger state.
///
/// `None` means the API returned a status this version does not understand;
/// callers must surface that uncertainty instead of treating it as terminal.
pub fn worker_state(status: &str, stop_reason: Option<&StopReason>) -> Option<WorkerState> {
    match status {
        "running" | "rescheduling" => Some(WorkerState::Running),
        "terminated" => Some(WorkerState::Cancelled),
        "idle" => match stop_reason? {
            StopReason::EndTurn => Some(WorkerState::Completed),
            StopReason::RequiresAction { .. } => Some(WorkerState::Running),
            StopReason::BudgetReached => Some(WorkerState::PausedBudget),
            StopReason::RetriesExhausted | StopReason::Other(_) => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::worker_state;
    use crate::claude_managed::events::StopReason;
    use thegn_core::worker::WorkerState;

    #[test]
    fn maps_managed_session_statuses_to_worker_states() {
        assert_eq!(worker_state("running", None), Some(WorkerState::Running));
        assert_eq!(
            worker_state("rescheduling", None),
            Some(WorkerState::Running)
        );
        assert_eq!(
            worker_state("terminated", None),
            Some(WorkerState::Cancelled)
        );
    }

    #[test]
    fn idle_stop_reason_controls_terminal_and_paused_states() {
        assert_eq!(
            worker_state("idle", Some(&StopReason::EndTurn)),
            Some(WorkerState::Completed)
        );
        assert_eq!(
            worker_state(
                "idle",
                Some(&StopReason::RequiresAction { event_ids: vec![] })
            ),
            Some(WorkerState::Running)
        );
        assert_eq!(
            worker_state("idle", Some(&StopReason::BudgetReached)),
            Some(WorkerState::PausedBudget)
        );
    }

    #[test]
    fn unknown_or_incomplete_idle_lifecycle_is_unresolved() {
        assert_eq!(worker_state("idle", None), None);
        assert_eq!(
            worker_state("idle", Some(&StopReason::Other("new_reason".into()))),
            None
        );
        assert_eq!(
            worker_state("idle", Some(&StopReason::RetriesExhausted)),
            None
        );
    }

    #[test]
    fn unknown_managed_session_status_is_not_assumed_terminal() {
        assert_eq!(worker_state("provider_added_a_new_state", None), None);
    }
}
