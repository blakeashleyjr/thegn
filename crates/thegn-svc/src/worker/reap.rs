//! Idle worker archiving (THE-2881): the decision table the host's worker
//! reaper tick and `thegn env reap --workers` share.
//!
//! A worker is archived only when every one of these holds: idle archiving is
//! enabled, the worker is terminal and not yet archived, no cancel is pending,
//! the provider knows it (it has a reference), it is bound to no registered
//! worktree, it holds no uncollected result, and its ledger row has not changed
//! for `idle_archive_after_secs`. Anything else is kept, with the reason.
//! [`WorkerRuntime::archive`] re-checks collection itself before the call.

use std::collections::HashSet;
use std::time::Duration;

const REAP_PROVIDER_TIMEOUT: Duration = Duration::from_secs(30);

use serde::Serialize;
use thegn_core::db_workers::CloudWorkerRow;
use thegn_core::worker::WorkerCaps;

use super::WorkerRuntime;
use super::status::holds_uncollected_result;

/// Why a worker is left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepReason {
    /// `idle_archive_after_secs = 0`.
    Disabled,
    AlreadyArchived,
    /// Not terminal yet.
    Active,
    CancelPending,
    /// No provider reference: there is no remote worker to archive.
    NoRemote,
    /// Its worktree is still registered.
    BoundToWorktree,
    /// A completed worker whose result was never collected.
    UncollectedResult,
    /// Changed more recently than `idle_archive_after_secs`.
    NotIdle,
    /// The provider has no archive capability.
    Unsupported,
}

impl KeepReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "idle archiving disabled",
            Self::AlreadyArchived => "already archived",
            Self::Active => "still active",
            Self::CancelPending => "cancel pending",
            Self::NoRemote => "no provider reference",
            Self::BoundToWorktree => "bound to a registered worktree",
            Self::UncollectedResult => "uncollected result",
            Self::NotIdle => "not idle long enough",
            Self::Unsupported => "provider cannot archive",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "action", content = "reason", rename_all = "snake_case")]
pub enum ReapDecision {
    Archive,
    Keep(KeepReason),
}

/// The policy one pass applies.
#[derive(Debug, Clone, Copy)]
pub struct ReapPolicy {
    pub idle_archive_after_secs: u64,
    pub now_ms: i64,
    pub can_archive: bool,
}

/// Decide one worker. `registered` holds every registered worktree path.
pub fn decide(
    row: &CloudWorkerRow,
    registered: &HashSet<String>,
    policy: ReapPolicy,
) -> ReapDecision {
    use KeepReason as K;
    let keep = ReapDecision::Keep;
    if row.archived {
        return keep(K::AlreadyArchived);
    }
    if policy.idle_archive_after_secs == 0 {
        return keep(K::Disabled);
    }
    if !row.state.is_terminal() {
        return keep(K::Active);
    }
    if row.cancel_pending {
        return keep(K::CancelPending);
    }
    if row.provider_ref.is_none() {
        return keep(K::NoRemote);
    }
    if !row.worktree.is_empty() && registered.contains(&row.worktree) {
        return keep(K::BoundToWorktree);
    }
    if holds_uncollected_result(row) {
        return keep(K::UncollectedResult);
    }
    let idle_ms =
        i64::try_from(policy.idle_archive_after_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
    if policy.now_ms.saturating_sub(row.updated_ms) < idle_ms {
        return keep(K::NotIdle);
    }
    if !policy.can_archive {
        return keep(K::Unsupported);
    }
    ReapDecision::Archive
}

/// One planned row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReapPlanRow {
    pub id: String,
    pub env: String,
    pub provider: String,
    pub state: &'static str,
    #[serde(flatten)]
    pub decision: ReapDecision,
}

/// Plan a pass over `rows`.
pub fn plan(
    rows: &[CloudWorkerRow],
    registered: &HashSet<String>,
    policy: ReapPolicy,
) -> Vec<ReapPlanRow> {
    rows.iter()
        .map(|row| ReapPlanRow {
            id: row.id.clone(),
            env: row.env.clone(),
            provider: row.provider.clone(),
            state: row.state.as_str(),
            decision: decide(row, registered, policy),
        })
        .collect()
}

/// What happened to one planned archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReapOutcome {
    pub id: String,
    pub archived: bool,
    /// Stable code and safe summary on failure.
    pub error: Option<String>,
}

impl WorkerRuntime {
    /// This runtime's in-scope rows and their plan.
    pub async fn reap_plan(
        &self,
        registered: &HashSet<String>,
        idle_archive_after_secs: u64,
        now_ms: i64,
    ) -> anyhow::Result<Vec<ReapPlanRow>> {
        let rows: Vec<CloudWorkerRow> = self
            .ledger
            .list(Some(self.provider.provider()))
            .await?
            .into_iter()
            .filter(|row| self.in_scope(row))
            .collect();
        Ok(plan(
            &rows,
            registered,
            ReapPolicy {
                idle_archive_after_secs,
                now_ms,
                can_archive: self.provider.caps().contains(WorkerCaps::ARCHIVE),
            },
        ))
    }

    /// Archive every `Archive` row of `plan`. Each one is re-read and
    /// re-decided first, so a worker that changed since planning is skipped.
    pub async fn reap_apply(
        &self,
        plan: &[ReapPlanRow],
        registered: &HashSet<String>,
        idle_archive_after_secs: u64,
        now_ms: i64,
    ) -> Vec<ReapOutcome> {
        let policy = ReapPolicy {
            idle_archive_after_secs,
            now_ms,
            can_archive: self.provider.caps().contains(WorkerCaps::ARCHIVE),
        };
        let mut out = Vec::new();
        for row in plan
            .iter()
            .filter(|row| row.decision == ReapDecision::Archive)
        {
            let fresh = match self.ledger.get(&row.id).await {
                Ok(Some(fresh)) => fresh,
                Ok(None) => continue,
                Err(_) => {
                    out.push(ReapOutcome {
                        id: row.id.clone(),
                        archived: false,
                        error: Some("worker ledger unreadable".into()),
                    });
                    continue;
                }
            };
            if !self.in_scope(&fresh) || decide(&fresh, registered, policy) != ReapDecision::Archive
            {
                continue;
            }
            let (archived, error) =
                match tokio::time::timeout(REAP_PROVIDER_TIMEOUT, self.archive(&row.id)).await {
                    Ok(result) => {
                        let archived = result.is_ok();
                        let error = result.err().map(|error| {
                            format!("{}: {}", error.stable_code(), error.safe_summary())
                        });
                        (archived, error)
                    }
                    Err(_) => (false, Some("timeout: provider call timed out".into())),
                };
            out.push(ReapOutcome {
                id: row.id.clone(),
                archived,
                error,
            });
        }
        out
    }
}
