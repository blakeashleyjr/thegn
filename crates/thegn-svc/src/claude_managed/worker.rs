//! Worker lifecycle values shared by the Claude Managed Agents adapter.

use thegn_core::worker::WorkerState;

/// Map a Managed Agents session status to the worker ledger state.
///
/// `None` means the API returned a status this version does not understand;
/// callers must surface that uncertainty instead of treating it as terminal.
pub fn worker_state(status: &str) -> Option<WorkerState> {
    Some(match status {
        "running" => WorkerState::Running,
        "idle" => WorkerState::Completed,
        "rescheduling" => WorkerState::Starting,
        "terminated" => WorkerState::Cancelled,
        "requires_action" => WorkerState::Running,
        "budget_reached" => WorkerState::PausedBudget,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::worker_state;
    use thegn_core::worker::WorkerState;

    #[test]
    fn maps_managed_session_statuses_to_worker_states() {
        assert_eq!(worker_state("running"), Some(WorkerState::Running));
        assert_eq!(worker_state("idle"), Some(WorkerState::Completed));
        assert_eq!(worker_state("rescheduling"), Some(WorkerState::Starting));
        assert_eq!(worker_state("terminated"), Some(WorkerState::Cancelled));
        assert_eq!(worker_state("requires_action"), Some(WorkerState::Running));
        assert_eq!(worker_state("budget_reached"), Some(WorkerState::PausedBudget));
    }

    #[test]
    fn unknown_managed_session_status_is_not_assumed_terminal() {
        assert_eq!(worker_state("provider_added_a_new_state"), None);
    }
}
