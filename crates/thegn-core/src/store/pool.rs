//! The **warm-pool** seam (schema v26): pre-provisioned spare sandboxes
//! (`pool_spares`), per-`(repo, env)` provider base snapshots
//! (`env_base_snapshots`), and the runtime pool-target override (`pool_targets`).
//!
//! Backs the spare-pool lifecycle (create → checkpoint → claim → recycle). A
//! server backend managing a shared pool across users would implement this
//! against Postgres; the local shell implements it over the embedded SQLite `Db`
//! (`db_pool.rs`). `PoolSpare` is defined in [`crate::db`].

use anyhow::Result;

use crate::db::PoolSpare;

/// Persisted warm-pool state. Object-safe (`&self` + concrete args), so
/// `&dyn PoolStore` works for backend-agnostic consumers.
pub trait PoolStore {
    /// Record a per-`(repo, env)` provider base snapshot + the `flake.lock` hash
    /// it was built against. Replaces any prior base for the pair.
    fn set_base_snapshot(
        &self,
        repo_path: &str,
        env_name: &str,
        snapshot_id: &str,
        lock_hash: &str,
    ) -> Result<()>;

    /// The recorded base snapshot for `(repo, env)` as `(snapshot_id, lock_hash)`.
    fn base_snapshot(&self, repo_path: &str, env_name: &str) -> Result<Option<(String, String)>>;

    /// Insert a freshly-minted spare (state `"provisioning"`) for `(repo, env)`.
    /// Refuses an existing sandbox name so ownership rows are never replaced.
    fn insert_pool_spare(&self, name: &str, repo: &str, env: &str) -> Result<()>;

    /// Insert a generation-authoritative ownership row at version zero. The
    /// scope is the canonical provider owner identity, not a display label.
    fn insert_owned_pool_spare(
        &self,
        name: &str,
        repo: &str,
        env: &str,
        provider_scope: &str,
        attempt_id: &str,
        resource_generation: i64,
    ) -> Result<()>;

    /// Mark an owned provisioning row ready only when its identity and version match.
    fn set_owned_pool_spare_ready(
        &self,
        name: &str,
        attempt_id: &str,
        resource_generation: i64,
        expected_version: i64,
        checkpoint_id: Option<&str>,
        lock_hash: &str,
    ) -> Result<i64>;

    /// Apply one exact state transition to an owned row and return its new version.
    fn transition_owned_pool_spare(
        &self,
        name: &str,
        attempt_id: &str,
        resource_generation: i64,
        expected_version: i64,
        expected_state: &str,
        next_state: &str,
    ) -> Result<i64>;

    /// Remove an owned row only after matching its attempt, resource generation,
    /// and version.
    fn delete_owned_pool_spare(
        &self,
        name: &str,
        attempt_id: &str,
        resource_generation: i64,
        expected_version: i64,
    ) -> Result<()>;

    /// Mark a `provisioning` spare `ready` with its checkpoint id + the
    /// `flake.lock` hash it was built against (for staleness checks). Refuses
    /// rows in any other state or when no ledger row exists.
    fn set_pool_spare_ready(
        &self,
        name: &str,
        checkpoint_id: Option<&str>,
        lock_hash: &str,
    ) -> Result<()>;

    /// Publish a recycled spare only if its ledger row still matches the
    /// generation observed before restore.
    fn recycle_pool_spare(
        &self,
        expected: &PoolSpare,
        checkpoint_id: &str,
        lock_hash: &str,
    ) -> Result<()>;

    /// Drop a spare row after destruction or claim finalization.
    fn delete_pool_spare(&self, name: &str) -> Result<()>;

    /// Finalize a verified provider deletion only while `expected` still
    /// identifies the ledger row. Row deletion and tenancy release commit
    /// together; an absent row is an idempotent success, a replaced row fails.
    fn finalize_destroyed_pool_spare(&self, expected: &PoolSpare) -> Result<()>;

    /// All spares for `(repo, env)`, any state, newest first.
    fn pool_spares_for(&self, repo: &str, env: &str) -> Result<Vec<PoolSpare>>;

    /// Atomically claim a `ready` spare for `(repo, env)` and bind it to
    /// `worktree`. The claim refuses unless exactly one ready ledger row is
    /// updated. Returns the claimed `(sandbox_name, checkpoint_id)` or `None`.
    fn claim_pool_spare(
        &self,
        repo: &str,
        env: &str,
        worktree: &str,
    ) -> Result<Option<(String, Option<String>)>>;

    /// Move the named ready spare for `(repo, env)` to `claiming` without
    /// binding it to a worktree. Callers hold its per-spare lease first.
    /// Returns the selected `(sandbox_name, checkpoint_id)`, or `None` when
    /// the exact row is no longer ready.
    fn begin_pool_spare_claim(
        &self,
        repo: &str,
        env: &str,
        name: &str,
    ) -> Result<Option<(String, Option<String>)>>;

    /// Publish a previously begun claim by moving exactly one `claiming` row
    /// to `claimed` and binding its sandbox to `worktree` in one transaction.
    fn publish_pool_spare_claim(&self, name: &str, worktree: &str) -> Result<()>;

    /// Quarantine exactly one spare currently in `expected_state` so it is
    /// neither claimable nor counted by pool reconciliation.
    fn quarantine_pool_spare(&self, name: &str, expected_state: &str, reason: &str) -> Result<()>;

    /// The pool-spare row for one sandbox name (any state), or `None`.
    fn pool_spare_by_name(&self, name: &str) -> Result<Option<PoolSpare>>;

    /// The provider sandbox name a worktree is bound to (a claimed pool spare),
    /// or `None` to use the derived `effective_provider_id`.
    fn worktree_provider_sandbox(&self, worktree: &str) -> Result<Option<String>>;

    /// Spares that need an operator: every `quarantined` row and every `claimed` row no worktree row binds
    /// (`worktrees.provider_sandbox_id`), oldest `updated_at` first (ties by name). An undecodable row is an error.
    fn unattended_pool_spares(&self) -> Result<Vec<PoolSpare>>;

    /// The runtime pool-target override for `(repo, env)`, or `None` to fall back
    /// to the configured `[lifecycle.pool] size`; a read error is returned as
    /// `Err` and must not fall back to the configured size.
    fn pool_target(&self, repo: &str, env: &str) -> Result<Option<i64>>;

    /// Set the runtime pool-target override for `(repo, env)`.
    fn set_pool_target(&self, repo: &str, env: &str, target: i64) -> Result<()>;
}
