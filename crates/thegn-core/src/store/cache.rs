//! The **cache** seam: TTL'd read-through caches that feed the panel's instant
//! paint — PR status, CI runs, per-repo open-PRs-by-branch, issue-tracker
//! payloads, the unified "My Work" feed, and per-worktree diff/commit/test/LOC
//! snapshots.
//!
//! These are pure caches (best-effort; git / the live API is the source of
//! truth). [`crate::db::Db`] is the embedded-SQLite implementation
//! (`db_cache.rs`); a server backend would implement this against Postgres for
//! shared multi-user cache state. Each getter returns `(payload_json,
//! fetched_at_secs)` so the caller can apply its own TTL.

use crate::review::PrReviewSnapshot;
use anyhow::Result;

/// Persisted TTL caches. Object-safe (`&self` + concrete args), so
/// `&dyn CacheStore` works for backend-agnostic consumers.
pub trait CacheStore {
    /// PR-status cache for a worktree: `(json, fetched_at)`.
    fn get_pr_cache(&self, worktree: &str) -> Result<Option<(String, i64)>>;
    /// Every worktree's PR-status cache row: `(worktree, json, fetched_at)`.
    /// Feeds cross-worktree rollups (the attention model) in one read.
    fn list_pr_cache(&self) -> Result<Vec<(String, String, i64)>>;
    /// Replace the PR-status cache for a worktree.
    fn put_pr_cache(&self, worktree: &str, branch: &str, json: &str) -> Result<()>;
    /// Compare-and-swap write of a worktree's PR-status cache row.
    ///
    /// `expected` is the raw `(json, fetched_at)` the caller read via
    /// [`CacheStore::get_pr_cache`] before it fetched: `None` inserts when
    /// no row exists, or replaces a row `get_pr_cache` cannot read; `Some` replaces the row only while it still holds
    /// exactly that `(json, fetched_at)`. Returns `true` iff this call wrote.
    /// A `false` means another producer moved the row first, and that
    /// producer (not this caller) owns the transition's events.
    fn put_pr_cache_if(
        &self,
        worktree: &str,
        branch: &str,
        json: &str,
        expected: Option<(&str, i64)>,
    ) -> Result<bool>;

    /// CI run-history cache for a worktree: `(json, fetched_at)`.
    fn get_ci_cache(&self, worktree: &str) -> Result<Option<(String, i64)>>;
    /// CI run-history cache with its branch identity: `(json, branch, fetched_at)`.
    fn get_ci_cache_entry(&self, worktree: &str) -> Result<Option<(String, String, i64)>>;
    /// Replace the CI run-history cache for a worktree.
    fn put_ci_cache(&self, worktree: &str, branch: &str, json: &str) -> Result<()>;

    /// The highest-attempt bounded, redacted cached CI job log for compatibility readers.
    fn get_ci_log(
        &self,
        worktree: &str,
        run_id: &str,
        job_id: &str,
    ) -> Result<Option<crate::ci_log::CiLogEntry>>;
    /// Read a log for one exact provider run attempt (`None` denotes an unknown attempt).
    fn get_ci_log_for_attempt(
        &self,
        worktree: &str,
        run_id: &str,
        job_id: &str,
        attempt: Option<u64>,
    ) -> Result<Option<crate::ci_log::CiLogEntry>>;
    /// All cached CI logs for a worktree, newest fetched entries first.
    fn list_ci_logs(&self, worktree: &str) -> Result<Vec<crate::ci_log::CiLogEntry>>;
    /// Upsert one bounded, redacted CI log entry.
    fn put_ci_log(&self, entry: &crate::ci_log::CiLogEntry) -> Result<()>;
    /// Retain only logs belonging to the supplied newest terminal run ids.
    fn retain_ci_logs(&self, worktree: &str, run_ids: &[String]) -> Result<usize>;
    /// Persist a provider-verified failed job name independently of evictable logs.
    fn record_ci_run_failed_job(
        &self,
        worktree: &str,
        run_id: &str,
        job_id: &str,
        job_name: &str,
    ) -> Result<()>;
    /// Names of verified failed jobs previously observed for this run.
    fn list_ci_run_failed_jobs(&self, worktree: &str, run_id: &str) -> Result<Vec<String>>;
    /// Atomically claim an autofix candidate; false means another refresh won.
    fn claim_ci_autofix(&self, candidate: &crate::ci_log::CiLogCandidate) -> Result<bool>;

