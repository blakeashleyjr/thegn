//! Store seam for the issue-autopilot claim journal.

use crate::autopilot::{AutopilotIssueKey, AutopilotState, AutopilotSummary};
use anyhow::Result;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    Claimed(Box<AutopilotSummary>),
    AlreadyClaimed,
    AtCapacity,
    AttemptsExhausted,
}

pub trait AutopilotStore {
    /// Atomically claim an issue, keeping a PR-opened run in the repository's
    /// active-run budget for compatibility with callers that shepherd every PR.
    fn claim_autopilot(
        &self,
        key: &AutopilotIssueKey,
        repo_root: &str,
        max_concurrent: u32,
        max_attempts: u32,
        now: i64,
    ) -> Result<ClaimOutcome> {
        self.claim_autopilot_slots(key, repo_root, max_concurrent, max_attempts, true, now)
    }

    /// Atomically claim an issue, enforcing the unique issue identity and the
    /// repository's active-run and attempt budgets. `pr_opened_holds_slot`
    /// controls whether a PR-opened run remains in the active-run count.
    fn claim_autopilot_slots(
        &self,
        key: &AutopilotIssueKey,
        repo_root: &str,
        max_concurrent: u32,
        max_attempts: u32,
        pr_opened_holds_slot: bool,
        now: i64,
    ) -> Result<ClaimOutcome>;

    fn get_autopilot_run(&self, id: i64) -> Result<Option<AutopilotSummary>>;
    fn list_autopilot_runs(&self, repo_root: &str, limit: usize) -> Result<Vec<AutopilotSummary>>;
    /// Every non-terminal run for `provider` (case-insensitive) and `account`,
    /// across all repos and without a row cap: ownership checks must never
    /// miss an old live run behind newer history.
    fn list_active_autopilot_runs(
        &self,
        provider: &str,
        account: &str,
    ) -> Result<Vec<AutopilotSummary>>;
    /// Every non-terminal run of one repo (its `autopilot_repo_key`), for any
    /// provider and account and without a row cap: the ownership check of a
    /// caller that knows only the issue id.
    fn list_active_autopilot_runs_for_repo(&self, repo_root: &str)
    -> Result<Vec<AutopilotSummary>>;
    fn transition_autopilot(
        &self,
        id: i64,
        expected: AutopilotState,
        next: AutopilotState,
        reason: Option<&str>,
        pr_number: Option<u64>,
        now: i64,
    ) -> Result<bool>;
    fn attach_autopilot_dispatch(&self, id: i64, dispatch_id: i64, now: i64) -> Result<bool>;
    fn set_autopilot_worktree(
        &self,
        id: i64,
        worktree: &str,
        branch: &str,
        base_branch: &str,
        now: i64,
    ) -> Result<bool>;
    fn set_autopilot_pr(
        &self,
        id: i64,
        number: u64,
        head: &str,
        url: &str,
        now: i64,
    ) -> Result<bool>;
    fn find_autopilot_by_pr(
        &self,
        repo_root: &str,
        number: u64,
    ) -> Result<Option<AutopilotSummary>>;
}