    /// Per-repo open-PRs-by-branch cache: `(json, fetched_at)`.
    fn get_pr_branch_cache(&self, repo_root: &str) -> Result<Option<(String, i64)>>;
    /// Replace the per-repo open-PRs-by-branch cache.
    fn put_pr_branch_cache(&self, repo_root: &str, json: &str) -> Result<()>;
    /// Open PR counts grouped by branch (`head_ref`), parsed from the per-repo
    /// cache. Empty when the cache is absent or unparseable.
    fn get_open_pr_counts_by_branch(
        &self,
        repo_root: &str,
    ) -> Result<std::collections::BTreeMap<String, usize>>;
    /// Each branch's open PR **number** when exactly one open PR exists for
    /// it (the sidebar `⬡N` chip; ambiguous branches are omitted).
    fn get_open_pr_numbers_by_branch(
        &self,
        repo_root: &str,
    ) -> Result<std::collections::BTreeMap<String, u64>>;

    /// Issue-tracker cache for `(repo, provider, account)`: `(json,
    /// fetched_at)`. `account` is the `[[issue_accounts]]` name (`""` for the
    /// legacy single-account path).
    fn get_issue_cache(
        &self,
        repo_root: &str,
        provider: &str,
        account: &str,
    ) -> Result<Option<(String, i64)>>;
    /// All cached provider payloads for a repo, as `(provider, json)` pairs
    /// (one per `(provider, account)`; the account is not surfaced since callers
    /// only concatenate for display).
    fn get_all_issue_cache(&self, repo_root: &str) -> Result<Vec<(String, String)>>;
    /// All cached provider payloads for a repo, retaining their provider and
    /// account keys for callers that apply account-specific visibility rules.
    fn get_all_issue_cache_with_accounts(
        &self,
        repo_root: &str,
    ) -> Result<Vec<(String, String, String)>>;
    /// Replace the issue-tracker cache for `(repo, provider, account)`.
    fn put_issue_cache(
        &self,
        repo_root: &str,
        provider: &str,
        account: &str,
        json: &str,
    ) -> Result<()>;

    /// The cached "My Work" payload for a `scope`: `(json, fetched_at)`.
    fn get_my_work_cache(&self, scope: &str) -> Result<Option<(String, i64)>>;
    /// Replace the cached "My Work" payload for a `scope`.
    fn put_my_work_cache(&self, scope: &str, json: &str) -> Result<()>;

    /// The device-flow access token stored for a Kaneo instance (`base_url`):
    /// `(token, fetched_at)`. `None` when no login exists for that instance.
    fn get_kaneo_token(&self, base_url: &str) -> Result<Option<(String, i64)>>;
    /// Store (or replace) the device-flow token for a Kaneo `base_url`.
    fn put_kaneo_token(&self, base_url: &str, token: &str) -> Result<()>;
    /// Forget the stored token for a Kaneo `base_url` (`thegn kaneo logout`).
    fn delete_kaneo_token(&self, base_url: &str) -> Result<()>;

    /// Per-worktree diff cache: `(files, fetched_at)`.
    fn get_diff_cache(&self, worktree: &str) -> Result<Option<(String, i64)>>;
    /// Replace the per-worktree diff cache.
    fn put_diff_cache(&self, worktree: &str, files: &str) -> Result<()>;

    /// Per-worktree commit cache: `(json, fetched_at)`.
    fn get_commit_cache(&self, worktree: &str) -> Result<Option<(String, i64)>>;
    /// Replace the per-worktree commit cache.
    fn put_commit_cache(&self, worktree: &str, json: &str) -> Result<()>;

    /// Per-worktree latest-test cache: `(json, fetched_at)`.
    fn get_test_cache(&self, worktree: &str) -> Result<Option<(String, i64)>>;
    /// Replace the per-worktree latest-test cache.
    fn put_test_cache(&self, worktree: &str, json: &str) -> Result<()>;

    /// Complete PR review snapshot for a worktree. A cache miss or malformed
    /// payload is returned as `None`; the forge remains the source of truth.
    fn get_pr_review_cache(&self, worktree: &str) -> Result<Option<PrReviewSnapshot>>;
    /// Atomically replace a complete PR review snapshot. Callers must not use
    /// this for a partial conversation/diff result.
    fn put_pr_review_cache(&self, snapshot: &PrReviewSnapshot) -> Result<()>;

    /// Per-worktree LOC cache: the tokei report JSON + fetch timestamp (for TTL
    /// refresh); `None` if absent or pre-`report_json`.
    fn get_loc_cache_entry(&self, worktree: &str) -> Result<Option<(String, i64)>>;
    /// Cache the LOC report: `total` (the chip number) + the report JSON.
    fn put_loc_cache(&self, worktree: &str, total: usize, report_json: &str) -> Result<()>;
    /// Every LOC cache key with its fetch timestamp. Feeds the background
    /// scanner's TTL/priority planning and its orphan sweep in one read.
    fn all_loc_cache_stamps(&self) -> Result<std::collections::HashMap<String, i64>>;
    /// Drop a worktree's cached LOC report (orphan GC, or a removed worktree).
    fn delete_loc_cache(&self, worktree: &str) -> Result<()>;
}
