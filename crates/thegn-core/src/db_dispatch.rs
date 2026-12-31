//! Dispatch-report + per-row progress queue — sibling `impl Db` block so the
//! pinned `db.rs` only carries the schema DDL, not these bodies. The DB is a
//! cache; git / the live source is truth.

use crate::db::Db;
use crate::issue::{AgentDispatchStatus, DispatchNote, DispatchRunPublishOutcome};
use crate::store::NotificationStore;
use crate::util;
use anyhow::Result;
use rusqlite::OptionalExtension as _;

/// Release a `BEGIN IMMEDIATE` transaction opened on `conn`, committing when
/// `commit` is true and rolling back otherwise.
///
/// A failed `COMMIT` (for example `SQLITE_BUSY`) leaves SQLite inside the
/// transaction, so every later `BEGIN IMMEDIATE` on the same connection would
/// fail with "cannot start a transaction within a transaction". The commit
/// error is therefore followed by a best-effort `ROLLBACK` before it is
/// returned. On the rollback path the body's own error wins over a rollback
/// failure, so the root cause is never masked.
fn end_immediate<T>(conn: &rusqlite::Connection, result: Result<T>, commit: bool) -> Result<T> {
    if commit {
        if let Err(commit_error) = conn.execute_batch("COMMIT") {
            if let Err(rollback_error) = conn.execute_batch("ROLLBACK") {
                tracing::debug!(
                    %rollback_error,
                    "best-effort ROLLBACK after failed COMMIT also failed"
                );
            }
            return Err(commit_error.into());
        }
        return result;
    }
    let rollback = conn.execute_batch("ROLLBACK");
    match (result, rollback) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error.into()),
        (ok, Ok(())) => ok,
    }
}

/// A lane that reached a terminal status has nobody left to answer it: mark
/// read its pipeline escalations (`escalation:{id}@…`) and the agent-hook
/// attention rows its worker raised in the lane worktree (THE-2732). Runs in
/// the caller's transaction, on the status write itself, so no poller exists.
fn resolve_lane_attention(
    conn: &rusqlite::Connection,
    id: i64,
    status: AgentDispatchStatus,
) -> rusqlite::Result<usize> {
    if !status.is_terminal() {
        return Ok(0);
    }
    conn.execute(
        "UPDATE notifications SET read=1 WHERE read=0 AND kind='agent_attention' AND (\
           substr(issue_id, 1, length(?2)) = ?2 \
           OR (issue_id LIKE 'agent-hook:%' AND worktree_path <> '' AND worktree_path = \
               (SELECT worktree_path FROM agent_dispatches WHERE id=?1)))",
        rusqlite::params![id, format!("escalation:{id}@")],
    )
}

/// A plain dispatch admitted by `put_plain_dispatch_if_issue_inactive`, and the
/// rows it abandoned in the same transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainAdmission {
    pub id: i64,
    pub superseded: Vec<i64>,
}

pub const MIN_LEASE_TTL_SECS: i64 = 5;
pub const MAX_LEASE_TTL_SECS: i64 = 86_400;
/// Maximum persisted lease rows, including expired rows awaiting bounded cleanup.
pub const MAX_PIPELINE_LEASE_ROWS: i64 = 10_000;
pub const FORCE_REASON_MAX_CHARS: usize = 512;
pub const OVERRIDE_FORCE_DONE: &str = "force_done";

/// Immutable stage-open intent persisted before the daemon is asked to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageLaunchIntent {
    /// Roster row being launched.
    pub dispatch_id: i64,
    /// Client-generated idempotency key.
    pub launch_id: String,
    /// Exact roster run generation at claim time.
    pub run_gen: i64,
    /// Canonical local worktree path recorded on the row.
    pub worktree_path: String,
    /// Configured pipeline stage recorded on the row.
    pub stage: String,
    /// Effective stage configuration fingerprint.
    pub config_digest: String,
    /// Agent identity that issued the stage launch.
    pub issuer: String,
}

fn store_dispatch_lead_proof(
    conn: &rusqlite::Connection,
    id: i64,
    proof: LeadProof<'_>,
) -> Result<()> {
    let (name, owner, generation) = match proof {
        LeadProof::Fenced {
            name,
            owner,
            generation,
        } => (Some(name), Some(owner), Some(generation)),
        LeadProof::Lease { name, owner } => (Some(name), Some(owner), None),
        LeadProof::Unbound | LeadProof::Admin { .. } => (None, None, None),
    };
    conn.execute(
        "UPDATE agent_dispatches SET lead_lease=?1, lead_lease_owner=?2, \
         lead_lease_generation=?3 WHERE id=?4",
        rusqlite::params![name, owner, generation, id],
    )?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeadProof<'a> {
    Unbound,
    Lease {
        name: &'a str,
        owner: &'a str,
    },
    /// A lease proof presenting the generation returned by acquire; stale generations are refused after reacquisition.
    Fenced {
        name: &'a str,
        owner: &'a str,
        generation: i64,
    },
    Admin {
        why: &'a str,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeadLeaseConflict {
    NotHeld {
        lease: String,
        holder: Option<String>,
    },
    Required {
        lease: String,
    },
    Mismatch {
        bound: String,
        presented: String,
    },
    StaleGeneration {
        lease: String,
        presented: i64,
        current: i64,
    },
}

impl std::fmt::Display for LeadLeaseConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotHeld { lease, holder } => write!(
                f,
                "Lead lease {lease:?} is not held by the presented owner{}; acquire it with `thegn dispatch lease acquire --name <issue-id> --owner <you>`, then pass the returned canonical name with `--lease/--owner/--lease-gen`, or use `--admin --why '<reason>'`",
                holder
                    .as_ref()
                    .map_or_else(String::new, |owner| format!(" (current holder: {owner})"))
            ),
            Self::Required { lease } => write!(
                f,
                "Lead lease {lease:?} is required; acquire it with `thegn dispatch lease acquire --name <issue-id> --owner <you>`, then pass the returned canonical name with `--lease/--owner/--lease-gen`, or use `--admin --why '<reason>'`"
            ),
            Self::Mismatch { bound, presented } => write!(
                f,
                "dispatch row is bound to Lead lease {bound:?}, not {presented:?}; acquire it with `thegn dispatch lease acquire --name <issue-id> --owner <you>`, then pass the returned canonical name with `--lease/--owner/--lease-gen`, or use `--admin --why '<reason>'`"
            ),
            Self::StaleGeneration {
                lease,
                presented,
                current,
            } => write!(
                f,
                "Lead lease {lease:?} generation {presented} is stale (current generation {current}); the lease was re-acquired since this Lead took it. Re-read the roster and reacquire the lease before deciding again"
            ),
        }
    }
}
impl std::error::Error for LeadLeaseConflict {}

fn lead_check(
    conn: &rusqlite::Connection,
    bound: &[String],
    proof: LeadProof<'_>,
    now: i64,
) -> Result<Option<String>> {
    match proof {
        LeadProof::Lease { name, owner } | LeadProof::Fenced { name, owner, .. } => {
            validate_lease_text("name", name)?;
            validate_lease_text("owner", owner)?;
            let presented_generation = match proof {
                LeadProof::Fenced { generation, .. } => {
                    if generation <= 0 {
                        return Err(anyhow::Error::new(LeaseInputError {
                            field: "generation",
                            reason: "must be positive",
                        }));
                    }
                    Some(generation)
                }
                _ => None,
            };
            if let Some(other) = bound.iter().find(|lease| lease.as_str() != name) {
                return Err(anyhow::Error::new(LeadLeaseConflict::Mismatch {
                    bound: other.clone(),
                    presented: name.to_string(),
                }));
            }
            let row: Option<(String, i64, i64)> = conn
                .query_row(
                    "SELECT owner, expires_at_ms, generation FROM pipeline_leases WHERE name=?1",
                    [name],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let current_generation = row.as_ref().map(|(_, _, generation)| *generation);
            if !matches!(row.as_ref(), Some((held, expires, _)) if held.as_str() == owner && *expires > now)
            {
                let holder = row
                    .as_ref()
                    .filter(|(_, expires, _)| *expires > now)
                    .map(|(held, _, _)| held.clone());
                return Err(anyhow::Error::new(LeadLeaseConflict::NotHeld {
                    lease: name.to_string(),
                    holder,
                }));
            }
            if let (Some(presented), Some(current)) = (presented_generation, current_generation)
                && presented != current
            {
                return Err(anyhow::Error::new(LeadLeaseConflict::StaleGeneration {
                    lease: name.to_string(),
                    presented,
                    current,
                }));
            }
            Ok(None)
        }
        LeadProof::Unbound => match bound.first() {
            Some(lease) => Err(anyhow::Error::new(LeadLeaseConflict::Required {
                lease: lease.clone(),
            })),
            None => Ok(None),
        },
        LeadProof::Admin { why } => {
            if why.trim().is_empty() {
                anyhow::bail!("--admin requires a non-empty --why");
            }
            if bound.is_empty() {
                Ok(None)
            } else {
                Ok(Some(format!(
                    "lead lease {} bypassed by admin: {why}",
                    bound.join(", ")
                )))
            }
        }
    }
}

/// Durable evidence that a dispatch gate was overridden.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DispatchOverride {
    pub kind: String,
    pub reason: String,
    pub at_ms: i64,
}

/// A pipeline lease identity or lifetime violates the admission contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseInputError {
    pub field: &'static str,
    pub reason: &'static str,
}

impl std::fmt::Display for LeaseInputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid lease {}: {}", self.field, self.reason)
    }
}

impl std::error::Error for LeaseInputError {}

fn validate_lease_text(field: &'static str, value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(anyhow::Error::new(LeaseInputError {
            field,
            reason: "must not be empty",
        }));
    }
    if value.len() > 128 {
        return Err(anyhow::Error::new(LeaseInputError {
            field,
            reason: "must be at most 128 bytes",
        }));
    }
    // These values are identity tokens copied into CLI diagnostics, JSON and
    // persisted keys. Require a single printable ASCII spelling so whitespace,
    // control sequences and visually equivalent Unicode cannot create aliases.
    if !value.bytes().all(|byte| (b'!'..=b'~').contains(&byte)) {
        return Err(anyhow::Error::new(LeaseInputError {
            field,
            reason: "must contain only printable non-whitespace ASCII",
        }));
    }
    Ok(())
}

fn encode_chunk_scope(files: &[String]) -> Result<String> {
    Ok(serde_json::json!({ "v": 1, "files": files }).to_string())
}

fn decode_chunk_scope(raw: &str) -> Result<Vec<String>> {
    let value: serde_json::Value = serde_json::from_str(raw)?;
    if value.get("v").and_then(serde_json::Value::as_u64) != Some(1) {
        anyhow::bail!("unsupported admitted chunk scope version");
    }
    let files = value
        .get("files")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("admitted chunk scope has no files array"))?;
    files
        .iter()
        .map(|file| {
            file.as_str()
                .map(str::to_string)
                .ok_or_else(|| anyhow::anyhow!("admitted chunk scope contains a non-string file"))
        })
        .collect()
}

/// Combined stage and file-scope admission result. Scope snapshot races are
/// distinct from ordinary policy refusals so the host can refresh filesystem
/// facts without ever doing I/O while SQLite holds its write lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchAdmissionDecision {
    Claim(crate::pipeline_claim::ClaimDecision),
    ScopeRefused(String),
    RetryScopeSnapshot { row: i64, path: String },
}

const DISPATCH_NOTE_COUNT_SQL: &str =
    "SELECT COUNT(*) FROM agent_dispatch_notes WHERE dispatch_id=?1";
const DISPATCH_NOTE_COUNT_SINCE_SQL: &str =
    "SELECT COUNT(*) FROM agent_dispatch_notes WHERE dispatch_id=?1 AND created_at_ms > ?2";
const NEWEST_DISPATCH_NOTES_SQL: &str = "SELECT id, dispatch_id, created_at_ms, text FROM agent_dispatch_notes \
     WHERE dispatch_id=?1 ORDER BY created_at_ms DESC, id DESC LIMIT ?2";
const NEWEST_DISPATCH_NOTES_SINCE_SQL: &str = "SELECT id, dispatch_id, created_at_ms, text FROM agent_dispatch_notes \
     WHERE dispatch_id=?1 AND created_at_ms > ?2 \
     ORDER BY created_at_ms DESC, id DESC LIMIT ?3";

/// The source row's verdict changed after the resume caller read it but
/// before the atomic claim could reconcile it. This is a contention result,
/// rather than a database failure: the newer verdict must be preserved and a
/// caller may retry from a fresh roster read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeDispatchConflict {
    /// The write transaction observed a different status than the caller's
    /// expected source verdict.
    SourceStatusChanged {
        source_id: i64,
        expected: AgentDispatchStatus,
        actual: AgentDispatchStatus,
    },
    /// The guarded source update lost its compare-and-set race. The winner's
    /// exact verdict is deliberately read by the next retry.
    SourceUpdateLost {
        source_id: i64,
        expected: AgentDispatchStatus,
    },
    /// The source is `spawning`/`running` with no exit stamp under the write
    /// lock: its run was relaunched (retry-parked and republished) after the
    /// caller's preflight saw an exited run, so a live worker may own it. A
    /// spawning or running source with no exit stamp is never resumed.
    SourceRunLive {
        source_id: i64,
        status: AgentDispatchStatus,
    },
}

impl std::fmt::Display for ResumeDispatchConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceStatusChanged {
                source_id,
                expected,
                actual,
            } => write!(
                f,
                "dispatch {source_id} changed from {} to {} while --resume-work was preparing it; the newer verdict was preserved",
                expected.as_str(),
                actual.as_str()
            ),
            Self::SourceUpdateLost { source_id, .. } => write!(
                f,
                "dispatch {source_id} changed while --resume-work was preparing it; the newer verdict was preserved"
            ),
            Self::SourceRunLive { source_id, status } => write!(
                f,
                "dispatch {source_id} is {} with no exit stamp — it was relaunched while --resume-work was preparing it; the live run was preserved",
                status.as_str()
            ),
        }
    }
}

impl std::error::Error for ResumeDispatchConflict {}

/// A child admission named a parent edge that failed validation during
/// admission or its host-side pre-check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentDispatchConflict {
    pub parent_id: i64,
    pub reason: ParentEdgeReason,
}

/// Why a proposed parent edge cannot be admitted for new work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParentEdgeReason {
    Missing,
    CrossIssue,
    Superseded,
    Ineligible(AgentDispatchStatus),
    WrongStage {
        parent_stage: String,
        child_stage: String,
    },
}

impl std::fmt::Display for ParentDispatchConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.reason {
            ParentEdgeReason::Missing => {
                write!(f, "parent dispatch {} does not exist", self.parent_id)
            }
            ParentEdgeReason::CrossIssue => {
                write!(
                    f,
                    "parent dispatch {} belongs to another issue",
                    self.parent_id
                )
            }
            ParentEdgeReason::Superseded => write!(
                f,
                "parent dispatch {} was superseded and cannot parent new work",
                self.parent_id
            ),
            ParentEdgeReason::Ineligible(status) => write!(
                f,
                "parent dispatch {} is {} and cannot parent new work",
                self.parent_id,
                status.as_str()
            ),
            ParentEdgeReason::WrongStage {
                parent_stage,
                child_stage,
            } => write!(
                f,
                "parent dispatch {} is from stage {parent_stage}, later than stage {child_stage}",
                self.parent_id
            ),
        }
    }
}

impl std::error::Error for ParentDispatchConflict {}

/// Check that a parent is not from a later configured pipeline stage than its
/// child. Missing and unknown stages are deliberately allowed: old rows and
/// configurations without a declared pipeline must remain dispatchable.
///
/// The returned conflict has no dispatch id because this pure check is also
/// useful before the host has resolved the parent row. Host callers replace
/// the placeholder with the actual parent id before returning the error.
pub fn check_parent_stage(
    stage_order: &[String],
    parent_stage: Option<&str>,
    child_stage: Option<&str>,
) -> std::result::Result<(), ParentDispatchConflict> {
    let (Some(parent_stage), Some(child_stage)) = (parent_stage, child_stage) else {
        return Ok(());
    };
    let (Some(parent_index), Some(child_index)) = (
        stage_order.iter().position(|stage| stage == parent_stage),
        stage_order.iter().position(|stage| stage == child_stage),
    ) else {
        return Ok(());
    };
    if parent_index <= child_index {
        return Ok(());
    }
    Err(ParentDispatchConflict {
        parent_id: 0,
        reason: ParentEdgeReason::WrongStage {
            parent_stage: parent_stage.to_string(),
            child_stage: child_stage.to_string(),
        },
    })
}

const SUPERSEDED_DISPATCH_NOTE: &str = "superseded by a --resume-work finisher dispatch";

/// Whether an `agent_dispatches` row is parked by the daemon and nobody has
/// decided anything since. `?1` is [`crate::issue::UNCLASSIFIED_EXIT_NOTE`].
/// The reaper's park is its newest ledger note, written with the status; the
/// exit handler's park is the row's own `note`, with no later ledger note. A
/// supervisor's `set-status` moves the status time or adds a note.
const DAEMON_PARK_SQL: &str = "(status='waiting_human' AND (\
     EXISTS(SELECT 1 FROM agent_dispatch_notes AS n \
       WHERE n.id=(SELECT MAX(m.id) FROM agent_dispatch_notes AS m \
         WHERE m.dispatch_id=agent_dispatches.id) \
       AND n.text LIKE 'reaped (daemon): %' \
       AND n.created_at_ms >= COALESCE(agent_dispatches.status_changed_at_ms, 0)) \
     OR (note=?1 AND exited_at_ms IS NOT NULL \
       AND NOT EXISTS(SELECT 1 FROM agent_dispatch_notes AS n \
         WHERE n.dispatch_id=agent_dispatches.id \
         AND n.created_at_ms >= COALESCE(agent_dispatches.status_changed_at_ms, 0)))))";

/// Whether an ordinary `dispatch set-status` transition is permitted.
/// Idempotent writes are allowed for every recognized state except `Unknown`,
/// and `Queued` is never a target. Active states may move to
/// `Spawning|Running|WaitingHuman|PrOpen|Abandoned|Failed`; `Done` is reachable
/// only from `Running|Spawning|WaitingHuman|Failed`; and `Merged` only from
/// `Done|PrOpen`. `Landed` is reachable from `Running|Done|PrOpen|Merged`; `Superseded`
/// and `Keep` may close any recognized active or completed row. Terminal
/// transitions also include `Done -> Abandoned`, `Failed -> Abandoned`, and
/// `Unknown -> Failed|Abandoned`. All other transitions, including
/// resurrection to an active state, are refused.
pub fn set_status_transition_allowed(from: AgentDispatchStatus, to: AgentDispatchStatus) -> bool {
    use AgentDispatchStatus::*;
    if to == Unknown || to == Queued {
        return false;
    }
    if from == to {
        return true;
    }
    match to {
        Merged => matches!(from, Done | PrOpen),
        Landed => matches!(from, Running | Done | PrOpen | Merged),
        Superseded | Keep => from.is_active() || matches!(from, Done | Failed | Merged),
        Done => matches!(from, Running | Spawning | WaitingHuman | Failed),
        _ => {
            from.is_active()
                || matches!(
                    (from, to),
                    (Done, Abandoned) | (Failed, Abandoned) | (Unknown, Failed | Abandoned)
                )
        }
    }
}

/// A checked set-status operation was illegal or lost its expected-status CAS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchTransitionConflict {
    Illegal {
        id: i64,
        from: AgentDispatchStatus,
        to: AgentDispatchStatus,
    },
    Stale {
        id: i64,
        expected: AgentDispatchStatus,
        actual: AgentDispatchStatus,
    },
}

impl std::fmt::Display for DispatchTransitionConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Illegal { id, from, to } => write!(
                f,
                "dispatch {id} cannot transition from {} to {}",
                from.as_str(),
                to.as_str()
            ),
            Self::Stale {
                id,
                expected,
                actual,
            } => write!(
                f,
                "dispatch {id} changed from expected {} to {} before update",
                expected.as_str(),
                actual.as_str()
            ),
        }
    }
}

impl std::error::Error for DispatchTransitionConflict {}

/// Snapshot of the columns the done gate reads. Captured before the gate runs
/// and re-compared inside the status write's transaction, so a run republish,
/// report re-file or artifact change after the gate cannot ride on a
/// status-only compare-and-set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoneFence {
    pub run: crate::issue::DispatchRunRef,
    pub stage: Option<String>,
    pub artifact_path: Option<String>,
    pub report: Option<String>,
    pub report_head_oid: Option<String>,
    pub dispatch_kind: Option<String>,
}

impl DoneFence {
    /// The first field that differs from `now`, in gate-significance order.
    fn first_difference(&self, now: &DoneFence) -> Option<&'static str> {
        if self.run != now.run {
            Some("run")
        } else if self.stage != now.stage {
            Some("stage")
        } else if self.artifact_path != now.artifact_path {
            Some("artifact_path")
        } else if self.report != now.report {
            Some("report")
        } else if self.report_head_oid != now.report_head_oid {
            Some("report_head_oid")
        } else if self.dispatch_kind != now.dispatch_kind {
            Some("dispatch_kind")
        } else {
            None
        }
    }
}

/// The evidence the done gate checked changed before the status write landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoneEvidenceChanged {
    pub id: i64,
    pub field: &'static str,
}

impl std::fmt::Display for DoneEvidenceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "dispatch {} changed ({}) after the done gate ran; re-run `thegn dispatch verify {}` and retry",
            self.id, self.field, self.id
        )
    }
}

impl std::error::Error for DoneEvidenceChanged {}

/// The run was republished while its report was being filed, so the report
/// belongs to a superseded run and was not stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportRunChanged {
    pub id: i64,
}

impl std::fmt::Display for ReportRunChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "dispatch {} was republished while its report was being filed; re-run the work or re-file the report for the current run",
            self.id
        )
    }
}

impl std::error::Error for ReportRunChanged {}

fn read_done_fence(conn: &rusqlite::Connection, id: i64) -> Result<Option<DoneFence>> {
    Ok(conn
        .query_row(
            "SELECT id, issue_id, COALESCE(session_id,''), run_gen, stage, artifact_path, \
                    report, report_head_oid, dispatch_kind \
             FROM agent_dispatches WHERE id=?1",
            [id],
            |r| {
                Ok(DoneFence {
                    run: crate::issue::DispatchRunRef {
                        id: r.get(0)?,
                        issue_id: r.get(1)?,
                        session_id: r.get(2)?,
                        run_gen: r.get(3)?,
                    },
                    stage: r.get(4)?,
                    artifact_path: r.get(5)?,
                    report: r.get(6)?,
                    report_head_oid: r.get(7)?,
                    dispatch_kind: r.get(8)?,
                })
            },
        )
        .optional()?)
}

fn dispatch_exists(conn: &rusqlite::Connection, id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_dispatches WHERE id=?1)",
        [id],
        |row| row.get(0),
    )?)
}

fn read_dispatch_status(
    conn: &rusqlite::Connection,
    id: i64,
) -> Result<Option<AgentDispatchStatus>> {
    let status: Option<String> = conn
        .query_row(
            "SELECT status FROM agent_dispatches WHERE id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(status.map(|raw| AgentDispatchStatus::parse(&raw)))
}

/// A dispatch row required by an operation was not present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingDispatch {
    pub id: i64,
}

impl std::fmt::Display for MissingDispatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no dispatch with id {}", self.id)
    }
}

impl std::error::Error for MissingDispatch {}

const ADMISSION_ACTIVE_STATUSES: [AgentDispatchStatus; 5] = [
    AgentDispatchStatus::Queued,
    AgentDispatchStatus::Spawning,
    AgentDispatchStatus::Running,
    AgentDispatchStatus::WaitingHuman,
    AgentDispatchStatus::PrOpen,
];

const ADMISSION_DISPATCH_COLS: &str = "id, issue_id, worktree_path, agent_name, dispatched_at_ms, status, \
     stage, parent_id, session_id, artifact_path, chunk_path, exit_code, exited_at_ms";

fn map_admission_dispatch(r: &rusqlite::Row<'_>) -> rusqlite::Result<crate::issue::AgentDispatch> {
    Ok(crate::issue::AgentDispatch {
        id: r.get(0)?,
        issue_id: r.get(1)?,
        worktree_path: r.get(2)?,
        agent_name: r.get(3)?,
        dispatched_at_ms: crate::issue::normalize_dispatch_ms(r.get(4)?),
        status: AgentDispatchStatus::parse(&r.get::<_, String>(5)?),
        stage: r.get(6)?,
        parent_id: r.get(7)?,
        session_id: r.get(8)?,
        artifact_path: r.get(9)?,
        note: None,
        chunk_path: r.get(10)?,
        report: None,
        exit_code: r.get(11)?,
        exited_at_ms: r.get(12)?,
    })
}

/// Read the admitted chunk-scope snapshots for the active sibling rows that
/// need them during a scoped admission, in one statement.
fn active_chunk_scopes(
    conn: &rusqlite::Connection,
    ids: &[i64],
) -> Result<std::collections::HashMap<i64, String>> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let placeholders = (1..=ids.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("SELECT id, chunk_scope FROM agent_dispatches WHERE id IN ({placeholders})");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(ids.iter().copied()), |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut scopes = std::collections::HashMap::new();
    for row in rows {
        let (id, scope) = row?;
        if let Some(scope) = scope {
            scopes.insert(id, scope);
        }
    }
    Ok(scopes)
}

fn after_evidence_issue_alias_is_unambiguous(
    issue_id: &str,
    candidate: &str,
    roster: &[String],
) -> bool {
    if !crate::pipeline_identity::same_issue(issue_id, candidate) {
        return false;
    }
    let (wanted_provider, key) = crate::pipeline_identity::split_issue_id(issue_id.trim());
    let providers = roster
        .iter()
        .filter(|known| crate::pipeline_identity::same_issue(key, known))
        .filter_map(|known| {
            crate::pipeline_identity::split_issue_id(known.trim())
                .0
                .map(str::to_ascii_lowercase)
        })
        .collect::<std::collections::BTreeSet<_>>();
    match crate::pipeline_identity::split_issue_id(candidate.trim()).0 {
        Some(candidate_provider) => wanted_provider
            .is_some_and(|provider| provider.eq_ignore_ascii_case(candidate_provider)),
        None => match wanted_provider {
            Some(provider) => {
                providers.len() == 1 && providers.contains(&provider.to_ascii_lowercase())
            }
            None => providers.is_empty(),
        },
    }
}

impl Db {
    /// Persist a stage launch identity against the exact roster run before
    /// opening a session. An exact retry returns the stored intent; changed
    /// claims, stale run generations, and row identity mismatches are refused.
    pub fn claim_stage_launch_intent(
        &self,
        intent: &StageLaunchIntent,
        worker_agent: &str,
    ) -> Result<StageLaunchIntent> {
        if intent.launch_id.len() != 32
            || !intent
                .launch_id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || intent.config_digest.is_empty()
            || intent.stage.is_empty()
            || intent.issuer.is_empty()
        {
            anyhow::bail!("stage launch id or binding fields are invalid");
        }
        let conn = self.conn();
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        let result = (|| -> Result<StageLaunchIntent> {
            let stored: Option<StageLaunchIntent> = conn
                .query_row(
                    "SELECT id, stage_launch_id, stage_launch_run_gen, worktree_path, stage, \
                     stage_launch_config_digest, stage_launch_issuer FROM agent_dispatches \
                     WHERE id=?1 AND stage_launch_id IS NOT NULL",
                    [intent.dispatch_id],
                    |row| {
                        Ok(StageLaunchIntent {
                            dispatch_id: row.get(0)?,
                            launch_id: row.get(1)?,
                            run_gen: row.get(2)?,
                            worktree_path: row.get(3)?,
                            stage: row.get(4)?,
                            config_digest: row.get(5)?,
                            issuer: row.get(6)?,
                        })
                    },
                )
                .optional()?;
            if let Some(stored) = stored {
                let row: (i64, String, Option<String>, String) = tx.query_row(
                    "SELECT run_gen, status, session_id, agent_name \
                     FROM agent_dispatches WHERE id=?1",
                    [intent.dispatch_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )?;
                if stored == *intent
                    && row.0 == intent.run_gen
                    && row.1 == AgentDispatchStatus::Queued.as_str()
                    && row.2.is_none()
                    && row.3 == worker_agent
                {
                    return Ok(stored);
                }
                anyhow::bail!(
                    "stage launch intent is no longer launchable or is bound differently"
                );
            }
            let row: Option<(i64, String, String, String, String, Option<String>)> = tx
                .query_row(
                    "SELECT run_gen, worktree_path, COALESCE(stage,''), agent_name, status, \
                     session_id \
                     FROM agent_dispatches WHERE id=?1",
                    [intent.dispatch_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    },
                )
                .optional()?;
            let Some((run_gen, worktree, stage, row_agent, status, session_id)) = row else {
                anyhow::bail!("dispatch row {} does not exist", intent.dispatch_id);
            };
            if run_gen != intent.run_gen {
                anyhow::bail!(
                    "stage launch run generation is stale (presented {}, current {run_gen})",
                    intent.run_gen
                );
            }
            if worktree != intent.worktree_path
                || stage != intent.stage
                || row_agent != worker_agent
                || status != AgentDispatchStatus::Queued.as_str()
                || session_id.is_some()
            {
                anyhow::bail!("stage launch intent does not match a launchable roster reservation");
            }
            tx.execute(
                "UPDATE agent_dispatches SET stage_launch_id=?1, stage_launch_run_gen=?2, \
                 stage_launch_config_digest=?3, stage_launch_issuer=?4 WHERE id=?5 \
                 AND stage_launch_id IS NULL AND run_gen=?2",
                rusqlite::params![
                    intent.launch_id,
                    intent.run_gen,
                    intent.config_digest,
                    intent.issuer,
                    intent.dispatch_id,
                ],
            )?;
            let stored = tx.query_row(
                "SELECT id, stage_launch_id, stage_launch_run_gen, worktree_path, stage, \
                 stage_launch_config_digest, stage_launch_issuer FROM agent_dispatches WHERE id=?1",
                [intent.dispatch_id],
                |row| {
                    Ok(StageLaunchIntent {
                        dispatch_id: row.get(0)?,
                        launch_id: row.get(1)?,
                        run_gen: row.get(2)?,
                        worktree_path: row.get(3)?,
                        stage: row.get(4)?,
                        config_digest: row.get(5)?,
                        issuer: row.get(6)?,
                    })
                },
            )?;
            if stored != *intent {
                anyhow::bail!("stage launch intent changed while it was being claimed");
            }
            Ok(stored)
        })();
        let intent = result?;
        tx.commit()?;
        Ok(intent)
    }

    /// The active row on `issue_id` bound to a Lead lease, as `(id, lease)`.
    /// Such a row is never superseded, so refusals name it.
    pub fn lead_bound_active_dispatch(&self, issue_id: &str) -> Result<Option<(i64, String)>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, issue_id, lead_lease FROM agent_dispatches \
             WHERE lead_lease IS NOT NULL AND status IN (?1, ?2, ?3, ?4, ?5) ORDER BY id",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![
                AgentDispatchStatus::Queued.as_str(),
                AgentDispatchStatus::Spawning.as_str(),
                AgentDispatchStatus::Running.as_str(),
                AgentDispatchStatus::WaitingHuman.as_str(),
                AgentDispatchStatus::PrOpen.as_str(),
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )?;
        for row in rows {
            let (id, issue, lease) = row?;
            if crate::pipeline_identity::same_issue(&issue, issue_id) {
                return Ok(Some((id, lease)));
            }
        }
        Ok(None)
    }

    /// Insert a plain dispatch only when no active row blocks the issue.
    /// The issue check, insert and supersede writes share one write transaction
    /// so concurrent tracked-session publishers cannot both claim the same issue.
    ///
    /// A `waiting_human` row whose worker was positively seen to exit
    /// (`exit_code` or `exited_at_ms` stamped) does not block: it is abandoned
    /// in the same transaction with the note `superseded by dispatch <new id>`.
    /// With `supersede_live` every other active row is abandoned the same way.
    /// A row bound to a Lead lease is never superseded; it refuses the insert.
    pub fn put_plain_dispatch_if_issue_inactive(
        &self,
        new: crate::issue::NewDispatch<'_>,
        supersede_live: bool,
    ) -> Result<Option<PlainAdmission>> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<Option<PlainAdmission>> {
            let mut superseded: Vec<(i64, AgentDispatchStatus)> = Vec::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT id, issue_id, status, lead_lease IS NOT NULL, \
                     (exit_code IS NOT NULL OR exited_at_ms IS NOT NULL) \
                     FROM agent_dispatches WHERE status IN (?1, ?2, ?3, ?4, ?5)",
                )?;
                let rows = stmt.query_map(
                    rusqlite::params![
                        AgentDispatchStatus::Queued.as_str(),
                        AgentDispatchStatus::Spawning.as_str(),
                        AgentDispatchStatus::Running.as_str(),
                        AgentDispatchStatus::WaitingHuman.as_str(),
                        AgentDispatchStatus::PrOpen.as_str(),
                    ],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, bool>(3)?,
                            row.get::<_, bool>(4)?,
                        ))
                    },
                )?;
                for row in rows {
                    let (id, issue, status, lead_bound, exited) = row?;
                    if !crate::pipeline_identity::same_issue(&issue, new.issue_id) {
                        continue;
                    }
                    let status = AgentDispatchStatus::parse(&status);
                    if lead_bound {
                        return Ok(None);
                    }
                    if (status == AgentDispatchStatus::WaitingHuman && exited) || supersede_live {
                        superseded.push((id, status));
                    } else {
                        return Ok(None);
                    }
                }
            }
            let new_id = self.put_agent_dispatch(new)?;
            for (old, status) in &superseded {
                let changed = conn.execute(
                    "UPDATE agent_dispatches SET status=?1 WHERE id=?2 AND status=?3",
                    rusqlite::params![
                        AgentDispatchStatus::Abandoned.as_str(),
                        old,
                        status.as_str()
                    ],
                )?;
                if changed == 0 {
                    anyhow::bail!("dispatch {old} changed while being superseded");
                }
                conn.execute(
                    "INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, ?2, ?3)",
                    rusqlite::params![old, util::now_ms(), format!("superseded by dispatch {new_id}")],
                )?;
                resolve_lane_attention(conn, *old, AgentDispatchStatus::Abandoned)?;
            }
            Ok(Some(PlainAdmission {
                id: new_id,
                superseded: superseded.into_iter().map(|(id, _)| id).collect(),
            }))
        })();
        let commit = result.is_ok();
        end_immediate(conn, result, commit)
    }

    /// Read only active rows plus terminal rows for this issue/worktree pair.
    /// Wide human and worker text and chunk-scope snapshots are deliberately
    /// excluded from admission; a scoped claim reads only its siblings' scopes.
    pub fn admission_rows(
        &self,
        issue_id: &str,
        worktree_path: &str,
    ) -> Result<Vec<crate::issue::AgentDispatch>> {
        let stored_issue_ids = self.pipeline_issue_spellings()?;
        self.admission_rows_with_spellings(issue_id, worktree_path, &stored_issue_ids)
    }

    fn admission_rows_with_spellings(
        &self,
        issue_id: &str,
        worktree_path: &str,
        stored_issue_ids: &[String],
    ) -> Result<Vec<crate::issue::AgentDispatch>> {
        // Keep active rows on the status index, and load terminal payloads
        // only for stored issue spellings that conservatively alias this id.
        let mut stored_spellings = stored_issue_ids
            .iter()
            .filter(|stored| crate::pipeline_identity::same_issue(stored.as_str(), issue_id))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        if stored_spellings.is_empty() {
            stored_spellings.push(issue_id.to_string());
        }
        let issue_placeholders = (7..7 + stored_spellings.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT {ADMISSION_DISPATCH_COLS} FROM agent_dispatches \
             WHERE status IN (?1, ?2, ?3, ?4, ?5) \
             OR (worktree_path=?6 AND issue_id IN ({issue_placeholders})) \
             ORDER BY dispatched_at_ms DESC, id DESC"
        );
        let statuses = ADMISSION_ACTIVE_STATUSES.map(AgentDispatchStatus::as_str);
        let mut values = statuses
            .iter()
            .map(|status| rusqlite::types::Value::Text((*status).to_string()))
            .collect::<Vec<_>>();
        values.push(rusqlite::types::Value::Text(worktree_path.to_string()));
        values.extend(
            stored_spellings
                .into_iter()
                .map(rusqlite::types::Value::Text),
        );
        let mut stmt = self.conn().prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values), |row| {
            map_admission_dispatch(row)
        })?;
        let mut out = Vec::new();
        for row in rows {
            let row = row?;
            if ADMISSION_ACTIVE_STATUSES.contains(&row.status)
                || crate::pipeline_identity::same_issue(&row.issue_id, issue_id)
            {
                out.push(row);
            }
        }
        Ok(out)
    }

    pub fn pipeline_issue_spellings(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT DISTINCT issue_id FROM agent_dispatches")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Apply the set-status transition table using expected-status CAS.
    pub fn set_dispatch_status_checked(
        &self,
        id: i64,
        expected: AgentDispatchStatus,
        to: AgentDispatchStatus,
        note: Option<&str>,
    ) -> Result<()> {
        self.set_dispatch_status_led(id, expected, to, note, LeadProof::Unbound)
    }

    pub fn set_dispatch_status_led(
        &self,
        id: i64,
        expected: AgentDispatchStatus,
        to: AgentDispatchStatus,
        note: Option<&str>,
        proof: LeadProof<'_>,
    ) -> Result<()> {
        self.set_dispatch_status_inner(id, expected, to, note, proof, None)
    }

    /// Snapshot the evidence the done gate reads; `None` when the row is gone.
    pub fn done_fence(&self, id: i64) -> Result<Option<DoneFence>> {
        read_done_fence(self.conn(), id)
    }

    /// Mark a row done, refusing (typed [`DoneEvidenceChanged`]) when any
    /// column in `fence` differs inside the write transaction.
    pub fn set_dispatch_done_fenced(
        &self,
        id: i64,
        expected: AgentDispatchStatus,
        fence: &DoneFence,
        note: Option<&str>,
        proof: LeadProof<'_>,
    ) -> Result<()> {
        self.set_dispatch_status_inner(
            id,
            expected,
            AgentDispatchStatus::Done,
            note,
            proof,
            Some(fence),
        )
    }

    fn set_dispatch_status_inner(
        &self,
        id: i64,
        expected: AgentDispatchStatus,
        to: AgentDispatchStatus,
        note: Option<&str>,
        proof: LeadProof<'_>,
        fence: Option<&DoneFence>,
    ) -> Result<()> {
        if !dispatch_exists(self.conn(), id)? {
            return Err(anyhow::Error::new(MissingDispatch { id }));
        }
        if !set_status_transition_allowed(expected, to) {
            return Err(anyhow::Error::new(DispatchTransitionConflict::Illegal {
                id,
                from: expected,
                to,
            }));
        }
        let note = note
            .map(crate::pipeline_report::note_text)
            .transpose()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            let bound: Option<String> = conn
                .query_row(
                    "SELECT lead_lease FROM agent_dispatches WHERE id=?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            let bound = bound.into_iter().collect::<Vec<_>>();
            let audit = lead_check(conn, &bound, proof, util::now_ms())?;
            if let Some(fence) = fence {
                let now = read_done_fence(conn, id)?
                    .ok_or_else(|| anyhow::Error::new(MissingDispatch { id }))?;
                if let Some(field) = fence.first_difference(&now) {
                    return Err(anyhow::Error::new(DoneEvidenceChanged { id, field }));
                }
            }
            let changed = if expected == AgentDispatchStatus::Unknown {
                conn.execute(
                    "UPDATE agent_dispatches SET status=?1 WHERE id=?2 AND trim(status) NOT IN \
                     (?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    rusqlite::params![
                        to.as_str(),
                        id,
                        AgentDispatchStatus::Queued.as_str(),
                        AgentDispatchStatus::Spawning.as_str(),
                        AgentDispatchStatus::Running.as_str(),
                        AgentDispatchStatus::WaitingHuman.as_str(),
                        AgentDispatchStatus::PrOpen.as_str(),
                        AgentDispatchStatus::Merged.as_str(),
                        AgentDispatchStatus::Landed.as_str(),
                        AgentDispatchStatus::Superseded.as_str(),
                        AgentDispatchStatus::Keep.as_str(),
                        AgentDispatchStatus::Abandoned.as_str(),
                        AgentDispatchStatus::Done.as_str(),
                        AgentDispatchStatus::Failed.as_str(),
                    ],
                )?
            } else {
                conn.execute(
                    "UPDATE agent_dispatches SET status=?1 WHERE id=?2 AND status=?3",
                    rusqlite::params![to.as_str(), id, expected.as_str()],
                )?
            };
            if changed == 0 {
                let actual = read_dispatch_status(conn, id)?
                    .ok_or_else(|| anyhow::Error::new(MissingDispatch { id }))?;
                return Err(anyhow::Error::new(DispatchTransitionConflict::Stale {
                    id,
                    expected,
                    actual,
                }));
            }
            if let Some(note) = note {
                conn.execute("INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, ?2, ?3)", rusqlite::params![id, util::now_ms(), note])?;
            }
            if let Some(audit) = audit {
                let audit = crate::pipeline_report::note_text(&audit)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                conn.execute("INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, ?2, ?3)", rusqlite::params![id, util::now_ms(), audit])?;
            }
            resolve_lane_attention(conn, id, to)?;
            Ok(())
        })();
        let commit = result.is_ok();
        end_immediate(conn, result, commit)
    }

    /// Atomically record a forced completion, its reason, and its status note.
    pub fn set_dispatch_status_forced(
        &self,
        id: i64,
        expected: AgentDispatchStatus,
        to: AgentDispatchStatus,
        reason: &str,
    ) -> Result<()> {
        self.set_dispatch_status_forced_led(id, expected, to, reason, LeadProof::Unbound)
    }

    pub fn set_dispatch_status_forced_led(
        &self,
        id: i64,
        expected: AgentDispatchStatus,
        to: AgentDispatchStatus,
        reason: &str,
        proof: LeadProof<'_>,
    ) -> Result<()> {
        if !dispatch_exists(self.conn(), id)? {
            return Err(anyhow::Error::new(MissingDispatch { id }));
        }
        if !set_status_transition_allowed(expected, to) {
            return Err(anyhow::Error::new(DispatchTransitionConflict::Illegal {
                id,
                from: expected,
                to,
            }));
        }
        if to != AgentDispatchStatus::Done {
            anyhow::bail!("dispatch override only supports the done gate");
        }
        let reason = crate::pipeline_report::note_text(reason)
            .map_err(|error| anyhow::anyhow!("invalid force reason: {error}"))?;
        if reason.chars().count() > FORCE_REASON_MAX_CHARS {
            anyhow::bail!("force reason exceeds {FORCE_REASON_MAX_CHARS} characters");
        }
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            let bound: Option<String> = conn
                .query_row(
                    "SELECT lead_lease FROM agent_dispatches WHERE id=?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            let audit = lead_check(
                conn,
                &bound.into_iter().collect::<Vec<_>>(),
                proof,
                util::now_ms(),
            )?;
            let changed = conn.execute(
                "UPDATE agent_dispatches SET status=?1, override_kind=?2, override_reason=?3, override_at_ms=?4 WHERE id=?5 AND status=?6",
                rusqlite::params![to.as_str(), OVERRIDE_FORCE_DONE, reason, util::now_ms(), id, expected.as_str()],
            )?;
            if changed == 0 {
                let actual = read_dispatch_status(conn, id)?
                    .ok_or_else(|| anyhow::Error::new(MissingDispatch { id }))?;
                return Err(anyhow::Error::new(DispatchTransitionConflict::Stale {
                    id,
                    expected,
                    actual,
                }));
            }
            conn.execute(
                "INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, ?2, ?3)",
                rusqlite::params![id, util::now_ms(), format!("set-status done (forced): {reason}")],
            )?;
            if let Some(audit) = audit {
                let audit = crate::pipeline_report::note_text(&audit)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                conn.execute("INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, ?2, ?3)", rusqlite::params![id, util::now_ms(), audit])?;
            }
            resolve_lane_attention(conn, id, to)?;
            Ok(())
        })();
        let commit = result.is_ok();
        end_immediate(conn, result, commit)
    }

    /// Check a caller's Lead proof before host-side evidence work. Mutations
    /// repeat this check under their own write transaction.
    pub fn check_dispatch_lead(&self, id: i64, proof: LeadProof<'_>) -> Result<()> {
        let conn = self.conn();
        let bound: Option<Option<String>> = conn
            .query_row(
                "SELECT lead_lease FROM agent_dispatches WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(bound) = bound else {
            return Err(anyhow::Error::new(MissingDispatch { id }));
        };
        let _audit_note = lead_check(
            conn,
            &bound.into_iter().collect::<Vec<_>>(),
            proof,
            util::now_ms(),
        )?;
        Ok(())
    }

    /// The original generation-fenced Lead proof stored when this dispatch
    /// was claimed, if it was created by a fenced Lead.
    pub fn dispatch_lead_proof(&self, id: i64) -> Result<Option<(String, String, i64)>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT lead_lease, lead_lease_owner, lead_lease_generation \
                 FROM agent_dispatches WHERE id=?1",
                [id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                    ))
                },
            )
            .optional()?
            .and_then(|(name, owner, generation)| Some((name?, owner?, generation?))))
    }

    /// Read the durable gate override for one dispatch, if present.
    pub fn dispatch_override(&self, id: i64) -> Result<Option<DispatchOverride>> {
        Ok(self.conn().query_row(
            "SELECT override_kind, override_reason, override_at_ms FROM agent_dispatches WHERE id=?1 AND override_kind IS NOT NULL",
            [id],
            |row| Ok(DispatchOverride {
                kind: row.get(0)?,
                reason: row.get(1)?,
                at_ms: row.get(2)?,
            }),
        ).optional()?)
    }

    /// Read all durable dispatch gate overrides in one query.
    pub fn dispatch_overrides(&self) -> Result<std::collections::HashMap<i64, DispatchOverride>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, override_kind, override_reason, override_at_ms FROM agent_dispatches WHERE override_kind IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                DispatchOverride {
                    kind: row.get(1)?,
                    reason: row.get(2)?,
                    at_ms: row.get(3)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()?)
    }

    /// Validate a parent edge while the caller holds SQLite's admission write lock.
    fn validate_parent_edge(&self, parent_id: i64, child_issue: &str) -> Result<()> {
        let parent = self
            .conn()
            .query_row(
                "SELECT d.issue_id, d.status, EXISTS(
                     SELECT 1 FROM agent_dispatch_notes n
                     WHERE n.dispatch_id=d.id AND n.text=?2
                 )
                 FROM agent_dispatches d WHERE d.id=?1",
                rusqlite::params![parent_id, SUPERSEDED_DISPATCH_NOTE],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)? != 0,
                    ))
                },
            )
            .optional()?;
        let Some((parent_issue, stored_status, superseded)) = parent else {
            return Err(anyhow::Error::new(ParentDispatchConflict {
                parent_id,
                reason: ParentEdgeReason::Missing,
            }));
        };
        if !crate::pipeline_identity::same_issue(&parent_issue, child_issue) {
            return Err(anyhow::Error::new(ParentDispatchConflict {
                parent_id,
                reason: ParentEdgeReason::CrossIssue,
            }));
        }
        let status = AgentDispatchStatus::parse(&stored_status);
        if superseded {
            return Err(anyhow::Error::new(ParentDispatchConflict {
                parent_id,
                reason: ParentEdgeReason::Superseded,
            }));
        }
        if matches!(
            status,
            AgentDispatchStatus::Failed
                | AgentDispatchStatus::Abandoned
                | AgentDispatchStatus::Unknown
        ) {
            return Err(anyhow::Error::new(ParentDispatchConflict {
                parent_id,
                reason: ParentEdgeReason::Ineligible(status),
            }));
        }
        Ok(())
    }

    /// Validate and insert a non-claim dispatch row under one write lock.
    pub fn put_dispatch_with_parent_check(
        &self,
        new: crate::issue::NewDispatch<'_>,
    ) -> Result<i64> {
        self.put_dispatch_with_parent_check_led(new, LeadProof::Unbound)
    }

    /// Validate the issue's active Lead lease and insert a non-claim row under
    /// one write lock.
    pub fn put_dispatch_with_parent_check_led(
        &self,
        new: crate::issue::NewDispatch<'_>,
        proof: LeadProof<'_>,
    ) -> Result<i64> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<i64> {
            let issue_id = if new.stage.is_some() {
                let mut existing_issue_ids = self.pipeline_issue_spellings()?;
                if let Some(parent_id) = new.parent_id
                    && let Some(parent_issue) = conn
                        .query_row(
                            "SELECT issue_id FROM agent_dispatches WHERE id=?1",
                            [parent_id],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()?
                {
                    existing_issue_ids.push(parent_issue);
                }
                crate::pipeline_identity::admission_issue_id(new.issue_id, &existing_issue_ids)?
            } else {
                new.issue_id.to_string()
            };
            let new = crate::issue::NewDispatch {
                issue_id: &issue_id,
                ..new
            };
            let bound = active_bound_leases(conn, new.issue_id)?;
            let audit_note = lead_check(conn, &bound, proof, util::now_ms())?;
            if let Some(parent_id) = new.parent_id {
                self.validate_parent_edge(parent_id, new.issue_id)?;
            }
            let id = self.put_agent_dispatch(new)?;
            store_dispatch_lead_proof(conn, id, proof)?;
            if let Some(audit) = audit_note {
                let audit = crate::pipeline_report::note_text(&audit)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                self.append_dispatch_note(id, &audit)?;
            }
            if let Some(stage) = new.stage
                && new.artifact_path.is_none()
            {
                let artifact = crate::pipeline_run::artifact_path(new.issue_id, stage, id);
                conn.execute(
                    "UPDATE agent_dispatches SET artifact_path=?1 WHERE id=?2",
                    rusqlite::params![artifact, id],
                )?;
            }
            Ok(id)
        })();
        let commit = result.is_ok();
        end_immediate(conn, result, commit)
    }

    /// The immutable file list admitted for a dispatch, if one was recorded.
    /// A malformed stored value is an error; callers must never interpret it
    /// as an empty ownership scope.
    pub fn dispatch_chunk_scope(&self, id: i64) -> Result<Option<Vec<String>>> {
        let value: Option<String> = self
            .conn()
            .query_row(
                "SELECT chunk_scope FROM agent_dispatches WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        value.map(|raw| decode_chunk_scope(&raw)).transpose()
    }

    /// Bind a daemon session id to a dispatch row that was recorded without one
    /// (a UI tracker dispatch launching into a daemon pane, THE-733). Only an
    /// ACTIVE, session-less row is bound, so a relaunch that already published
    /// its own identity is never overwritten. Bumps `run_gen` and clears the
    /// previous run's exit stamp like every other run publication. Returns
    /// whether a row was bound.
    pub fn bind_dispatch_session(&self, id: i64, session_id: &str) -> Result<bool> {
        self.bind_dispatch_session_in_epoch(id, session_id, None)
    }

    /// [`Self::bind_dispatch_session`] by the daemon that hosts the session,
    /// recording its epoch in the same write (THE-4042).
    pub fn bind_dispatch_session_in_epoch(
        &self,
        id: i64,
        session_id: &str,
        daemon_epoch: Option<&str>,
    ) -> Result<bool> {
        if session_id.is_empty() {
            return Ok(false);
        }
        let (status, sid): (String, Option<String>) = match self
            .conn()
            .query_row(
                "SELECT status, session_id FROM agent_dispatches WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        {
            Some(row) => row,
            None => return Ok(false),
        };
        if !AgentDispatchStatus::parse(&status).is_active() || sid.is_some_and(|s| !s.is_empty()) {
            return Ok(false);
        }
        let changed = self.conn().execute(
            "UPDATE agent_dispatches SET session_id=?1, run_gen=run_gen+1, native_session_id=NULL, report_head_oid=NULL, \
             exit_code=NULL, exited_at_ms=NULL, daemon_epoch=?4 \
             WHERE id=?2 AND status=?3 AND COALESCE(session_id,'')=''",
            rusqlite::params![session_id, id, status, daemon_epoch],
        )?;
        Ok(changed != 0)
    }

    /// Atomically publish the server-generated identity of an opened worker and
    /// move its reserved row to `running`. Only `queued`/`spawning` are
    /// admissible: a concurrent terminal or parked verdict wins and is never
    /// resurrected. Every refusal is returned as a typed outcome so the caller
    /// can tear down the process it already opened.
    ///
    /// The caller is usually the CLI, not the daemon hosting the session, so an
    /// epoch and native session id the daemon already recorded for this same
    /// session are kept and any other is cleared.
    pub fn publish_dispatch_run(
        &self,
        id: i64,
        session_id: &str,
        artifact_path: &str,
    ) -> Result<DispatchRunPublishOutcome> {
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE agent_dispatches SET session_id=?1, artifact_path=?2, status=?3, \
             run_gen=run_gen+1, exit_code=NULL, exited_at_ms=NULL, report_head_oid=NULL, \
             native_session_id=CASE WHEN session_id=?1 THEN native_session_id END, \
             retry_attempt=0, retry_counted_gen=NULL, retry_last_class=NULL, \
             daemon_epoch=CASE WHEN session_id=?1 THEN daemon_epoch END \
             WHERE id=?4 AND status IN (?5, ?6)",
            rusqlite::params![
                session_id,
                artifact_path,
                AgentDispatchStatus::Running.as_str(),
                id,
                AgentDispatchStatus::Queued.as_str(),
                AgentDispatchStatus::Spawning.as_str(),
            ],
        )?;
        let outcome = if changed != 0 {
            DispatchRunPublishOutcome::Published
        } else {
            let stored = tx
                .query_row(
                    "SELECT status FROM agent_dispatches WHERE id=?1",
                    [id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            match stored {
                Some(status) => DispatchRunPublishOutcome::StateChanged {
                    status: AgentDispatchStatus::parse(&status),
                },
                None => DispatchRunPublishOutcome::Missing,
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// Atomically update a row's status and append its human-readable reason.
    /// Neither write is allowed to survive without the other.
    pub fn update_dispatch_status_with_note(
        &self,
        id: i64,
        status: AgentDispatchStatus,
        note: &str,
    ) -> Result<()> {
        let note = crate::pipeline_report::note_text(note).map_err(|e| anyhow::anyhow!("{e}"))?;
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE agent_dispatches SET status=?1 WHERE id=?2",
            rusqlite::params![status.as_str(), id],
        )?;
        if changed == 0 {
            anyhow::bail!("roster row {id} does not exist");
        }
        tx.execute(
            "INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, ?2, ?3)",
            rusqlite::params![id, util::now_ms(), note],
        )?;
        resolve_lane_attention(&tx, id, status)?;
        tx.commit()?;
        Ok(())
    }

    /// Apply a planned status transition only if the row still has the status
    /// observed by the planner. An optional note commits in the same
    /// transaction. `false` means a concurrent writer won and is preserved.
    pub fn compare_and_set_dispatch_status(
        &self,
        id: i64,
        expected: AgentDispatchStatus,
        status: AgentDispatchStatus,
        note: Option<&str>,
    ) -> Result<bool> {
        self.cas_dispatch_status(id, None, None, expected, status, note)
    }

    /// [`Self::compare_and_set_dispatch_status`] fenced on the exact run the
    /// planner observed: the row's session id and launch generation
    /// (`run_gen`, v71) must still match too. A relaunch or retry publication
    /// replaces the session and bumps `run_gen`, so a plan built from a stale
    /// liveness observation of the old run matches nothing and cannot park or
    /// close the new worker (THE-267).
    pub fn compare_and_set_dispatch_status_run(
        &self,
        run: &crate::issue::DispatchRunRef,
        expected: AgentDispatchStatus,
        status: AgentDispatchStatus,
        note: Option<&str>,
    ) -> Result<bool> {
        if !set_status_transition_allowed(expected, status) {
            return Err(anyhow::Error::new(DispatchTransitionConflict::Illegal {
                id: run.id,
                from: expected,
                to: status,
            }));
        }
        self.cas_dispatch_status(run.id, Some(run), None, expected, status, note)
    }

    /// Compare-and-set a run's status only while the latest dispatch note is
    /// still the daemon park observed by the caller.
    pub fn compare_and_set_dispatch_status_run_note_fenced(
        &self,
        run: &crate::issue::DispatchRunRef,
        expected: AgentDispatchStatus,
        status: AgentDispatchStatus,
        expected_latest_note_id: i64,
        note: Option<&str>,
    ) -> Result<bool> {
        if !set_status_transition_allowed(expected, status) {
            return Err(anyhow::Error::new(DispatchTransitionConflict::Illegal {
                id: run.id,
                from: expected,
                to: status,
            }));
        }
        let note = note
            .map(crate::pipeline_report::note_text)
            .transpose()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE agent_dispatches SET status=?1 WHERE id=?2 AND status=?3 \
             AND COALESCE(session_id,'')=?4 AND run_gen=?5 \
             AND COALESCE(task_kind,'') <> 'cloud_worker' \
             AND ?6=(SELECT id FROM agent_dispatch_notes \
             WHERE dispatch_id=?2 ORDER BY id DESC LIMIT 1) \
             AND EXISTS(SELECT 1 FROM agent_dispatch_notes \
             WHERE id=?6 AND dispatch_id=?2 AND text LIKE 'reaped (daemon): %')",
            rusqlite::params![
                status.as_str(),
                run.id,
                expected.as_str(),
                run.session_id,
                run.run_gen,
                expected_latest_note_id,
            ],
        )?;
        if changed == 0 {
            tx.rollback()?;
            return Ok(false);
        }
        if let Some(note) = note {
            tx.execute(
                "INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, ?2, ?3)",
                rusqlite::params![run.id, util::now_ms(), note],
            )?;
        }
        resolve_lane_attention(&tx, run.id, status)?;
        tx.commit()?;
        Ok(true)
    }

    /// Compare-and-set a run's status only while both its launch identity and
    /// the done-gate evidence still match the snapshot used by the caller.
    pub fn compare_and_set_dispatch_status_run_fenced(
        &self,
        run: &crate::issue::DispatchRunRef,
        expected: AgentDispatchStatus,
        fence: &DoneFence,
        note: Option<&str>,
    ) -> Result<bool> {
        if !set_status_transition_allowed(expected, AgentDispatchStatus::Done) {
            return Err(anyhow::Error::new(DispatchTransitionConflict::Illegal {
                id: run.id,
                from: expected,
                to: AgentDispatchStatus::Done,
            }));
        }
        self.cas_dispatch_status(
            run.id,
            Some(run),
            Some(fence),
            expected,
            AgentDispatchStatus::Done,
            note,
        )
    }

    fn cas_dispatch_status(
        &self,
        id: i64,
        fence: Option<&crate::issue::DispatchRunRef>,
        done_fence: Option<&DoneFence>,
        expected: AgentDispatchStatus,
        status: AgentDispatchStatus,
        note: Option<&str>,
    ) -> Result<bool> {
        let note = note
            .map(crate::pipeline_report::note_text)
            .transpose()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        if let Some(done_fence) = done_fence {
            let Some(run) = fence else {
                tx.rollback()?;
                return Ok(false);
            };
            if done_fence.run != *run {
                tx.rollback()?;
                return Ok(false);
            }
        }
        let changed = match fence {
            None if expected == AgentDispatchStatus::Unknown => tx.execute(
                "UPDATE agent_dispatches SET status=?1 WHERE id=?2 AND trim(status) NOT IN \
                 (?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14) \
                 AND COALESCE(task_kind,'') <> 'cloud_worker'",
                rusqlite::params![
                    status.as_str(),
                    id,
                    AgentDispatchStatus::Queued.as_str(),
                    AgentDispatchStatus::Spawning.as_str(),
                    AgentDispatchStatus::Running.as_str(),
                    AgentDispatchStatus::WaitingHuman.as_str(),
                    AgentDispatchStatus::PrOpen.as_str(),
                    AgentDispatchStatus::Merged.as_str(),
                    AgentDispatchStatus::Landed.as_str(),
                    AgentDispatchStatus::Superseded.as_str(),
                    AgentDispatchStatus::Keep.as_str(),
                    AgentDispatchStatus::Abandoned.as_str(),
                    AgentDispatchStatus::Done.as_str(),
                    AgentDispatchStatus::Failed.as_str(),
                ],
            )?,
            None => tx.execute(
                "UPDATE agent_dispatches SET status=?1 WHERE id=?2 AND status=?3 \
                 AND COALESCE(task_kind,'') <> 'cloud_worker'",
                rusqlite::params![status.as_str(), id, expected.as_str()],
            )?,
            Some(run) if done_fence.is_some() => {
                let Some(done_fence) = done_fence else {
                    tx.rollback()?;
                    return Ok(false);
                };
                tx.execute(
                    "UPDATE agent_dispatches SET status=?1 WHERE id=?2 AND status=?3 \
                     AND issue_id=?4 AND COALESCE(session_id,'')=?5 AND run_gen=?6 \
                     AND stage IS ?7 AND artifact_path IS ?8 AND report IS ?9 \
                     AND report_head_oid IS ?10 AND dispatch_kind IS ?11",
                    rusqlite::params![
                        status.as_str(),
                        id,
                        expected.as_str(),
                        run.issue_id,
                        run.session_id,
                        run.run_gen,
                        done_fence.stage,
                        done_fence.artifact_path,
                        done_fence.report,
                        done_fence.report_head_oid,
                        done_fence.dispatch_kind,
                    ],
                )?
            }
            Some(run) => tx.execute(
                "UPDATE agent_dispatches SET status=?1 WHERE id=?2 AND status=?3 \
                 AND COALESCE(session_id,'')=?4 AND run_gen=?5 \
                 AND COALESCE(task_kind,'') <> 'cloud_worker'",
                rusqlite::params![
                    status.as_str(),
                    id,
                    expected.as_str(),
                    run.session_id,
                    run.run_gen
                ],
            )?,
        };
        if changed == 0 {
            tx.rollback()?;
            return Ok(false);
        }
        if let Some(note) = note {
            tx.execute(
                "INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, ?2, ?3)",
                rusqlite::params![id, util::now_ms(), note],
            )?;
        }
        resolve_lane_attention(&tx, id, status)?;
        tx.commit()?;
        Ok(true)
    }

    /// Park a transport retry only if the row is still in the state observed
    /// by the exit handler. Status and the retry ledger move together: a
    /// supervisor verdict that wins the race is never overwritten.
    pub fn compare_and_set_dispatch_retry_park(
        &self,
        id: i64,
        expected: AgentDispatchStatus,
        note: &str,
    ) -> Result<bool> {
        if !matches!(
            expected,
            AgentDispatchStatus::Running | AgentDispatchStatus::Spawning
        ) {
            return Err(anyhow::Error::new(DispatchTransitionConflict::Illegal {
                id,
                from: expected,
                to: AgentDispatchStatus::WaitingHuman,
            }));
        }
        let note = crate::pipeline_report::note_text(note).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(self.conn().execute(
            "UPDATE agent_dispatches SET status=?1, note=?2 WHERE id=?3 AND status=?4 \
             AND COALESCE(task_kind,'') <> 'cloud_worker'",
            rusqlite::params![
                AgentDispatchStatus::WaitingHuman.as_str(),
                note,
                id,
                expected.as_str()
            ],
        )? != 0)
    }

    /// [`Self::compare_and_set_dispatch_retry_park`] fenced on the exact run
    /// (row, session, `run_gen`) the exit handler classified: a row republished
    /// to a newer run since matches nothing, so a stale exit can never park the
    /// live replacement.
    pub fn compare_and_set_dispatch_retry_park_run(
        &self,
        run: &crate::issue::DispatchRunRef,
        expected: AgentDispatchStatus,
        note: &str,
    ) -> Result<bool> {
        if !matches!(
            expected,
            AgentDispatchStatus::Running | AgentDispatchStatus::Spawning
        ) {
            return Err(anyhow::Error::new(DispatchTransitionConflict::Illegal {
                id: run.id,
                from: expected,
                to: AgentDispatchStatus::WaitingHuman,
            }));
        }
        let note = crate::pipeline_report::note_text(note).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(self.conn().execute(
            "UPDATE agent_dispatches SET status=?1, note=?2 WHERE id=?3 AND status=?4 \
             AND COALESCE(session_id,'')=?5 AND run_gen=?6 \
             AND COALESCE(task_kind,'') <> 'cloud_worker'",
            rusqlite::params![
                AgentDispatchStatus::WaitingHuman.as_str(),
                note,
                run.id,
                expected.as_str(),
                run.session_id,
                run.run_gen
            ],
        )? != 0)
    }

    /// Publish a relaunched worker only while the retry reservation is still
    /// ours. A supervisor may close the `spawning` row while `open` awaits;
    /// in that case this returns false and the caller kills the orphan launch.
    pub fn compare_and_set_dispatch_retry_run(
        &self,
        id: i64,
        expected: AgentDispatchStatus,
        session_id: &str,
        artifact_path: &str,
    ) -> Result<bool> {
        self.compare_and_set_dispatch_retry_run_in_epoch(
            id,
            expected,
            session_id,
            artifact_path,
            None,
        )
    }

    /// [`Self::compare_and_set_dispatch_retry_run`] by the daemon that hosts
    /// the relaunched session, recording its epoch in the same write (THE-4042).
    pub fn compare_and_set_dispatch_retry_run_in_epoch(
        &self,
        id: i64,
        expected: AgentDispatchStatus,
        session_id: &str,
        artifact_path: &str,
        daemon_epoch: Option<&str>,
    ) -> Result<bool> {
        if expected != AgentDispatchStatus::Spawning {
            return Err(anyhow::Error::new(DispatchTransitionConflict::Illegal {
                id,
                from: expected,
                to: AgentDispatchStatus::Running,
            }));
        }
        Ok(self.conn().execute(
            "UPDATE agent_dispatches SET status=?1, session_id=?2, artifact_path=?3, \
             exit_code=NULL, exited_at_ms=NULL, run_gen=run_gen+1, native_session_id=NULL, report_head_oid=NULL, \
             daemon_epoch=?6 \
             WHERE id=?4 AND status=?5",
            rusqlite::params![
                AgentDispatchStatus::Running.as_str(),
                session_id,
                artifact_path,
                id,
                expected.as_str(),
                daemon_epoch
            ],
        )? != 0)
    }

    /// Reserve an exited run for a relaunch by the process that watched it:
    /// `spawning`, with no session. Without a session a late exit event of the
    /// old worker matches nothing, and the daemon hosting the replacement can
    /// bind it (with its epoch) as it does for a first launch.
    ///
    /// Fenced on the exact `run`. A `running` row or the daemon's own park of
    /// that run is taken; a supervisor's park or verdict is not, and returns
    /// `None`. The returned reference identifies the reservation.
    pub fn reserve_dispatch_retry(
        &self,
        run: &crate::issue::DispatchRunRef,
        exit_code: Option<i64>,
        note: &str,
    ) -> Result<Option<crate::issue::DispatchRunRef>> {
        let note = crate::pipeline_report::note_text(note).map_err(|e| anyhow::anyhow!("{e}"))?;
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let changed = tx.execute(
            &format!(
                "UPDATE agent_dispatches SET status=?2, session_id=NULL, \
                 exit_code=CASE WHEN exited_at_ms IS NULL THEN ?3 ELSE exit_code END, \
                 exited_at_ms=COALESCE(exited_at_ms, ?4), \
                 note=CASE WHEN note=?1 THEN NULL ELSE note END \
                 WHERE id=?5 AND COALESCE(session_id,'')=?6 AND run_gen=?7 \
                 AND COALESCE(task_kind,'') <> 'cloud_worker' \
                 AND (status=?8 OR {DAEMON_PARK_SQL})"
            ),
            rusqlite::params![
                crate::issue::UNCLASSIFIED_EXIT_NOTE,
                AgentDispatchStatus::Spawning.as_str(),
                exit_code,
                util::now_ms(),
                run.id,
                run.session_id,
                run.run_gen,
                AgentDispatchStatus::Running.as_str(),
            ],
        )?;
        if changed == 0 {
            tx.rollback()?;
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, ?2, ?3)",
            rusqlite::params![run.id, util::now_ms(), note],
        )?;
        tx.commit()?;
        Ok(Some(crate::issue::DispatchRunRef {
            session_id: String::new(),
            ..run.clone()
        }))
    }

    /// Publish `session_id` on exactly the reservation `reserved` (from
    /// [`Self::reserve_dispatch_retry`]) and return the identity this write
    /// published. The hosting daemon may already have bound the session; its
    /// epoch, and an exit it has seen since, are kept. A daemon park of the
    /// reservation is taken back. Any other change, including a newer run that
    /// is `spawning` again, returns `None`.
    pub fn publish_dispatch_retry(
        &self,
        reserved: &crate::issue::DispatchRunRef,
        session_id: &str,
    ) -> Result<Option<crate::issue::DispatchRunRef>> {
        if session_id.is_empty() {
            return Ok(None);
        }
        let run_gen = reserved.run_gen + 1;
        let changed = self.conn().execute(
            &format!(
                "UPDATE agent_dispatches SET status=?2, session_id=?3, run_gen=?4, \
                 exit_code=CASE WHEN session_id=?3 THEN exit_code END, \
                 exited_at_ms=CASE WHEN session_id=?3 THEN exited_at_ms END, \
                 native_session_id=CASE WHEN session_id=?3 THEN native_session_id END, \
                 report_head_oid=CASE WHEN session_id=?3 THEN report_head_oid END, \
                 daemon_epoch=CASE WHEN session_id=?3 THEN daemon_epoch END, \
                 note=CASE WHEN note=?1 THEN NULL ELSE note END \
                 WHERE id=?5 AND COALESCE(task_kind,'') <> 'cloud_worker' \
                 AND ((COALESCE(session_id,'')='' AND run_gen=?6) \
                   OR (session_id=?3 AND run_gen=?4)) \
                 AND (status=?7 OR {DAEMON_PARK_SQL})"
            ),
            rusqlite::params![
                crate::issue::UNCLASSIFIED_EXIT_NOTE,
                AgentDispatchStatus::Running.as_str(),
                session_id,
                run_gen,
                reserved.id,
                reserved.run_gen,
                AgentDispatchStatus::Spawning.as_str(),
            ],
        )?;
        Ok((changed != 0).then(|| crate::issue::DispatchRunRef {
            session_id: session_id.to_string(),
            run_gen,
            ..reserved.clone()
        }))
    }

    /// Close a reservation that never published a session, giving the row back
    /// the identity of the run it was reserved from (`session_id`). `false`
    /// means another writer's status or run was preserved; its row still gets
    /// the old session back while nothing else is bound to it.
    pub fn close_dispatch_retry_reservation(
        &self,
        reserved: &crate::issue::DispatchRunRef,
        session_id: &str,
        status: AgentDispatchStatus,
        note: &str,
    ) -> Result<bool> {
        if !set_status_transition_allowed(AgentDispatchStatus::Spawning, status) {
            return Err(anyhow::Error::new(DispatchTransitionConflict::Illegal {
                id: reserved.id,
                from: AgentDispatchStatus::Spawning,
                to: status,
            }));
        }
        let note = crate::pipeline_report::note_text(note).map_err(|e| anyhow::anyhow!("{e}"))?;
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let closed = tx.execute(
            &format!(
                "UPDATE agent_dispatches SET status=?2, session_id=?3, \
                 note=CASE WHEN note=?1 THEN NULL ELSE note END \
                 WHERE id=?4 AND COALESCE(session_id,'')='' AND run_gen=?5 \
                 AND (status=?6 OR {DAEMON_PARK_SQL})"
            ),
            rusqlite::params![
                crate::issue::UNCLASSIFIED_EXIT_NOTE,
                status.as_str(),
                session_id,
                reserved.id,
                reserved.run_gen,
                AgentDispatchStatus::Spawning.as_str(),
            ],
        )? != 0;
        if closed {
            tx.execute(
                "INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, ?2, ?3)",
                rusqlite::params![reserved.id, util::now_ms(), note],
            )?;
            resolve_lane_attention(&tx, reserved.id, status)?;
        } else {
            tx.execute(
                "UPDATE agent_dispatches SET session_id=?1 \
                 WHERE id=?2 AND COALESCE(session_id,'')='' AND run_gen=?3",
                rusqlite::params![session_id, reserved.id, reserved.run_gen],
            )?;
        }
        tx.commit()?;
        Ok(closed)
    }

    /// Reserve a `running` row for a replacement launch (a quota retry),
    /// fenced on the exact run the caller observed. In one transaction the row
    /// moves to `spawning`, forgets the dead run's session and exit evidence
    /// and takes the next `run_gen`, so it reads like any reserved row whose
    /// session is not yet published: waits and result lookups find no session
    /// to follow, and an exit that races the publication is held back rather
    /// than attributed to the dead run. Returns the reservation's own run
    /// reference (empty session, the new generation) — the only fence
    /// [`Self::publish_dispatch_reserved_run`] accepts. `None` when the row
    /// moved (another run, a newer verdict, a cloud worker).
    pub fn reserve_dispatch_run_for_retry(
        &self,
        run: &crate::issue::DispatchRunRef,
        note: &str,
    ) -> Result<Option<crate::issue::DispatchRunRef>> {
        let note = crate::pipeline_report::note_text(note).map_err(|e| anyhow::anyhow!("{e}"))?;
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE agent_dispatches SET status=?1, session_id=NULL, run_gen=run_gen+1, \
             exit_code=NULL, exited_at_ms=NULL, native_session_id=NULL, report_head_oid=NULL \
             WHERE id=?2 AND status=?3 AND COALESCE(session_id,'')=?4 AND run_gen=?5 \
             AND COALESCE(task_kind,'') <> 'cloud_worker'",
            rusqlite::params![
                AgentDispatchStatus::Spawning.as_str(),
                run.id,
                AgentDispatchStatus::Running.as_str(),
                run.session_id,
                run.run_gen
            ],
        )?;
        if changed == 0 {
            tx.rollback()?;
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, ?2, ?3)",
            rusqlite::params![run.id, util::now_ms(), note],
        )?;
        tx.commit()?;
        Ok(Some(crate::issue::DispatchRunRef {
            id: run.id,
            issue_id: run.issue_id.clone(),
            session_id: String::new(),
            run_gen: run.run_gen + 1,
        }))
    }

    /// Publish a launched replacement on the reservation
    /// [`Self::reserve_dispatch_run_for_retry`] returned: `spawning` →
    /// `running` with the new session id and the next `run_gen`, only while
    /// the row still carries that reservation's generation and no session.
    /// Every other column — notably `artifact_path` — is left as it was. A row
    /// that was parked, republished or reserved again by someone else in the
    /// meantime matches nothing (`None`); on success the exact published run
    /// reference comes back, so the caller never re-reads a row another writer
    /// may have moved.
    pub fn publish_dispatch_reserved_run(
        &self,
        reserved: &crate::issue::DispatchRunRef,
        session_id: &str,
    ) -> Result<Option<crate::issue::DispatchRunRef>> {
        let changed = self.conn().execute(
            "UPDATE agent_dispatches SET status=?1, session_id=?2, run_gen=run_gen+1, \
             exit_code=NULL, exited_at_ms=NULL, native_session_id=NULL, report_head_oid=NULL \
             WHERE id=?3 AND status=?4 AND COALESCE(session_id,'')='' AND run_gen=?5 \
             AND COALESCE(task_kind,'') <> 'cloud_worker'",
            rusqlite::params![
                AgentDispatchStatus::Running.as_str(),
                session_id,
                reserved.id,
                AgentDispatchStatus::Spawning.as_str(),
                reserved.run_gen
            ],
        )?;
        Ok((changed != 0).then(|| crate::issue::DispatchRunRef {
            id: reserved.id,
            issue_id: reserved.issue_id.clone(),
            session_id: session_id.to_string(),
            run_gen: reserved.run_gen + 1,
        }))
    }

    /// Count one transport failure for this exact dispatch run generation.
    /// A duplicate observation, settled row, or moved run returns `None`
    /// without spending another attempt.
    pub fn count_dispatch_retry_attempt_run(
        &self,
        run: &crate::issue::DispatchRunRef,
        class: &str,
    ) -> Result<Option<u32>> {
        let class: String = class.chars().take(128).collect();
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE agent_dispatches SET retry_attempt=retry_attempt+1, retry_counted_gen=?1, retry_last_class=?2 \
             WHERE id=?3 AND COALESCE(session_id,'')=?4 AND run_gen=?1 \
             AND (retry_counted_gen IS NULL OR retry_counted_gen<>?1)",
            rusqlite::params![run.run_gen, class, run.id, run.session_id],
        )?;
        let count = if changed == 0 {
            None
        } else {
            let value: i64 = tx.query_row(
                "SELECT retry_attempt FROM agent_dispatches WHERE id=?1",
                [run.id],
                |row| row.get(0),
            )?;
            Some(u32::try_from(value).unwrap_or(u32::MAX))
        };
        tx.commit()?;
        Ok(count)
    }

    /// Park a retry row while preserving the durable retry decision and spent budget.
    pub fn compare_and_set_dispatch_retry_settle_run(
        &self,
        run: &crate::issue::DispatchRunRef,
        expected: AgentDispatchStatus,
        note: &str,
    ) -> Result<bool> {
        if !matches!(
            expected,
            AgentDispatchStatus::Running | AgentDispatchStatus::Spawning
        ) {
            return Err(anyhow::Error::new(DispatchTransitionConflict::Illegal {
                id: run.id,
                from: expected,
                to: AgentDispatchStatus::WaitingHuman,
            }));
        }
        let note = crate::pipeline_report::note_text(note).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(self.conn().execute(
            "UPDATE agent_dispatches SET status=?1, note=?2 \
             WHERE id=?3 AND status=?4 AND COALESCE(session_id,'')=?5 AND run_gen=?6",
            rusqlite::params![
                AgentDispatchStatus::WaitingHuman.as_str(),
                note,
                run.id,
                expected.as_str(),
                run.session_id,
                run.run_gen
            ],
        )? != 0)
    }

    /// Read the durable transport-retry count for a row.
    pub fn dispatch_retry_attempt(&self, id: i64) -> Result<Option<u32>> {
        let value = self
            .conn()
            .query_row(
                "SELECT retry_attempt FROM agent_dispatches WHERE id=?1",
                [id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        Ok(value.map(|n| u32::try_from(n).unwrap_or(u32::MAX)))
    }

    /// Store the worker's structured handoff report on a roster row — UPDATE the
    /// nullable `report` column. Errors when the row does not exist (checks
    /// with an existence query first, naming the id).
    pub fn set_dispatch_report(&self, id: i64, text: &str) -> Result<()> {
        self.set_dispatch_report_bound(id, text, None)
    }

    /// Store a report and the worktree HEAD observed when it was filed.
    pub fn set_dispatch_report_bound(
        &self,
        id: i64,
        text: &str,
        head_oid: Option<&str>,
    ) -> Result<()> {
        let text = crate::pipeline_report::report_text(text).map_err(|e| anyhow::anyhow!("{e}"))?;
        // Existence check: a silent UPDATE on a missing row is silently wrong.
        if !dispatch_exists(self.conn(), id)? {
            anyhow::bail!("roster row {id} does not exist");
        }
        self.conn().execute(
            "UPDATE agent_dispatches SET report=?1, report_head_oid=?2 WHERE id=?3",
            rusqlite::params![text, head_oid, id],
        )?;
        Ok(())
    }

    /// Store a report only if the row is still the run (`run_gen` + session)
    /// the caller observed. A republish in between (which bumps `run_gen` and
    /// clears the HEAD binding) fails with [`ReportRunChanged`] instead of
    /// letting the old run's report land on the new run.
    pub fn set_dispatch_report_for_run(
        &self,
        run: &crate::issue::DispatchRunRef,
        text: &str,
        head_oid: Option<&str>,
    ) -> Result<()> {
        let text = crate::pipeline_report::report_text(text).map_err(|e| anyhow::anyhow!("{e}"))?;
        let changed = self.conn().execute(
            "UPDATE agent_dispatches SET report=?1, report_head_oid=?2 \
             WHERE id=?3 AND run_gen=?4 AND COALESCE(session_id,'')=?5",
            rusqlite::params![text, head_oid, run.id, run.run_gen, run.session_id],
        )?;
        if changed == 0 {
            if !dispatch_exists(self.conn(), run.id)? {
                anyhow::bail!("roster row {} does not exist", run.id);
            }
            return Err(anyhow::Error::new(ReportRunChanged { id: run.id }));
        }
        Ok(())
    }

    /// Read the typed trust class (`plain` / `stage` / `legacy_held`) of a row.
    /// NULL (a pre-v110 or unclassified row) is "unknown": callers must treat
    /// it as today's behaviour, never as `plain`.
    pub fn dispatch_kind(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT dispatch_kind FROM agent_dispatches WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    /// Read the HEAD binding for the currently filed report.
    pub fn dispatch_report_head(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT report_head_oid FROM agent_dispatches WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    /// Take (or renew) the named pipeline lease for `owner`, for `ttl_secs`.
    ///
    /// Returns `Ok(())` when this owner now holds it, or `Err(current_owner)`
    /// when someone else does and their claim has not expired. Renewal by the
    /// same owner always succeeds, so a live monitor keeps its own lease by
    /// heartbeating.
    ///
    /// See [`Self::acquire_pipeline_lease_fenced`] for the generation returned
    /// by this compatibility form.
    pub fn acquire_pipeline_lease(
        &self,
        name: &str,
        owner: &str,
        ttl_secs: i64,
    ) -> Result<std::result::Result<(), String>> {
        Ok(self
            .acquire_pipeline_lease_fenced(name, owner, ttl_secs)?
            .map(|_| ()))
    }

    /// Take (or renew) a lease and return its monotonic fencing generation.
    /// A live renewal by the same owner preserves its generation; an absent,
    /// expired, or legacy generation-zero lease receives a new global value.
    /// The counter survives row release and expiry cleanup, so deleting a lease
    /// cannot make a later acquisition reuse an earlier generation.
    /// Each acquisition also deletes at most 256 expired rows, bounding cleanup
    /// work while the expiry index avoids a table scan.
    pub fn acquire_pipeline_lease_fenced(
        &self,
        name: &str,
        owner: &str,
        ttl_secs: i64,
    ) -> Result<std::result::Result<i64, String>> {
        validate_lease_text("name", name)?;
        validate_lease_text("owner", owner)?;
        if !(MIN_LEASE_TTL_SECS..=MAX_LEASE_TTL_SECS).contains(&ttl_secs) {
            return Err(anyhow::Error::new(LeaseInputError {
                field: "ttl",
                reason: "outside the admitted lease TTL range",
            }));
        }
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<std::result::Result<i64, String>> {
            // Sample after obtaining SQLite's write lock so lock contention
            // cannot consume an accepted lease's lifetime.
            let now = util::now_ms();
            let expires = ttl_secs
                .checked_mul(1000)
                .and_then(|ttl_ms| now.checked_add(ttl_ms))
                .ok_or_else(|| {
                    anyhow::Error::new(LeaseInputError {
                        field: "ttl",
                        reason: "expiry is outside the supported timestamp range",
                    })
                })?;
            let current: Option<(String, i64, i64)> = conn
                .query_row(
                    "SELECT owner, expires_at_ms, generation FROM pipeline_leases WHERE name=?1",
                    [name],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if let Some((held, expires_at_ms, _)) = current.as_ref()
                && *expires_at_ms > now
                && held.as_str() != owner
            {
                return Ok(Err(held.clone()));
            }

            // During the v123-to-canonical-key transition, a live legacy key
            // may still fence a Lead whose dispatch rows reference that key.
            // Until those claims expire, fail closed for new canonical claims
            // rather than grant a parallel lease under the new spelling.
            if crate::pipeline_identity::is_canonical_pipeline_lease_name(name) {
                let legacy_holder: Option<String> = conn
                    .query_row(
                        "SELECT owner FROM pipeline_leases \
                         WHERE expires_at_ms > ?1 AND name <> ?2 \
                         AND NOT (length(name)=109 AND substr(name,1,4)='pl1:' \
                           AND substr(name,5,64) NOT GLOB '*[^0-9a-fA-F]*' \
                           AND substr(name,69,1)=':' \
                           AND substr(name,70,40) NOT GLOB '*[^0-9a-fA-F]*') \
                         ORDER BY expires_at_ms DESC LIMIT 1",
                        rusqlite::params![now, name],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(holder) = legacy_holder {
                    return Ok(Err(holder));
                }
            }

            conn.execute(
                "DELETE FROM pipeline_leases
                 WHERE rowid IN (
                   SELECT rowid FROM pipeline_leases
                   WHERE expires_at_ms <= ?1 AND name <> ?2
                   ORDER BY expires_at_ms LIMIT 256
                 )",
                rusqlite::params![now, name],
            )?;
            if current.is_none() {
                let row_count: i64 =
                    conn.query_row("SELECT COUNT(*) FROM pipeline_leases", [], |row| row.get(0))?;
                if row_count >= MAX_PIPELINE_LEASE_ROWS {
                    anyhow::bail!(
                        "pipeline lease table is at its {MAX_PIPELINE_LEASE_ROWS}-row limit"
                    );
                }
            }
            let generation = match current {
                Some((_, expires_at_ms, generation)) if expires_at_ms > now && generation > 0 => {
                    generation
                }
                _ => {
                    let changed = conn.execute(
                        "UPDATE pipeline_lease_fence SET last_generation = last_generation + 1 WHERE id = 1",
                        [],
                    )?;
                    if changed != 1 {
                        anyhow::bail!("pipeline lease fence row is missing");
                    }
                    conn.query_row(
                        "SELECT last_generation FROM pipeline_lease_fence WHERE id = 1",
                        [],
                        |row| row.get(0),
                    )?
                }
            };
            conn.execute(
                "INSERT INTO pipeline_leases (name, owner, acquired_at_ms, expires_at_ms, generation)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(name) DO UPDATE SET
                   owner=excluded.owner,
                   acquired_at_ms=excluded.acquired_at_ms,
                   expires_at_ms=excluded.expires_at_ms,
                   generation=excluded.generation",
                rusqlite::params![name, owner, now, expires, generation],
            )?;
            Ok(Ok(generation))
        })();
        let commit = result.is_ok();
        end_immediate(conn, result, commit)
    }

    /// Return the stored generation for a lease, including an expired row.
    pub fn pipeline_lease_generation(&self, name: &str) -> Result<Option<i64>> {
        validate_lease_text("name", name)?;
        Ok(self
            .conn()
            .query_row(
                "SELECT generation FROM pipeline_leases WHERE name=?1",
                [name],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Renew a live lease only while it is still held by `owner`.
    ///
    /// The write lock covers both the identity/expiry check and the extension,
    /// so a takeover or release cannot be hidden by a late heartbeat. The inner
    /// success is the new `expires_at_ms`; refusal contains the raw row observed,
    /// or `None` when no row exists.
    pub fn renew_pipeline_lease(
        &self,
        name: &str,
        owner: &str,
        ttl_secs: i64,
    ) -> Result<std::result::Result<i64, Option<(String, i64)>>> {
        validate_lease_text("name", name)?;
        validate_lease_text("owner", owner)?;
        if !(MIN_LEASE_TTL_SECS..=MAX_LEASE_TTL_SECS).contains(&ttl_secs) {
            return Err(anyhow::Error::new(LeaseInputError {
                field: "ttl",
                reason: "outside the admitted lease TTL range",
            }));
        }
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<std::result::Result<i64, Option<(String, i64)>>> {
            let now = util::now_ms();
            let expires = ttl_secs
                .checked_mul(1000)
                .and_then(|ttl_ms| now.checked_add(ttl_ms))
                .ok_or_else(|| {
                    anyhow::Error::new(LeaseInputError {
                        field: "ttl",
                        reason: "expiry is outside the supported timestamp range",
                    })
                })?;
            let row = conn
                .query_row(
                    "SELECT owner, expires_at_ms FROM pipeline_leases WHERE name=?1",
                    [name],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()?;
            if let Some((row_owner, row_expiry)) = row {
                if row_owner == owner && row_expiry > now {
                    conn.execute(
                        "UPDATE pipeline_leases SET acquired_at_ms=?1, expires_at_ms=?2 \
                         WHERE name=?3 AND owner=?4 AND expires_at_ms=?5",
                        rusqlite::params![now, expires, name, owner, row_expiry],
                    )?;
                    return Ok(Ok(expires));
                }
                return Ok(Err(Some((row_owner, row_expiry))));
            }
            Ok(Err(None))
        })();
        let commit = result.is_ok();
        end_immediate(conn, result, commit)
    }

    /// Return the stored lease row even when it has expired.
    pub fn pipeline_lease_row(&self, name: &str) -> Result<Option<(String, i64)>> {
        validate_lease_text("name", name)?;
        Ok(self
            .conn()
            .query_row(
                "SELECT owner, expires_at_ms FROM pipeline_leases WHERE name=?1",
                [name],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?)
    }

    /// Release a lease and return the row observed before deletion.
    /// A foreign owner's row is reported but never deleted.
    pub fn release_pipeline_lease_row(
        &self,
        name: &str,
        owner: &str,
    ) -> Result<Option<(String, i64)>> {
        validate_lease_text("name", name)?;
        validate_lease_text("owner", owner)?;
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<Option<(String, i64)>> {
            let row = conn
                .query_row(
                    "SELECT owner, expires_at_ms FROM pipeline_leases WHERE name=?1",
                    [name],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()?;
            if row
                .as_ref()
                .is_some_and(|(row_owner, _)| row_owner == owner)
            {
                conn.execute(
                    "DELETE FROM pipeline_leases WHERE name=?1 AND owner=?2",
                    rusqlite::params![name, owner],
                )?;
            }
            Ok(row)
        })();
        let commit = result.is_ok();
        end_immediate(conn, result, commit)
    }

    /// Release a lease this owner holds. A no-op when someone else holds it —
    /// releasing another process's lease is never correct.
    pub fn release_pipeline_lease(&self, name: &str, owner: &str) -> Result<bool> {
        validate_lease_text("name", name)?;
        validate_lease_text("owner", owner)?;
        let n = self.conn().execute(
            "DELETE FROM pipeline_leases WHERE name=?1 AND owner=?2",
            rusqlite::params![name, owner],
        )?;
        Ok(n > 0)
    }

    /// The current holder of a lease and its remaining life in ms, if it is
    /// live. An expired lease reads as `None` — it is nobody's.
    pub fn pipeline_lease_holder(&self, name: &str) -> Result<Option<(String, i64)>> {
        validate_lease_text("name", name)?;
        let now = util::now_ms();
        // `.optional()` (not `.ok()`): "no such lease" is a legitimate answer,
        // but a genuine query failure must propagate rather than read as free.
        let row = self
            .conn()
            .query_row(
                "SELECT owner, expires_at_ms FROM pipeline_leases WHERE name=?1",
                rusqlite::params![name],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?;
        Ok(row
            .filter(|(_, exp)| *exp > now)
            .map(|(o, exp)| (o, exp - now)))
    }

    /// Atomically claim a slot and create the row, or refuse with the reason.
    ///
    /// # Why this is one call
    ///
    /// A supervisor doing `dispatch list` → decide → `dispatch put` has a
    /// read-modify-write race: two monitors (or one monitor and its own restart)
    /// both read a free stage and both insert. Running
    /// [`crate::pipeline_claim::decide`] *inside* the write transaction closes
    /// it — SQLite's write lock serializes the check with the insert, so the
    /// second caller re-reads the first caller's row and is refused.
    ///
    /// `allow_duplicate` is the auditable de-duplication override: it records
    /// the operator's non-empty reason as the row's first note. It never
    /// bypasses the stage capacity budget.
    pub fn claim_dispatch(
        &self,
        new: crate::issue::NewDispatch<'_>,
        limit: u32,
        allow_duplicate: Option<&str>,
    ) -> Result<std::result::Result<i64, crate::pipeline_claim::ClaimDecision>> {
        match self.claim_dispatch_admitted(new, limit, allow_duplicate, None, None)? {
            Ok(id) => Ok(Ok(id)),
            Err(DispatchAdmissionDecision::Claim(d)) => Ok(Err(d)),
            Err(DispatchAdmissionDecision::ScopeRefused(s)) => anyhow::bail!(s),
            Err(DispatchAdmissionDecision::RetryScopeSnapshot { row, path }) => {
                anyhow::bail!("scope snapshot changed at row {row} ({path}); retry admission")
            }
        }
    }

    /// Admit a chunk-bearing row against pre-read scope facts while holding
    /// the same write transaction that rechecks capacity, duplicates and the
    /// roster and inserts the row.
    pub fn claim_dispatch_admitted(
        &self,
        new: crate::issue::NewDispatch<'_>,
        limit: u32,
        allow_duplicate: Option<&str>,
        prepared: Option<&crate::pipeline_chunk::PreparedChunkAdmission>,
        allow_scope: Option<&str>,
    ) -> Result<std::result::Result<i64, DispatchAdmissionDecision>> {
        self.claim_dispatch_admitted_led(
            new,
            limit,
            allow_duplicate,
            prepared,
            allow_scope,
            LeadProof::Unbound,
        )
    }

    pub fn claim_dispatch_admitted_led(
        &self,
        new: crate::issue::NewDispatch<'_>,
        limit: u32,
        allow_duplicate: Option<&str>,
        prepared: Option<&crate::pipeline_chunk::PreparedChunkAdmission>,
        allow_scope: Option<&str>,
        proof: LeadProof<'_>,
    ) -> Result<std::result::Result<i64, DispatchAdmissionDecision>> {
        use crate::pipeline_claim::{ClaimRequest, decide_allowing_duplicate};
        let allow_duplicate = allow_duplicate.map(str::trim);
        if allow_duplicate.is_some_and(str::is_empty) {
            anyhow::bail!("--allow-duplicate requires a non-empty reason");
        }
        let allow_scope = allow_scope.map(str::trim);
        if allow_scope.is_some_and(str::is_empty) {
            anyhow::bail!("--force requires a non-empty reason when used with --chunk");
        }
        if allow_scope.is_some() && new.chunk_path.is_none() {
            anyhow::bail!("a scope override requires --chunk");
        }
        // IMMEDIATE: take the write lock up front so the read below cannot be
        // interleaved with another claimant's insert.
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<std::result::Result<i64, DispatchAdmissionDecision>> {
            let bound = active_bound_leases(conn, new.issue_id)?;
            let audit_note = lead_check(conn, &bound, proof, util::now_ms())?;
            let mut existing_issue_ids = self.pipeline_issue_spellings()?;
            let rows = self.admission_rows_with_spellings(
                new.issue_id,
                new.worktree_path,
                &existing_issue_ids,
            )?;
            if let Some(parent_id) = new.parent_id
                && let Some(parent_issue) = conn
                    .query_row(
                        "SELECT issue_id FROM agent_dispatches WHERE id=?1",
                        [parent_id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
            {
                existing_issue_ids.push(parent_issue);
            }
            let issue_id =
                crate::pipeline_identity::admission_issue_id(new.issue_id, &existing_issue_ids)
                    .map_err(|error| anyhow::anyhow!(error))?;
            let new = crate::issue::NewDispatch {
                issue_id: &issue_id,
                ..new
            };
            let req = ClaimRequest {
                issue_id: issue_id.clone(),
                stage: new.stage.unwrap_or_default().to_string(),
                worktree_path: new.worktree_path.to_string(),
                artifact_path: new.artifact_path.map(str::to_string),
                chunk_path: new.chunk_path.map(str::to_string),
            };
            if let Some(parent_id) = new.parent_id {
                self.validate_parent_edge(parent_id, new.issue_id)?;
            }
            if new.chunk_path.is_some() {
                let Some(prepared) = prepared else {
                    return Ok(Err(DispatchAdmissionDecision::ScopeRefused(
                        "chunk scope was not prepared before admission".into(),
                    )));
                };
                if prepared.path != new.chunk_path.unwrap_or_default() {
                    return Ok(Err(DispatchAdmissionDecision::ScopeRefused(
                        "prepared chunk scope does not match the claimed chunk path".into(),
                    )));
                }
                if allow_scope.is_none() {
                    let sibling_ids = rows
                        .iter()
                        .filter(|row| {
                            crate::pipeline_identity::same_issue(&row.issue_id, new.issue_id)
                                && row.worktree_path == new.worktree_path
                                && row
                                    .chunk_path
                                    .as_deref()
                                    .is_some_and(|path| !path.trim().is_empty())
                                && row.status.is_active()
                        })
                        .map(|row| row.id)
                        .collect::<Vec<_>>();
                    let chunk_scopes = active_chunk_scopes(conn, &sibling_ids)?;
                    let mut active = Vec::new();
                    let mut snapshot_rows = std::collections::HashSet::new();
                    let mut after_candidates = Vec::new();
                    for row in &rows {
                        if !crate::pipeline_identity::same_issue(&row.issue_id, new.issue_id)
                            || row.worktree_path != new.worktree_path
                        {
                            continue;
                        }
                        let Some(path) = row.chunk_path.as_deref().filter(|p| !p.trim().is_empty())
                        else {
                            continue;
                        };
                        if row.stage.as_deref() == new.stage
                            && after_evidence_issue_alias_is_unambiguous(
                                new.issue_id,
                                &row.issue_id,
                                &existing_issue_ids,
                            )
                        {
                            after_candidates.push(crate::pipeline_chunk::AfterCandidate {
                                row: row.id,
                                path: path.to_string(),
                                status: row.status,
                            });
                        }
                        let path = path.trim();
                        let name = std::path::Path::new(path)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string();
                        if !row.status.is_active() {
                            continue;
                        }
                        let files = if let Some(raw) = chunk_scopes.get(&row.id) {
                            snapshot_rows.insert(row.id);
                            decode_chunk_scope(raw).map_err(|e| {
                                anyhow::anyhow!(
                                    "active sibling row {} has a corrupt admitted chunk scope: {e}",
                                    row.id
                                )
                            })?
                        } else {
                            return Ok(Err(DispatchAdmissionDecision::ScopeRefused(format!(
                                "active sibling row {} ({path}) has no admitted scope snapshot, so its ownership is unknown; close it with `thegn dispatch set-status {} abandoned` (or `failed`), or override with `thegn dispatch claim … --allow-scope-overlap <REASON>` / `thegn dispatch put … --force --force-reason <REASON>`",
                                row.id, row.id
                            ))));
                        };
                        active.push(crate::pipeline_chunk::ActiveScope {
                            row: row.id,
                            name,
                            files,
                        });
                    }
                    let after = crate::pipeline_chunk::after_index(&after_candidates);
                    let verdict =
                        crate::pipeline_chunk::verdict(&prepared.scope, &active, &after.done);
                    let mut reasons = Vec::new();
                    let new_stem = std::path::Path::new(&prepared.path)
                        .file_stem()
                        .and_then(|stem| stem.to_str());
                    for reference in &prepared.scope.after {
                        if reference == &prepared.path
                            || new_stem.is_some_and(|stem| reference == stem)
                        {
                            reasons.push(format!(
                                "after {reference} refers to the claimed chunk itself"
                            ));
                        }
                    }
                    match verdict {
                        crate::pipeline_chunk::ScopeVerdict::Conflict { overlaps } => {
                            for (i, pairs) in overlaps {
                                let sibling = &active[i];
                                for (mine, theirs) in pairs {
                                    reasons.push(format!(
                                        "{} vs {}: {mine} collides with {theirs} (active row {}{})",
                                        prepared.path,
                                        sibling.name,
                                        sibling.row,
                                        if snapshot_rows.contains(&sibling.row) {
                                            "; admitted scope snapshot"
                                        } else {
                                            ""
                                        }
                                    ));
                                }
                            }
                        }
                        crate::pipeline_chunk::ScopeVerdict::Unknown(error) => {
                            reasons.push(format!(
                                "chunk scope overlap could not be proven within budget: {error:?}"
                            ));
                        }
                        _ => {}
                    }
                    for name in
                        crate::pipeline_chunk::after_unmet(&prepared.scope.after, &after.done)
                    {
                        if let Some(candidates) = after.ambiguous.get(&name) {
                            let rows_and_paths = candidates
                                .iter()
                                .map(|(row, path)| format!("{row} ({path})"))
                                .collect::<Vec<_>>()
                                .join(", ");
                            reasons.push(format!(
                                "after {name} is ambiguous: rows {rows_and_paths} share that chunk name in stage {}",
                                new.stage.unwrap_or("")
                            ));
                        } else if let Some((row, status)) = after.governing.get(&name) {
                            reasons.push(format!(
                                "after {name} is not done (row {row}: {})",
                                status.as_str()
                            ));
                        } else {
                            reasons.push(format!(
                                "after {name} is not done (no {} dispatch row for it)",
                                new.stage.unwrap_or("")
                            ));
                        }
                    }
                    if !reasons.is_empty() {
                        return Ok(Err(DispatchAdmissionDecision::ScopeRefused(format!(
                            "chunk scope gate refused {}:\n  - {}",
                            prepared.path,
                            reasons.join("\n  - ")
                        ))));
                    }
                }
            }
            let decision = decide_allowing_duplicate(&rows, &req, limit, allow_duplicate.is_some());
            if !decision.granted() {
                return Ok(Err(DispatchAdmissionDecision::Claim(decision)));
            }
            let id = self.put_agent_dispatch(new)?;
            store_dispatch_lead_proof(conn, id, proof)?;
            if let Some(audit) = audit_note {
                let audit = crate::pipeline_report::note_text(&audit)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                self.append_dispatch_note(id, &audit)?;
            }
            if let Some(stage) = new.stage
                && new.artifact_path.is_none()
            {
                let artifact = crate::pipeline_run::artifact_path(new.issue_id, stage, id);
                conn.execute(
                    "UPDATE agent_dispatches SET artifact_path=?1 WHERE id=?2",
                    rusqlite::params![artifact, id],
                )?;
            }
            if let Some(prepared) = prepared {
                let snapshot = encode_chunk_scope(&prepared.scope.files)?;
                conn.execute(
                    "UPDATE agent_dispatches SET chunk_scope=?1 WHERE id=?2",
                    rusqlite::params![snapshot, id],
                )?;
            }
            // The override's audit trail is written INSIDE the transaction,
            // so an authorized duplicate and the record of who authorized it
            // commit together. A duplicate row with no note would be
            // indistinguishable from a runaway one — exactly the ambiguity
            // this whole change exists to remove — so it must not be
            // best-effort.
            if let Some(why) = allow_duplicate {
                self.append_dispatch_note(
                    id,
                    &format!("duplicate dispatch explicitly authorized: {why}"),
                )?;
            }
            if let Some(why) = allow_scope {
                self.append_dispatch_note(
                    id,
                    &format!("chunk scope override explicitly authorized: {why}"),
                )?;
            }
            Ok(Ok(id))
        })();
        // Nothing was written on a refusal, but the transaction still has to
        // be released or the next writer blocks on it.
        let commit = matches!(result, Ok(Ok(_)));
        end_immediate(conn, result, commit)
    }

    /// Reconcile a resume source and claim its finisher in one write
    /// transaction. The source status read by the caller is guarded under the
    /// same lock. If admission is refused, the source reconciliation is rolled
    /// back; if another supervisor changed the source, that verdict is
    /// preserved and no finisher is inserted. A spawning or running source
    /// must carry an exit stamp under the lock too: a run relaunched after the
    /// caller's preflight is refused with
    /// [`ResumeDispatchConflict::SourceRunLive`].
    pub fn claim_resume_dispatch(
        &self,
        source_id: i64,
        expected_source_status: AgentDispatchStatus,
        new: crate::issue::NewDispatch<'_>,
        limit: u32,
    ) -> Result<std::result::Result<i64, crate::pipeline_claim::ClaimDecision>> {
        self.claim_resume_dispatch_led(
            source_id,
            expected_source_status,
            new,
            limit,
            LeadProof::Unbound,
        )
    }

    /// Reconcile a resume source and claim its finisher under the presented
    /// Lead lease in one write transaction.
    pub fn claim_resume_dispatch_led(
        &self,
        source_id: i64,
        expected_source_status: AgentDispatchStatus,
        new: crate::issue::NewDispatch<'_>,
        limit: u32,
        proof: LeadProof<'_>,
    ) -> Result<std::result::Result<i64, crate::pipeline_claim::ClaimDecision>> {
        use crate::pipeline_claim::{ClaimRequest, decide};
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result =
            (|| -> Result<std::result::Result<i64, crate::pipeline_claim::ClaimDecision>> {
                let source_lease: Option<String> = conn
                    .query_row(
                        "SELECT lead_lease FROM agent_dispatches WHERE id=?1",
                        [source_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| anyhow::anyhow!("dispatch {source_id} disappeared"))?;
                let mut bound = active_bound_leases(conn, new.issue_id)?;
                if let Some(lease) = source_lease
                    && !bound.contains(&lease)
                {
                    bound.push(lease);
                }
                let audit_note = lead_check(conn, &bound, proof, util::now_ms())?;
                let (stored, source_scope, source_issue, source_exited) = conn
                    .query_row(
                        "SELECT status, chunk_scope, issue_id, \
                         (exit_code IS NOT NULL OR exited_at_ms IS NOT NULL) \
                         FROM agent_dispatches WHERE id=?1",
                        [source_id],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, Option<String>>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, bool>(3)?,
                            ))
                        },
                    )
                    .optional()?
                    .ok_or_else(|| anyhow::anyhow!("dispatch {source_id} disappeared"))?;
                let current = AgentDispatchStatus::parse(&stored);
                if current != expected_source_status {
                    return Err(anyhow::Error::new(
                        ResumeDispatchConflict::SourceStatusChanged {
                            source_id,
                            expected: expected_source_status,
                            actual: current,
                        },
                    ));
                }
                // The caller's preflight saw an exit stamp, but a retry-park
                // and republish in the gap keeps the status while clearing the
                // exit pair. Re-check under the lock so a relaunched live run
                // is never failed out from under its worker.
                if matches!(
                    current,
                    AgentDispatchStatus::Spawning | AgentDispatchStatus::Running
                ) && !source_exited
                {
                    return Err(anyhow::Error::new(ResumeDispatchConflict::SourceRunLive {
                        source_id,
                        status: current,
                    }));
                }
                // The source is the finisher's natural parent and is being superseded by this
                // claim, so it is exempt; any other parent gets the same check as put/claim.
                if let Some(parent) = new.parent_id
                    && parent != source_id
                {
                    self.validate_parent_edge(parent, new.issue_id)?;
                }
                if current.is_active() {
                    let changed = conn.execute(
                        "UPDATE agent_dispatches SET status=?1 WHERE id=?2 AND status=?3",
                        rusqlite::params![
                            AgentDispatchStatus::Failed.as_str(),
                            source_id,
                            current.as_str()
                        ],
                    )?;
                    if changed == 0 {
                        return Err(anyhow::Error::new(
                            ResumeDispatchConflict::SourceUpdateLost {
                                source_id,
                                expected: expected_source_status,
                            },
                        ));
                    }
                    self.append_dispatch_note(source_id, SUPERSEDED_DISPATCH_NOTE)?;
                }

                let mut existing_issue_ids = self.pipeline_issue_spellings()?;
                let rows = self.admission_rows_with_spellings(
                    new.issue_id,
                    new.worktree_path,
                    &existing_issue_ids,
                )?;
                existing_issue_ids.push(source_issue);
                let issue_id =
                    crate::pipeline_identity::admission_issue_id(new.issue_id, &existing_issue_ids)
                        .map_err(|error| anyhow::anyhow!(error))?;
                let new = crate::issue::NewDispatch {
                    issue_id: &issue_id,
                    ..new
                };
                let req = ClaimRequest {
                    issue_id: issue_id.clone(),
                    stage: new.stage.unwrap_or_default().to_string(),
                    worktree_path: new.worktree_path.to_string(),
                    artifact_path: new.artifact_path.map(str::to_string),
                    chunk_path: new.chunk_path.map(str::to_string),
                };
                let decision = decide(&rows, &req, limit);
                if !decision.granted() {
                    return Ok(Err(decision));
                }
                let finisher = self.put_agent_dispatch(new)?;
                store_dispatch_lead_proof(conn, finisher, proof)?;
                if let Some(audit) = audit_note {
                    let audit = crate::pipeline_report::note_text(&audit)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    self.append_dispatch_note(finisher, &audit)?;
                }
                if let Some(stage) = new.stage
                    && new.artifact_path.is_none()
                {
                    let artifact =
                        crate::pipeline_run::artifact_path(new.issue_id, stage, finisher);
                    conn.execute(
                        "UPDATE agent_dispatches SET artifact_path=?1 WHERE id=?2",
                        rusqlite::params![artifact, finisher],
                    )?;
                }
                if let Some(snapshot) = source_scope {
                    conn.execute(
                        "UPDATE agent_dispatches SET chunk_scope=?1 WHERE id=?2",
                        rusqlite::params![snapshot, finisher],
                    )?;
                }
                Ok(Ok(finisher))
            })();
        // This rollback is material on policy refusal: it restores an
        // active source rather than consuming it without a finisher.
        let commit = matches!(result, Ok(Ok(_)));
        end_immediate(conn, result, commit)
    }

    /// The row's current run identity — session and launch generation — for a
    /// caller that already knows the row id and must stamp exactly the run it
    /// observed. `None` when the row does not exist.
    pub fn dispatch_run_ref(&self, id: i64) -> Result<Option<crate::issue::DispatchRunRef>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT id, issue_id, COALESCE(session_id,''), run_gen \
                 FROM agent_dispatches WHERE id=?1",
                [id],
                |r| {
                    Ok(crate::issue::DispatchRunRef {
                        id: r.get(0)?,
                        issue_id: r.get(1)?,
                        session_id: r.get(2)?,
                        run_gen: r.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// Run identity of every `running` row in one read, for a batch caller
    /// (the daemon reaper) that would otherwise issue one query per row.
    pub fn running_dispatch_run_refs(&self) -> Result<Vec<crate::issue::DispatchRunRef>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, issue_id, COALESCE(session_id,''), run_gen \
             FROM agent_dispatches WHERE status=?1 \
               AND COALESCE(task_kind,'') <> 'cloud_worker'",
        )?;
        let rows = stmt.query_map([AgentDispatchStatus::Running.as_str()], |r| {
            Ok(crate::issue::DispatchRunRef {
                id: r.get(0)?,
                issue_id: r.get(1)?,
                session_id: r.get(2)?,
                run_gen: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Run identity and last-status timestamp of every `spawning` row whose
    /// last status write is older than `cutoff_ms` (v73
    /// `status_changed_at_ms`, falling back to creation time for rows that
    /// predate the column). Candidates only: the reaper rechecks the timestamp
    /// and fences each park on the exact run.
    pub fn spawning_run_refs(
        &self,
        cutoff_ms: i64,
    ) -> Result<Vec<(crate::issue::DispatchRunRef, i64)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, issue_id, COALESCE(session_id,''), run_gen, \
                    COALESCE(status_changed_at_ms, dispatched_at_ms) \
             FROM agent_dispatches \
             WHERE status=?1 AND COALESCE(task_kind,'') <> 'cloud_worker' \
               AND COALESCE(status_changed_at_ms, dispatched_at_ms) < ?2",
        )?;
        let rows = stmt.query(rusqlite::params![
            AgentDispatchStatus::Spawning.as_str(),
            cutoff_ms
        ])?;
        // One bad row must not keep every other abandoned launch in its slot.
        crate::db_workspace::collect_decodable("spawning_run_refs", rows, |r| {
            Ok((
                crate::issue::DispatchRunRef {
                    id: r.get(0)?,
                    issue_id: r.get(1)?,
                    session_id: r.get(2)?,
                    run_gen: r.get(3)?,
                },
                r.get(4)?,
            ))
        })
    }

    /// Record the harness-native conversation id of the run `run` identifies.
    /// One CAS on `(id, session_id, run_gen)`: a replaced run matches nothing,
    /// so a stale writer can never attach an id to a newer generation. An id
    /// is written once per run; a second, different write is refused.
    pub fn set_dispatch_native_session(
        &self,
        run: &crate::issue::DispatchRunRef,
        native_session_id: &str,
    ) -> Result<bool> {
        self.record_dispatch_launch(run, native_session_id, None, None)
    }

    /// [`Self::set_dispatch_native_session`] plus the names of the backend and
    /// execution env the run was launched with (THE-4640). All three are one
    /// write, so the names never outlive the native id they describe.
    pub fn record_dispatch_launch(
        &self,
        run: &crate::issue::DispatchRunRef,
        native_session_id: &str,
        backend: Option<&str>,
        env: Option<&str>,
    ) -> Result<bool> {
        if native_session_id.is_empty() {
            return Ok(false);
        }
        Ok(self.conn().execute(
            "UPDATE agent_dispatches SET native_session_id=?1, launch_backend=?5, launch_env=?6 \
             WHERE id=?2 AND COALESCE(session_id,'')=?3 AND run_gen=?4 \
               AND native_session_id IS NULL",
            rusqlite::params![
                native_session_id,
                run.id,
                run.session_id,
                run.run_gen,
                backend,
                env
            ],
        )? != 0)
    }

    /// The native session id of exactly the run `run` identifies, or `None`
    /// when unrecorded or the row has since moved to another run.
    pub fn dispatch_native_session(
        &self,
        run: &crate::issue::DispatchRunRef,
    ) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT native_session_id FROM agent_dispatches \
                 WHERE id=?1 AND COALESCE(session_id,'')=?2 AND run_gen=?3",
                rusqlite::params![run.id, run.session_id, run.run_gen],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Stamp a run's worker exit (v63, fenced by v71): the exit code, if it was
    /// reaped, and when.
    ///
    /// One CAS on (row, session, `run_gen`, not-yet-exited). First writer wins
    /// for one run, so the daemon event observer and the adopted-pane drain can
    /// both see the same exit without moving its time or changing its code
    /// ([`ExitStamp::AlreadyStamped`](crate::issue::ExitStamp::AlreadyStamped)).
    /// A retry publishes a new session and bumps `run_gen` in the same UPDATE
    /// that clears the exit pair, so a late exit from the replaced run matches
    /// nothing ([`Stale`](crate::issue::ExitStamp::Stale)) instead of closing
    /// the live one. The follow-up read only classifies a miss; it never writes.
    ///
    /// This is the write that makes `running` mean something: without it a
    /// supervisor cannot tell a live worker from one that exited into a row
    /// nobody closed, and counts the latter as free capacity.
    pub fn stamp_dispatch_exit(
        &self,
        run: &crate::issue::DispatchRunRef,
        exit_code: Option<i64>,
    ) -> Result<crate::issue::ExitStamp> {
        use crate::issue::ExitStamp;
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE agent_dispatches SET exit_code=?1, exited_at_ms=?2 \
             WHERE id=?3 AND COALESCE(session_id,'')=?4 AND run_gen=?5 \
             AND exited_at_ms IS NULL",
            rusqlite::params![
                exit_code,
                util::now_ms(),
                run.id,
                run.session_id,
                run.run_gen
            ],
        )?;
        if changed != 0 {
            return Ok(ExitStamp::Stamped);
        }
        let current = conn
            .query_row(
                "SELECT COALESCE(session_id,''), run_gen, exited_at_ms IS NOT NULL \
                 FROM agent_dispatches WHERE id=?1",
                [run.id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, bool>(2)?,
                    ))
                },
            )
            .optional()?;
        Ok(match current {
            None => ExitStamp::Missing,
            Some((session, generation, true))
                if session == run.session_id && generation == run.run_gen =>
            {
                ExitStamp::AlreadyStamped
            }
            Some(_) => ExitStamp::Stale,
        })
    }

    /// Worktrees carrying at least one active dispatch row.
    ///
    /// The disk reclaimer's unverified-work guard: such a worktree has work no
    /// supervisor has closed, so its `target/` must survive even though nothing
    /// is running in it. Parked rows are included deliberately: liveness here
    /// is the redispatch/work-preservation predicate, not stage slot capacity.
    /// Every stored status goes through the typed
    /// [`crate::issue::AgentDispatchStatus::parse`] and `is_active` predicate so
    /// whitespace-padded active statuses keep their worktree exempt.
    pub fn worktrees_with_active_dispatch(&self) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT DISTINCT worktree_path, status FROM agent_dispatches")?;
        let mut rows = stmt.query([])?;
        let mut out: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        while let Some(r) = rows.next()? {
            let path: String = r.get(0)?;
            let status = crate::issue::AgentDispatchStatus::parse(&r.get::<_, String>(1)?);
            if status.is_active() && seen.insert(path.clone()) {
                out.push(path);
            }
        }
        Ok(out)
    }

    /// Append an internal audit note and return its id, preserving the
    /// transaction-safe, reserved lane used by dispatch admission.
    pub fn append_dispatch_note(&self, id: i64, text: &str) -> Result<i64> {
        let text = crate::pipeline_report::note_text(text).map_err(|e| anyhow::anyhow!("{e}"))?;
        if !dispatch_exists(self.conn(), id)? {
            anyhow::bail!("roster row {id} does not exist");
        }
        Ok(self.insert_dispatch_note(id, text, util::now_ms())?.id)
    }

    /// Append a progress note to a row's queue — INSERT into
    /// `agent_dispatch_notes`. Returns the inserted note without rescanning
    /// the row's history. Enforces THE-243's worker/CLI per-row quota in the
    /// same IMMEDIATE transaction as the insert.
    pub fn append_dispatch_note_record(&self, id: i64, text: &str) -> Result<DispatchNote> {
        self.append_note_with_limits(id, text, util::now_ms(), NoteLimits::DEFAULT)
    }

    /// [`Self::append_dispatch_note_record`] with an explicit clock and limits
    /// (the seam tests use to disable or step the per-minute rate ceiling).
    fn append_note_with_limits(
        &self,
        id: i64,
        text: &str,
        now: i64,
        limits: NoteLimits,
    ) -> Result<DispatchNote> {
        let text = crate::pipeline_report::note_text(text).map_err(|e| anyhow::anyhow!("{e}"))?;
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<DispatchNote> {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_dispatches WHERE id=?1)",
                [id],
                |row| row.get(0),
            )?;
            if !exists {
                anyhow::bail!("roster row {id} does not exist");
            }
            let (count, bytes): (i64, i64) = conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(text AS BLOB))), 0) \
                 FROM agent_dispatch_notes WHERE dispatch_id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let notes = usize::try_from(count).unwrap_or(usize::MAX);
            let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
            let new_len = u64::try_from(text.len()).unwrap_or(u64::MAX);
            if notes >= crate::pipeline_report::NOTE_MAX_PER_ROW {
                return Err(anyhow::Error::new(DispatchNoteQuotaExceeded {
                    dispatch_id: id,
                    kind: NoteQuotaKind::Count,
                    notes,
                    bytes,
                    retry_after_ms: 0,
                }));
            }
            if bytes.saturating_add(new_len) > crate::pipeline_report::NOTE_MAX_BYTES_PER_ROW as u64
            {
                return Err(anyhow::Error::new(DispatchNoteQuotaExceeded {
                    dispatch_id: id,
                    kind: NoteQuotaKind::Bytes,
                    notes,
                    bytes,
                    retry_after_ms: 0,
                }));
            }
            let (recent, oldest): (i64, Option<i64>) = conn.query_row(
                "SELECT COUNT(*), MIN(created_at_ms) FROM agent_dispatch_notes \
                 WHERE dispatch_id=?1 AND created_at_ms > ?2",
                rusqlite::params![id, now.saturating_sub(NOTE_RATE_WINDOW_MS)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let recent = usize::try_from(recent).unwrap_or(usize::MAX);
            if recent >= limits.max_per_minute {
                let retry_after_ms = oldest.map_or(0, |min| {
                    u64::try_from(min.saturating_add(NOTE_RATE_WINDOW_MS).saturating_sub(now))
                        .unwrap_or(0)
                });
                return Err(anyhow::Error::new(DispatchNoteQuotaExceeded {
                    dispatch_id: id,
                    kind: NoteQuotaKind::Rate,
                    notes: recent,
                    bytes,
                    retry_after_ms,
                }));
            }
            self.insert_dispatch_note(id, text, now)
        })();
        let commit = result.is_ok();
        end_immediate(conn, result, commit)
    }

    fn insert_dispatch_note(&self, id: i64, text: String, now: i64) -> Result<DispatchNote> {
        self.conn().execute(
            "INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, ?2, ?3)",
            rusqlite::params![id, now, text],
        )?;
        Ok(DispatchNote {
            id: self.conn().last_insert_rowid(),
            dispatch_id: id,
            created_at_ms: now,
            text,
        })
    }

    /// Count matching notes in SQL without materializing their text.
    pub fn dispatch_note_count(&self, id: i64, since_ms: Option<i64>) -> Result<usize> {
        let count: i64 = if let Some(since) = since_ms {
            self.conn().query_row(
                DISPATCH_NOTE_COUNT_SINCE_SQL,
                rusqlite::params![id, since],
                |row| row.get(0),
            )?
        } else {
            self.conn()
                .query_row(DISPATCH_NOTE_COUNT_SQL, [id], |row| row.get(0))?
        };
        Ok(usize::try_from(count).unwrap_or(usize::MAX))
    }

    /// Fetch at most `limit` newest notes, returned oldest-first for callers.
    pub fn newest_dispatch_notes(
        &self,
        id: i64,
        since_ms: Option<i64>,
        limit: usize,
    ) -> Result<Vec<DispatchNote>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let cap = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut notes = if let Some(since) = since_ms {
            let mut stmt = self.conn().prepare(NEWEST_DISPATCH_NOTES_SINCE_SQL)?;
            stmt.query_map(rusqlite::params![id, since, cap], map_note)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let mut stmt = self.conn().prepare(NEWEST_DISPATCH_NOTES_SQL)?;
            stmt.query_map(rusqlite::params![id, cap], map_note)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        notes.reverse();
        Ok(notes)
    }

    /// Read the progress queue for one dispatch row, newest last.
    /// `since_ms` filters `created_at_ms > since`; `limit` caps (0 = no cap).
    pub fn dispatch_notes(
        &self,
        id: i64,
        since_ms: Option<i64>,
        limit: usize,
    ) -> Result<Vec<DispatchNote>> {
        let cap = if limit == 0 { i64::MAX } else { limit as i64 };
        if let Some(since) = since_ms {
            let mut stmt = self.conn().prepare(
                "SELECT id, dispatch_id, created_at_ms, text \
                 FROM agent_dispatch_notes \
                 WHERE dispatch_id=?1 AND created_at_ms > ?2 \
                 ORDER BY created_at_ms ASC, id ASC LIMIT ?3",
            )?;
            Ok(stmt
                .query_map(rusqlite::params![id, since, cap], map_note)?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        } else {
            let mut stmt = self.conn().prepare(
                "SELECT id, dispatch_id, created_at_ms, text \
                 FROM agent_dispatch_notes \
                 WHERE dispatch_id=?1 \
                 ORDER BY created_at_ms ASC, id ASC LIMIT ?2",
            )?;
            Ok(stmt
                .query_map(rusqlite::params![id, cap], map_note)?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        }
    }
}

fn active_bound_leases(conn: &rusqlite::Connection, issue_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT issue_id, lead_lease FROM agent_dispatches WHERE lead_lease IS NOT NULL AND status IN (?1,?2,?3,?4,?5) ORDER BY id")?;
    let bound = stmt
        .query_map(
            rusqlite::params![
                AgentDispatchStatus::Queued.as_str(),
                AgentDispatchStatus::Spawning.as_str(),
                AgentDispatchStatus::Running.as_str(),
                AgentDispatchStatus::WaitingHuman.as_str(),
                AgentDispatchStatus::PrOpen.as_str()
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut leases = Vec::new();
    for (row_issue, lease) in bound {
        if crate::pipeline_identity::same_issue(&row_issue, issue_id) && !leases.contains(&lease) {
            leases.push(lease);
        }
    }
    Ok(leases)
}

/// Validate a Lead proof against the active lease bindings for an issue. Queue
/// enrollment uses this inside its own `BEGIN IMMEDIATE` transaction so a
/// lease change cannot race the queue write.
pub(crate) fn validate_issue_lead_proof(
    conn: &rusqlite::Connection,
    issue_id: &str,
    worktree: &str,
    proof: LeadProof<'_>,
) -> Result<()> {
    if !matches!(proof, LeadProof::Fenced { .. }) {
        anyhow::bail!("merge enrollment requires a generation-fenced Lead proof");
    }
    let mut stmt = conn.prepare(
        "SELECT issue_id FROM agent_dispatches WHERE worktree_path=?1 \
         AND status IN (?2,?3,?4,?5,?6)",
    )?;
    let lane_issues = stmt
        .query_map(
            rusqlite::params![
                worktree,
                AgentDispatchStatus::Queued.as_str(),
                AgentDispatchStatus::Spawning.as_str(),
                AgentDispatchStatus::Running.as_str(),
                AgentDispatchStatus::WaitingHuman.as_str(),
                AgentDispatchStatus::PrOpen.as_str()
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    anyhow::ensure!(
        lane_issues
            .iter()
            .any(|lane_issue| crate::pipeline_identity::same_issue(lane_issue, issue_id)),
        "merge enrollment worktree is not an active lane for issue {issue_id}"
    );
    let bound = active_bound_leases(conn, issue_id)?;
    lead_check(conn, &bound, proof, util::now_ms())?;
    Ok(())
}

fn map_note(r: &rusqlite::Row<'_>) -> rusqlite::Result<DispatchNote> {
    Ok(DispatchNote {
        id: r.get(0)?,
        dispatch_id: r.get(1)?,
        created_at_ms: r.get(2)?,
        text: r.get(3)?,
    })
}

/// A worker/CLI dispatch row has reached one of its progress-note ceilings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchNoteQuotaExceeded {
    pub dispatch_id: i64,
    pub kind: NoteQuotaKind,
    pub notes: usize,
    pub bytes: u64,
    /// Milliseconds until a slot frees up (`Rate` only; 0 for Count/Bytes).
    pub retry_after_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteQuotaKind {
    Count,
    Bytes,
    Rate,
}

/// Width of the sliding window the per-row note write-rate ceiling uses.
const NOTE_RATE_WINDOW_MS: i64 = 60_000;

/// Tunable worker/CLI note limits (rate only; count/bytes are fixed consts).
#[derive(Debug, Clone, Copy)]
struct NoteLimits {
    max_per_minute: usize,
}

impl NoteLimits {
    const DEFAULT: Self = Self {
        max_per_minute: crate::pipeline_report::NOTE_MAX_PER_MINUTE,
    };
}

impl std::fmt::Display for DispatchNoteQuotaExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.kind == NoteQuotaKind::Rate {
            return write!(
                f,
                "dispatch {}: note rate limit reached ({} notes in the last minute); retry in {}s",
                self.dispatch_id,
                self.notes,
                self.retry_after_ms.div_ceil(1000),
            );
        }
        write!(
            f,
            "dispatch {} note quota reached ({} notes, {} bytes; max {} notes / {} MiB): put a summary in `thegn dispatch report` instead",
            self.dispatch_id,
            self.notes,
            self.bytes,
            crate::pipeline_report::NOTE_MAX_PER_ROW,
            crate::pipeline_report::NOTE_MAX_BYTES_PER_ROW / (1024 * 1024),
        )
    }
}

impl std::error::Error for DispatchNoteQuotaExceeded {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::issue::ExitStamp;
    use crate::store::NotificationStore;
    use crate::store::WorktreeAuxStore as _;

    /// Stamp the row's current run as exited, as the supervisor does when a
    /// worker ends: a running source is a resume point only once it exited.
    fn stamp_exited(db: &Db, id: i64) {
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        assert_eq!(
            db.stamp_dispatch_exit(&run, Some(1)).unwrap(),
            ExitStamp::Stamped
        );
    }

    fn temp_db() -> (Db, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        (db, dir)
    }

    fn counted_db_ops<R>(db: &mut Db, run: impl FnOnce(&Db) -> R) -> (R, usize) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let ops = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&ops);
        db.conn_mut()
            .progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        let result = run(db);
        db.conn_mut()
            .progress_handler(0, None::<fn() -> bool>)
            .unwrap();
        (result, ops.load(Ordering::Relaxed))
    }

    fn dispatch_columns_read<R>(db: &mut Db, run: impl FnOnce(&Db) -> R) -> (R, Vec<String>) {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::{Arc, Mutex};
        let reads = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&reads);
        db.conn_mut()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Read {
                    table_name,
                    column_name,
                } = ctx.action
                    && table_name == "agent_dispatches"
                {
                    captured.lock().unwrap().push(column_name.to_string());
                }
                Authorization::Allow
            }))
            .unwrap();
        let result = run(db);
        db.conn_mut()
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .unwrap();
        let reads = std::mem::take(&mut *reads.lock().unwrap());
        (result, reads)
    }

    fn seed_terminal_history(db: &Db, prefix: &str, count: usize) {
        for index in 0..count {
            db.conn()
                .execute(
                    "INSERT INTO agent_dispatches \
                     (issue_id, worktree_path, agent_name, dispatched_at_ms, status) \
                     VALUES (?1, ?2, 'claude', 0, 'done')",
                    rusqlite::params![
                        format!("linear:{prefix}-{index}"),
                        format!("/wt/{prefix}-{index}")
                    ],
                )
                .unwrap();
        }
    }

    fn launch_row(db: &Db) -> i64 {
        db.put_agent_dispatch(crate::issue::NewDispatch {
            stage: Some("review"),
            ..crate::issue::NewDispatch::new("linear:THE-272", "/wt/launch", "claude")
        })
        .unwrap()
    }

    fn launch_intent(dispatch_id: i64, launch_id: &str) -> StageLaunchIntent {
        StageLaunchIntent {
            dispatch_id,
            launch_id: launch_id.to_string(),
            run_gen: 0,
            worktree_path: "/wt/launch".into(),
            stage: "review".into(),
            config_digest: "config-a".into(),
            issuer: "claude".into(),
        }
    }

    #[test]
    fn stage_launch_intent_is_returned_for_exact_retry_and_rejects_reuse() {
        let db = Db::open_memory().unwrap();
        let row = launch_row(&db);
        let intent = launch_intent(row, "0123456789abcdef0123456789abcdef");
        assert_eq!(
            db.claim_stage_launch_intent(&intent, "claude").unwrap(),
            intent
        );
        assert_eq!(
            db.claim_stage_launch_intent(&intent, "claude").unwrap(),
            intent
        );
        for changed in [
            StageLaunchIntent {
                run_gen: 1,
                ..intent.clone()
            },
            StageLaunchIntent {
                issuer: "codex".into(),
                ..intent.clone()
            },
            StageLaunchIntent {
                config_digest: "config-b".into(),
                ..intent.clone()
            },
        ] {
            assert!(db.claim_stage_launch_intent(&changed, "claude").is_err());
        }
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET run_gen=run_gen+1 WHERE id=?1",
                [row],
            )
            .unwrap();
        assert!(db.claim_stage_launch_intent(&intent, "claude").is_err());
    }

    #[test]
    fn stage_launch_claim_rejects_stale_generation_before_first_intent() {
        let db = Db::open_memory().unwrap();
        let row = launch_row(&db);
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET run_gen=run_gen+1 WHERE id=?1",
                [row],
            )
            .unwrap();
        assert!(
            db.claim_stage_launch_intent(
                &launch_intent(row, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                "claude",
            )
            .is_err()
        );
    }

    #[test]
    fn stage_launch_claim_rejects_same_generation_closed_reservation() {
        let db = Db::open_memory().unwrap();
        let row = launch_row(&db);
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET status='done' WHERE id=?1",
                [row],
            )
            .unwrap();
        assert!(
            db.claim_stage_launch_intent(
                &launch_intent(row, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                "claude",
            )
            .is_err()
        );
    }

    #[test]
    fn concurrent_stage_launch_claims_return_one_durable_intent() {
        let (db, dir) = temp_db();
        let row = launch_row(&db);
        let intents = [
            launch_intent(row, "fedcba9876543210fedcba9876543210"),
            launch_intent(row, "0123456789abcdef0123456789abcdef"),
        ];
        let path = dir.path().join("thegn.db");
        let connections = [Db::open_at(&path).unwrap(), Db::open_at(&path).unwrap()];
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let results = std::thread::scope(|scope| {
            let workers = intents
                .into_iter()
                .zip(connections)
                .map(|(intent, other)| {
                    let barrier = std::sync::Arc::clone(&barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        other.claim_stage_launch_intent(&intent, "claude")
                    })
                })
                .collect::<Vec<_>>();
            barrier.wait();
            workers
                .into_iter()
                .map(|worker| worker.join().expect("launch claim worker must finish"))
                .collect::<Vec<_>>()
        });
        assert_eq!(results.len(), 2);
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
        let winner = results
            .iter()
            .find_map(|result| result.as_ref().ok())
            .cloned()
            .unwrap();
        let fresh = Db::open_at(&dir.path().join("thegn.db")).unwrap();
        let stored: StageLaunchIntent = fresh
            .conn()
            .query_row(
                "SELECT id, stage_launch_id, stage_launch_run_gen, worktree_path, stage, \
             stage_launch_config_digest, stage_launch_issuer FROM agent_dispatches WHERE id=?1",
                [row],
                |record| {
                    Ok(StageLaunchIntent {
                        dispatch_id: record.get(0)?,
                        launch_id: record.get(1)?,
                        run_gen: record.get(2)?,
                        worktree_path: record.get(3)?,
                        stage: record.get(4)?,
                        config_digest: record.get(5)?,
                        issuer: record.get(6)?,
                    })
                },
            )
            .unwrap();
        assert_eq!(stored, winner);
    }

    #[test]
    fn stage_launch_commit_failure_rolls_back_and_releases_connection() {
        let db = Db::open_memory().unwrap();
        let row = launch_row(&db);
        db.conn()
            .execute_batch(
                "PRAGMA foreign_keys=ON;
             CREATE TEMP TABLE launch_commit_parent (id INTEGER PRIMARY KEY);
             CREATE TEMP TABLE launch_commit_child (
                 parent_id INTEGER REFERENCES launch_commit_parent(id) DEFERRABLE INITIALLY DEFERRED
             );
             CREATE TEMP TRIGGER stage_launch_commit_failure
             AFTER UPDATE OF stage_launch_id ON main.agent_dispatches
             BEGIN
                 INSERT INTO launch_commit_child(parent_id) VALUES (99);
             END;",
            )
            .unwrap();
        assert!(
            db.claim_stage_launch_intent(
                &launch_intent(row, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                "claude",
            )
            .is_err()
        );
        assert!(
            db.conn()
                .query_row(
                    "SELECT stage_launch_id FROM agent_dispatches WHERE id=?1",
                    [row],
                    |record| record.get::<_, Option<String>>(0),
                )
                .unwrap()
                .is_none()
        );
        let tx = db.conn().unchecked_transaction().unwrap();
        tx.rollback().unwrap();
    }

    #[test]
    fn lease_admission_rejects_invalid_identity_and_ttl_before_writing() {
        let db = Db::open_memory().unwrap();
        for ttl in [
            MIN_LEASE_TTL_SECS - 1,
            0,
            -1,
            i64::MAX,
            MAX_LEASE_TTL_SECS + 1,
        ] {
            let err = db
                .acquire_pipeline_lease("valid", "owner", ttl)
                .unwrap_err();
            assert!(err.downcast_ref::<LeaseInputError>().is_some());
        }
        let oversized_name = "é".repeat(65);
        let oversized_owner = "界".repeat(44);
        for (name, owner) in [
            ("", "owner"),
            ("valid", "  "),
            (" leading", "owner"),
            ("valid", "trailing "),
            ("valid", "lead-☃"),
            ("café", "owner"),
            (oversized_name.as_str(), "owner"),
            ("valid", oversized_owner.as_str()),
            ("bad\nname", "owner"),
            ("valid", "bad\towner"),
        ] {
            let err = db
                .acquire_pipeline_lease(name, owner, MIN_LEASE_TTL_SECS)
                .unwrap_err();
            assert!(err.downcast_ref::<LeaseInputError>().is_some());
            let err = db
                .renew_pipeline_lease(name, owner, MIN_LEASE_TTL_SECS)
                .unwrap_err();
            assert!(err.downcast_ref::<LeaseInputError>().is_some());
        }
        let count = |db: &Db| -> i64 {
            db.conn()
                .query_row("SELECT COUNT(*) FROM pipeline_leases", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(count(&db), 0, "invalid lease admission must not write");
        // The longest valid identity is admitted and writes exactly its row.
        let max_name = "n".repeat(128);
        let max_owner = "o".repeat(128);
        db.acquire_pipeline_lease(&max_name, &max_owner, MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        db.renew_pipeline_lease(&max_name, &max_owner, MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        assert_eq!(count(&db), 1);
    }

    #[test]
    fn canonical_issue_spellings_contend_for_one_pipeline_lease() {
        let db = Db::open_memory().unwrap();
        let repository = crate::identity::RepositoryId::from_bytes([9; 32]);
        let first = crate::pipeline_identity::canonical_pipeline_lease_name(
            repository,
            crate::pipeline_identity::PipelineLeaseScope::Issue("LINEAR:THE-74"),
        )
        .unwrap();
        let alias = crate::pipeline_identity::canonical_pipeline_lease_name(
            repository,
            crate::pipeline_identity::PipelineLeaseScope::Issue("linear:the-74"),
        )
        .unwrap();

        assert_eq!(first, alias);
        assert_eq!(
            db.acquire_pipeline_lease(&first, "lead-a", MIN_LEASE_TTL_SECS)
                .unwrap(),
            Ok(())
        );
        assert_eq!(
            db.acquire_pipeline_lease(&alias, "lead-b", MIN_LEASE_TTL_SECS)
                .unwrap(),
            Err("lead-a".to_string())
        );
    }

    #[test]
    fn canonical_acquire_waits_for_live_legacy_lease_then_takes_over_after_expiry() {
        let db = Db::open_memory().unwrap();
        let dispatch = db
            .put_agent_dispatch(crate::issue::NewDispatch::new(
                "linear:THE-74",
                "/wt/legacy-bound",
                "claude",
            ))
            .unwrap();
        let legacy_name = "repo:linear:THE-74";
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET lead_lease=?1 WHERE id=?2",
                rusqlite::params![legacy_name, dispatch],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO pipeline_leases(name, owner, acquired_at_ms, expires_at_ms, generation)
                 VALUES (?1, 'legacy-lead', ?2, ?3, 7)",
                rusqlite::params![legacy_name, util::now_ms(), util::now_ms() + 60_000],
            )
            .unwrap();
        let canonical = crate::pipeline_identity::canonical_pipeline_lease_name(
            crate::identity::RepositoryId::from_bytes([9; 32]),
            crate::pipeline_identity::PipelineLeaseScope::Issue("linear:THE-74"),
        )
        .unwrap();
        assert_eq!(
            db.acquire_pipeline_lease_fenced(&canonical, "new-lead", MIN_LEASE_TTL_SECS)
                .unwrap(),
            Err("legacy-lead".into())
        );
        let bound: String = db
            .conn()
            .query_row(
                "SELECT lead_lease FROM agent_dispatches WHERE id=?1",
                [dispatch],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(bound, legacy_name);
        db.conn()
            .execute(
                "UPDATE pipeline_leases SET expires_at_ms=1 WHERE name=?1",
                [legacy_name],
            )
            .unwrap();
        assert!(
            db.acquire_pipeline_lease_fenced(&canonical, "new-lead", MIN_LEASE_TTL_SECS)
                .unwrap()
                .is_ok()
        );
    }

    #[test]
    fn lease_acquisition_prunes_expired_foreign_rows() {
        let db = Db::open_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO pipeline_leases (name, owner, acquired_at_ms, expires_at_ms)
                 VALUES ('abandoned', 'old-owner', 1, 1)",
                [],
            )
            .unwrap();
        db.acquire_pipeline_lease("active", "new-owner", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        let count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM pipeline_leases WHERE name='abandoned'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "expired abandoned names are pruned on acquire");
    }

    #[test]
    fn lease_renewal_requires_the_same_live_owner_and_reports_the_observed_row() {
        let db = Db::open_memory().unwrap();
        let ttl = MIN_LEASE_TTL_SECS;
        db.acquire_pipeline_lease("renew", "owner-a", ttl)
            .unwrap()
            .unwrap();
        let expiry = db
            .renew_pipeline_lease("renew", "owner-a", ttl)
            .unwrap()
            .unwrap();
        assert!(expiry > util::now_ms());

        let replaced = db
            .renew_pipeline_lease("renew", "owner-b", ttl)
            .unwrap()
            .unwrap_err();
        assert_eq!(replaced, db.pipeline_lease_row("renew").unwrap());

        db.conn()
            .execute(
                "UPDATE pipeline_leases SET owner='owner-a', expires_at_ms=1 WHERE name='renew'",
                [],
            )
            .unwrap();
        assert!(
            db.acquire_pipeline_lease("renew", "owner-b", ttl)
                .unwrap()
                .is_ok()
        );
        let owner_b_expiry = db.pipeline_lease_row("renew").unwrap().unwrap().1;
        assert_eq!(
            db.renew_pipeline_lease("renew", "owner-a", ttl)
                .unwrap()
                .unwrap_err(),
            Some(("owner-b".into(), owner_b_expiry))
        );
        db.conn()
            .execute(
                "UPDATE pipeline_leases SET owner='owner-a', expires_at_ms=1 WHERE name='renew'",
                [],
            )
            .unwrap();
        assert_eq!(
            db.renew_pipeline_lease("renew", "owner-a", ttl)
                .unwrap()
                .unwrap_err(),
            db.pipeline_lease_row("renew").unwrap()
        );
        assert_eq!(
            db.renew_pipeline_lease("missing", "owner-a", ttl)
                .unwrap()
                .unwrap_err(),
            None
        );
        assert!(db.renew_pipeline_lease("renew", "owner-a", 0).is_err());
    }

    #[test]
    fn lease_renewal_rolls_back_on_storage_error() {
        let db = Db::open_memory().unwrap();
        db.acquire_pipeline_lease("renew-error", "owner", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_lease_renew BEFORE UPDATE ON pipeline_leases \
                 BEGIN SELECT RAISE(ABORT, 'renew refused'); END;",
            )
            .unwrap();
        assert!(
            db.renew_pipeline_lease("renew-error", "owner", MIN_LEASE_TTL_SECS)
                .is_err()
        );
        assert!(db.pipeline_lease_row("renew-error").unwrap().is_some());
    }

    #[test]
    fn lease_release_reports_the_row_and_deletes_only_the_named_owner() {
        let db = Db::open_memory().unwrap();
        db.acquire_pipeline_lease("release", "owner-a", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        let before = db.pipeline_lease_row("release").unwrap().unwrap();
        assert_eq!(
            db.release_pipeline_lease_row("release", "owner-b").unwrap(),
            Some(before.clone())
        );
        assert_eq!(db.pipeline_lease_row("release").unwrap(), Some(before));
        assert!(
            db.release_pipeline_lease_row("release", "owner-a")
                .unwrap()
                .is_some()
        );
        assert_eq!(db.pipeline_lease_row("release").unwrap(), None);
        assert_eq!(
            db.renew_pipeline_lease("release", "owner-a", MIN_LEASE_TTL_SECS)
                .unwrap()
                .unwrap_err(),
            None,
            "renew after release must report missing"
        );
        assert_eq!(
            db.release_pipeline_lease_row("missing", "owner-a").unwrap(),
            None
        );

        db.conn()
            .execute(
                "INSERT INTO pipeline_leases (name, owner, acquired_at_ms, expires_at_ms) \
                 VALUES ('expired-release', 'owner-a', 1, 1)",
                [],
            )
            .unwrap();
        assert_eq!(
            db.release_pipeline_lease_row("expired-release", "owner-a")
                .unwrap(),
            Some(("owner-a".into(), 1))
        );
        assert_eq!(db.pipeline_lease_row("expired-release").unwrap(), None);
    }

    #[test]
    fn lease_release_rolls_back_on_storage_error() {
        let db = Db::open_memory().unwrap();
        db.acquire_pipeline_lease("release-error", "owner", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_lease_release BEFORE DELETE ON pipeline_leases \
                 BEGIN SELECT RAISE(ABORT, 'release refused'); END;",
            )
            .unwrap();
        assert!(
            db.release_pipeline_lease_row("release-error", "owner")
                .is_err()
        );
        assert!(db.pipeline_lease_row("release-error").unwrap().is_some());
    }

    #[test]
    fn lease_generation_is_monotonic_across_takeover_release_and_cleanup() {
        let db = Db::open_memory().unwrap();
        let g1 = db
            .acquire_pipeline_lease_fenced("g", "a", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        assert!(g1 > 0);
        assert_eq!(
            db.acquire_pipeline_lease_fenced("g", "a", MIN_LEASE_TTL_SECS)
                .unwrap(),
            Ok(g1)
        );
        db.renew_pipeline_lease("g", "a", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        assert_eq!(db.pipeline_lease_generation("g").unwrap(), Some(g1));

        db.conn()
            .execute(
                "UPDATE pipeline_leases SET expires_at_ms=1 WHERE name='g'",
                [],
            )
            .unwrap();
        let g2 = db
            .acquire_pipeline_lease_fenced("g", "b", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        assert!(g2 > g1);
        db.release_pipeline_lease_row("g", "b").unwrap();
        let g3 = db
            .acquire_pipeline_lease_fenced("g", "a", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        assert!(g3 > g2);
        let g4 = db
            .acquire_pipeline_lease_fenced("h", "a", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        assert!(g4 > g3);

        db.conn()
            .execute(
                "UPDATE pipeline_leases SET expires_at_ms=1 WHERE name='g'",
                [],
            )
            .unwrap();
        assert_eq!(
            db.acquire_pipeline_lease_fenced("h", "a", MIN_LEASE_TTL_SECS)
                .unwrap(),
            Ok(g4),
            "a live same-owner acquire renews without consuming a generation"
        );
        assert_eq!(db.pipeline_lease_row("g").unwrap(), None);
        let g5 = db
            .acquire_pipeline_lease_fenced("g", "a", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        assert!(g5 > g4);
    }

    #[test]
    fn same_owner_reacquire_after_expiry_gets_a_new_generation() {
        let db = Db::open_memory().unwrap();
        let g1 = db
            .acquire_pipeline_lease_fenced("same-owner", "a", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        db.conn()
            .execute(
                "UPDATE pipeline_leases SET expires_at_ms=1 WHERE name='same-owner'",
                [],
            )
            .unwrap();
        let g2 = db
            .acquire_pipeline_lease_fenced("same-owner", "a", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        assert!(g2 > g1);
    }

    #[test]
    fn fenced_proof_with_a_stale_generation_is_refused_and_writes_nothing() {
        let db = Db::open_memory().unwrap();
        let lease = "repo:linear:F-1";
        let g1 = db
            .acquire_pipeline_lease_fenced(lease, "lead", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        db.conn()
            .execute(
                "UPDATE pipeline_leases SET expires_at_ms=1 WHERE name=?1",
                [lease],
            )
            .unwrap();
        let g2 = db
            .acquire_pipeline_lease_fenced(lease, "lead", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        assert!(g2 > g1);
        let before = db.list_dispatches().unwrap();
        let stale = db.put_dispatch_with_parent_check_led(
            crate::issue::NewDispatch::new("linear:F-1", "/wt/f", "a"),
            LeadProof::Fenced {
                name: lease,
                owner: "lead",
                generation: g1,
            },
        );
        assert!(matches!(
            stale,
            Err(ref error) if error.downcast_ref::<LeadLeaseConflict>() == Some(&LeadLeaseConflict::StaleGeneration {
                lease: lease.to_string(),
                presented: g1,
                current: g2,
            })
        ));
        assert_eq!(db.list_dispatches().unwrap(), before);

        let id = db
            .put_dispatch_with_parent_check_led(
                crate::issue::NewDispatch::new("linear:F-1", "/wt/f", "a"),
                LeadProof::Fenced {
                    name: lease,
                    owner: "lead",
                    generation: g2,
                },
            )
            .unwrap();
        let bound: Option<String> = db
            .conn()
            .query_row(
                "SELECT lead_lease FROM agent_dispatches WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(bound.as_deref(), Some(lease));
    }

    #[test]
    fn fenced_proof_rejects_non_positive_generation() {
        let db = Db::open_memory().unwrap();
        for generation in [0, -1] {
            let result = db.put_dispatch_with_parent_check_led(
                crate::issue::NewDispatch::new("linear:F-2", "/wt/f", "a"),
                LeadProof::Fenced {
                    name: "repo:linear:F-2",
                    owner: "lead",
                    generation,
                },
            );
            assert!(matches!(
                result,
                Err(ref error) if error.downcast_ref::<LeaseInputError>() == Some(&LeaseInputError {
                    field: "generation",
                    reason: "must be positive",
                })
            ));
        }
        assert!(db.list_dispatches().unwrap().is_empty());
    }

    #[test]
    fn fenced_proof_on_another_owners_lease_is_not_held() {
        let db = Db::open_memory().unwrap();
        let generation = db
            .acquire_pipeline_lease_fenced("held", "x", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        let result = db.put_dispatch_with_parent_check_led(
            crate::issue::NewDispatch::new("linear:F-3", "/wt/f", "a"),
            LeadProof::Fenced {
                name: "held",
                owner: "y",
                generation,
            },
        );
        assert!(matches!(
            result,
            Err(ref error) if matches!(
                error.downcast_ref::<LeadLeaseConflict>(),
                Some(LeadLeaseConflict::NotHeld { lease, .. }) if lease == "held"
            )
        ));
        assert!(db.list_dispatches().unwrap().is_empty());
    }

    #[test]
    fn concurrent_acquire_has_exactly_one_owner() {
        let (db, dir) = temp_db();
        drop(db);
        let path = dir.path().join("thegn.db");
        let first_db = Db::open_at(&path).unwrap();
        let second_db = Db::open_at(&path).unwrap();
        // Both connections start from the same initialized database and meet before either transaction.
        let barrier = std::sync::Barrier::new(2);
        let (first_result, second_result) = std::thread::scope(|scope| {
            let first_barrier = &barrier;
            let first = scope.spawn(move || {
                first_barrier.wait();
                first_db.acquire_pipeline_lease_fenced("race", "first", MIN_LEASE_TTL_SECS)
            });
            let second_barrier = &barrier;
            let second = scope.spawn(move || {
                second_barrier.wait();
                second_db.acquire_pipeline_lease_fenced("race", "second", MIN_LEASE_TTL_SECS)
            });
            (first.join().unwrap(), second.join().unwrap())
        });
        let first_result = first_result.unwrap();
        let second_result = second_result.unwrap();
        let winner = match (first_result, second_result) {
            (Ok(_), Err(owner)) => owner,
            (Err(owner), Ok(_)) => owner,
            outcomes => panic!("expected one winner and one observed holder, got {outcomes:?}"),
        };
        let winner_db = Db::open_at(&path).unwrap();
        let stored = winner_db.pipeline_lease_row("race").unwrap().unwrap().0;
        assert_eq!(stored, winner);
    }

    #[test]
    fn acquire_rolls_back_on_storage_error() {
        let db = Db::open_memory().unwrap();
        let before: i64 = db
            .conn()
            .query_row(
                "SELECT last_generation FROM pipeline_lease_fence WHERE id=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_lease_fence BEFORE UPDATE ON pipeline_lease_fence \
                 BEGIN SELECT RAISE(ABORT, 'fence refused'); END;",
            )
            .unwrap();
        assert!(
            db.acquire_pipeline_lease_fenced("fresh", "owner", MIN_LEASE_TTL_SECS)
                .is_err()
        );
        assert_eq!(db.pipeline_lease_row("fresh").unwrap(), None);
        let after: i64 = db
            .conn()
            .query_row(
                "SELECT last_generation FROM pipeline_lease_fence WHERE id=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn put_dispatch_parent_check_is_atomic_and_accepts_existing_parent() {
        let db = Db::open_memory().unwrap();
        let mut missing = crate::issue::NewDispatch::new("linear:A-1", "/wt/child", "coder");
        missing.parent_id = Some(4242);
        let err = db.put_dispatch_with_parent_check(missing).unwrap_err();
        assert_eq!(
            err.downcast_ref::<ParentDispatchConflict>(),
            Some(&ParentDispatchConflict {
                parent_id: 4242,
                reason: ParentEdgeReason::Missing,
            })
        );
        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM agent_dispatches", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "a missing parent must not leave a child row");

        let parent = db
            .put_agent_dispatch(crate::issue::NewDispatch::new(
                "linear:A-1",
                "/wt/parent",
                "lead",
            ))
            .unwrap();
        let mut child = crate::issue::NewDispatch::new("linear:A-1", "/wt/child", "coder");
        child.parent_id = Some(parent);
        assert!(db.put_dispatch_with_parent_check(child).is_ok());
    }

    #[test]
    fn parent_stage_check_allows_earlier_same_later_and_unknown_stages() {
        let order = [
            "architect".to_string(),
            "code".to_string(),
            "review".to_string(),
        ];
        let cases = [
            (Some("architect"), Some("code"), true),
            (Some("code"), Some("code"), true),
            (Some("review"), Some("code"), false),
            (Some("unknown"), Some("code"), true),
            (Some("code"), Some("unknown"), true),
            (None, Some("code"), true),
        ];
        for (parent, child, allowed) in cases {
            let result = check_parent_stage(&order, parent, child);
            assert_eq!(
                result.is_ok(),
                allowed,
                "parent={parent:?}, child={child:?}"
            );
            if !allowed {
                let conflict = result.unwrap_err();
                assert_eq!(conflict.parent_id, 0);
                assert_eq!(
                    conflict.reason,
                    ParentEdgeReason::WrongStage {
                        parent_stage: "review".into(),
                        child_stage: "code".into(),
                    }
                );
                assert_eq!(
                    conflict.to_string(),
                    "parent dispatch 0 is from stage review, later than stage code"
                );
            }
        }
        assert!(check_parent_stage(&[], Some("review"), Some("code")).is_ok());
    }

    #[test]
    fn parent_stage_check_keeps_resume_source_and_same_stage_fan_out_legal() {
        let order = ["architect".to_string(), "code".to_string()];
        assert!(check_parent_stage(&order, Some("code"), Some("code")).is_ok());
        assert!(check_parent_stage(&order, Some("architect"), Some("code")).is_ok());
    }

    fn put_row(db: &Db, issue_id: &str, wt: &str) -> i64 {
        use crate::store::NotificationStore;
        db.put_agent_dispatch(crate::issue::NewDispatch::new(issue_id, wt, "claude"))
            .unwrap();
        db.conn().last_insert_rowid()
    }

    fn admitted_chunk(
        path: &str,
        files: Vec<String>,
        siblings: Vec<crate::pipeline_chunk::PreparedSiblingScope>,
    ) -> crate::pipeline_chunk::PreparedChunkAdmission {
        crate::pipeline_chunk::PreparedChunkAdmission {
            path: path.to_string(),
            scope: crate::pipeline_chunk::ChunkScope {
                files,
                ..Default::default()
            },
            siblings,
        }
    }

    #[test]
    fn legacy_active_chunk_without_snapshot_is_refused_as_unknown() {
        let db = Db::open_memory().unwrap();
        let worktree = "/wt/legacy-scope";
        let sibling = db
            .put_agent_dispatch(crate::issue::NewDispatch {
                chunk_path: Some("a.md"),
                ..crate::issue::NewDispatch::new("linear:THE-214", worktree, "claude")
            })
            .unwrap();
        let result = db
            .claim_dispatch_admitted(
                crate::issue::NewDispatch {
                    chunk_path: Some("b.md"),
                    ..crate::issue::NewDispatch::new("linear:THE-214", worktree, "claude")
                },
                10,
                None,
                Some(&admitted_chunk(
                    "b.md",
                    vec!["docs/x.md".into()],
                    vec![crate::pipeline_chunk::PreparedSiblingScope {
                        row: sibling,
                        path: "a.md".into(),
                        scope: Some(Ok(crate::pipeline_chunk::ChunkScope {
                            files: vec!["src/other.rs".into()],
                            ..Default::default()
                        })),
                    }],
                )),
                None,
            )
            .unwrap()
            .unwrap_err();
        let DispatchAdmissionDecision::ScopeRefused(reason) = result else {
            panic!("expected a scope refusal, got {result:?}");
        };
        assert!(reason.contains(&sibling.to_string()), "{reason}");
        assert!(reason.contains("a.md"), "{reason}");
        assert!(reason.contains("ownership is unknown"), "{reason}");
        assert!(reason.contains("thegn dispatch set-status"), "{reason}");
        assert!(
            reason.contains("--allow-scope-overlap <REASON>"),
            "{reason}"
        );
        assert!(
            reason.contains("--force --force-reason <REASON>"),
            "{reason}"
        );
        assert_eq!(db.list_dispatches().unwrap().len(), 1);
    }

    #[test]
    fn forced_chunk_admission_requires_and_records_prepared_scope() {
        let db = Db::open_memory().unwrap();
        let new = || crate::issue::NewDispatch {
            chunk_path: Some("forced.md"),
            ..crate::issue::NewDispatch::new("linear:THE-214", "/wt/forced", "claude")
        };
        let without_prepared = db
            .claim_dispatch_admitted(new(), 10, None, None, Some("reviewed"))
            .unwrap()
            .unwrap_err();
        assert!(matches!(
            without_prepared,
            DispatchAdmissionDecision::ScopeRefused(_)
        ));
        assert!(db.list_dispatches().unwrap().is_empty());

        let prepared = admitted_chunk("forced.md", vec!["src/forced.rs".into()], vec![]);
        let id = db
            .claim_dispatch_admitted(new(), 10, None, Some(&prepared), Some("reviewed"))
            .unwrap()
            .unwrap();
        assert_eq!(
            db.dispatch_chunk_scope(id).unwrap(),
            Some(vec!["src/forced.rs".into()])
        );
    }

    #[test]
    fn transactional_chunk_claim_rejects_self_dependency_by_path_or_alias() {
        let db = Db::open_memory().unwrap();
        for (path, reference) in [
            ("code/chunk-1.md", "code/chunk-1.md"),
            ("code/chunk-1.md", "chunk-1"),
        ] {
            let prepared = crate::pipeline_chunk::PreparedChunkAdmission {
                path: path.into(),
                scope: crate::pipeline_chunk::ChunkScope {
                    after: vec![reference.into()],
                    ..Default::default()
                },
                siblings: vec![],
            };
            let result = db
                .claim_dispatch_admitted(
                    crate::issue::NewDispatch {
                        stage: Some("code"),
                        chunk_path: Some(path),
                        ..crate::issue::NewDispatch::new(
                            "linear:THE-504",
                            "/wt/self-dependency",
                            "claude",
                        )
                    },
                    10,
                    None,
                    Some(&prepared),
                    None,
                )
                .unwrap()
                .unwrap_err();
            let DispatchAdmissionDecision::ScopeRefused(reason) = result else {
                panic!("expected a self-dependency refusal, got {result:?}");
            };
            assert!(
                reason.contains("refers to the claimed chunk itself"),
                "{reason}"
            );
        }
        assert!(db.list_dispatches().unwrap().is_empty());
    }

    #[test]
    fn admitted_snapshot_blocks_overlap_after_prepared_sibling_is_narrowed() {
        let db = Db::open_memory().unwrap();
        let worktree = "/wt/snapshot";
        let mut first = crate::issue::NewDispatch::new("linear:THE-214", worktree, "claude");
        first.chunk_path = Some("a.md");
        let a = db
            .claim_dispatch_admitted(
                first,
                10,
                None,
                Some(&admitted_chunk("a.md", vec!["src/**".into()], vec![])),
                None,
            )
            .unwrap()
            .unwrap();

        let mut second = crate::issue::NewDispatch::new("linear:THE-214", worktree, "claude");
        second.chunk_path = Some("b.md");
        let narrowed = crate::pipeline_chunk::PreparedSiblingScope {
            row: a,
            path: "a.md".into(),
            scope: Some(Ok(crate::pipeline_chunk::ChunkScope {
                files: vec!["docs/x.md".into()],
                ..Default::default()
            })),
        };
        let result = db
            .claim_dispatch_admitted(
                second,
                10,
                None,
                Some(&admitted_chunk(
                    "b.md",
                    vec!["src/x.rs".into()],
                    vec![narrowed],
                )),
                None,
            )
            .unwrap();
        assert!(matches!(
            result,
            Err(DispatchAdmissionDecision::ScopeRefused(_))
        ));
        assert_eq!(
            db.list_dispatches().unwrap().len(),
            1,
            "refusal leaves no row"
        );
        assert_eq!(
            db.dispatch_chunk_scope(a).unwrap(),
            Some(vec!["src/**".into()])
        );
    }

    #[test]
    fn corrupt_active_sibling_snapshot_names_row_and_inserts_no_dispatch() {
        let db = Db::open_memory().unwrap();
        let worktree = "/wt/corrupt-snapshot";
        let mut first = crate::issue::NewDispatch::new("linear:THE-214", worktree, "claude");
        first.chunk_path = Some("a.md");
        let a = db
            .claim_dispatch_admitted(
                first,
                10,
                None,
                Some(&admitted_chunk("a.md", vec!["src/**".into()], vec![])),
                None,
            )
            .unwrap()
            .unwrap();
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET chunk_scope='not-json' WHERE id=?1",
                [a],
            )
            .unwrap();

        let mut second = crate::issue::NewDispatch::new("linear:THE-214", worktree, "claude");
        second.chunk_path = Some("b.md");
        let error = db
            .claim_dispatch_admitted(
                second,
                10,
                None,
                Some(&admitted_chunk("b.md", vec!["docs/x.md".into()], vec![])),
                None,
            )
            .unwrap_err();
        assert!(
            error.to_string().contains(&format!(
                "active sibling row {a} has a corrupt admitted chunk scope"
            )),
            "{error:#}"
        );
        assert_eq!(db.list_dispatches().unwrap().len(), 1);
    }

    #[test]
    fn dispatch_chunk_scope_round_trips_and_rejects_corrupt_json() {
        let db = Db::open_memory().unwrap();
        let id = put_row(&db, "linear:THE-214", "/wt/scope");
        assert_eq!(db.dispatch_chunk_scope(id).unwrap(), None);
        assert_eq!(db.dispatch_chunk_scope(id + 10_000).unwrap(), None);
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET chunk_scope=?1 WHERE id=?2",
                rusqlite::params![encode_chunk_scope(&["src/**".to_string()]).unwrap(), id],
            )
            .unwrap();
        assert_eq!(
            db.dispatch_chunk_scope(id).unwrap(),
            Some(vec!["src/**".into()])
        );
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET chunk_scope='not-json' WHERE id=?1",
                [id],
            )
            .unwrap();
        assert!(db.dispatch_chunk_scope(id).is_err());
        for invalid in [
            r#"{"v":2,"files":[]}"#,
            r#"{"v":1}"#,
            r#"{"v":1,"files":[7]}"#,
        ] {
            db.conn()
                .execute(
                    "UPDATE agent_dispatches SET chunk_scope=?1 WHERE id=?2",
                    rusqlite::params![invalid, id],
                )
                .unwrap();
            assert!(db.dispatch_chunk_scope(id).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn resume_finisher_inherits_admitted_chunk_scope() {
        let db = Db::open_memory().unwrap();
        let mut source_row =
            crate::issue::NewDispatch::new("linear:THE-214", "/wt/resume", "claude");
        source_row.chunk_path = Some("source.md");
        let source = db
            .claim_dispatch_admitted(
                source_row,
                10,
                None,
                Some(&admitted_chunk("source.md", vec!["src/**".into()], vec![])),
                None,
            )
            .unwrap()
            .unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::Running)
            .unwrap();
        stamp_exited(&db, source);
        let finisher = db
            .claim_resume_dispatch(
                source,
                AgentDispatchStatus::Running,
                crate::issue::NewDispatch::new("linear:THE-214", "/wt/resume", "claude"),
                10,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            db.dispatch_chunk_scope(finisher).unwrap(),
            Some(vec!["src/**".into()])
        );
    }

    #[test]
    fn set_report_stores_and_reads_back() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-1", "/wt/x");
        db.set_dispatch_report(
            id,
            "verdict: done\ncommits: abc\nunverified: ci\nnext: review",
        )
        .unwrap();
        let row = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(
            row.report.as_deref(),
            Some("verdict: done\ncommits: abc\nunverified: ci\nnext: review")
        );
    }

    #[test]
    fn report_head_binding_round_trips_and_run_publication_clears_it() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-HEAD", "/wt/x");
        db.set_dispatch_report_bound(id, "PASS", Some("commit-1"))
            .unwrap();
        assert_eq!(
            db.dispatch_report_head(id).unwrap().as_deref(),
            Some("commit-1")
        );
        assert_eq!(
            db.publish_dispatch_run(id, "session-new", "artifact.md")
                .unwrap(),
            DispatchRunPublishOutcome::Published
        );
        assert_eq!(db.dispatch_report_head(id).unwrap(), None);
    }

    #[test]
    fn publishing_an_opened_run_is_atomic_and_reports_a_missing_reservation() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-0", "/wt/x");
        assert_eq!(
            db.publish_dispatch_run(id, "session-1", "artifact.md")
                .unwrap(),
            DispatchRunPublishOutcome::Published
        );
        let row = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(row.status, AgentDispatchStatus::Running);
        assert_eq!(row.session_id.as_deref(), Some("session-1"));
        assert_eq!(row.artifact_path.as_deref(), Some("artifact.md"));

        assert_eq!(
            db.publish_dispatch_run(99_999, "orphan-session", "orphan.md")
                .unwrap(),
            DispatchRunPublishOutcome::Missing
        );
    }

    #[test]
    fn publication_never_resurrects_a_concurrent_supervisor_verdict() {
        let (db, _dir) = temp_db();
        for status in [AgentDispatchStatus::Failed, AgentDispatchStatus::Abandoned] {
            let id = put_row(&db, &format!("linear:{status:?}"), "/wt/x");
            db.update_dispatch_status(id, status).unwrap();
            assert_eq!(
                db.publish_dispatch_run(id, "orphan-session", "orphan.md")
                    .unwrap(),
                DispatchRunPublishOutcome::StateChanged { status }
            );
            let row = db.get_dispatch(id).unwrap().unwrap();
            assert_eq!(row.status, status);
            assert_eq!(row.session_id, None);
            assert_eq!(row.artifact_path, None);
        }
    }

    #[test]
    fn a_spawning_reservation_remains_admissible_for_publication() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-SPAWNING", "/wt/x");
        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();
        assert_eq!(
            db.publish_dispatch_run(id, "session-2", "artifact-2.md")
                .unwrap(),
            DispatchRunPublishOutcome::Published
        );
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Running
        );
    }

    #[test]
    fn set_report_errors_on_missing_row() {
        let (db, _dir) = temp_db();
        let err = db.set_dispatch_report(99, "x").unwrap_err();
        assert!(err.to_string().contains("99"), "{err}");
        assert!(err.to_string().contains("does not exist"), "{err}");
    }

    #[test]
    fn append_note_returns_id_and_reads_back() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-2", "/wt/x");
        let n1 = db.append_dispatch_note(id, "first").unwrap();
        let n2 = db.append_dispatch_note(id, "second").unwrap();
        assert!(n2 > n1, "note ids must increase");
        let all = db.dispatch_notes(id, None, 0).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].text, "first");
        assert_eq!(all[1].text, "second");
    }

    #[test]
    fn append_note_errors_on_missing_row() {
        let (db, _dir) = temp_db();
        let err = db.append_dispatch_note(99, "x").unwrap_err();
        assert!(err.to_string().contains("99"), "{err}");
    }

    #[test]
    fn admitted_claim_rejects_missing_parent_and_accepts_existing_parent() {
        let (db, _dir) = temp_db();
        let mut missing = crate::issue::NewDispatch::new("linear:CHILD", "/wt/x", "coder");
        missing.stage = Some("code");
        missing.parent_id = Some(700);
        let err = db
            .claim_dispatch_admitted(missing, 10, None, None, None)
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<ParentDispatchConflict>(),
            Some(&ParentDispatchConflict {
                parent_id: 700,
                reason: ParentEdgeReason::Missing,
            })
        );
        assert!(
            err.to_string()
                .contains("parent dispatch 700 does not exist")
        );
        assert!(
            db.list_dispatches().unwrap().is_empty(),
            "refusal must not insert the child"
        );

        let parent = put_row(&db, "linear:PARENT", "/wt/x");
        let mut child = crate::issue::NewDispatch::new("linear:PARENT", "/wt/x", "coder");
        child.stage = Some("code");
        child.parent_id = Some(parent);
        assert!(
            db.claim_dispatch_admitted(child, 10, None, None, None)
                .unwrap()
                .is_ok()
        );
    }

    #[test]
    fn parent_edge_table_across_put_and_claim() {
        let refused = [
            ("missing", None, ParentEdgeReason::Missing),
            (
                "cross issue",
                Some(("linear:OTHER", None)),
                ParentEdgeReason::CrossIssue,
            ),
            (
                "failed",
                Some(("linear:CHILD", Some(AgentDispatchStatus::Failed))),
                ParentEdgeReason::Ineligible(AgentDispatchStatus::Failed),
            ),
            (
                "abandoned",
                Some(("linear:CHILD", Some(AgentDispatchStatus::Abandoned))),
                ParentEdgeReason::Ineligible(AgentDispatchStatus::Abandoned),
            ),
            (
                "unknown",
                Some(("linear:CHILD", Some(AgentDispatchStatus::Unknown))),
                ParentEdgeReason::Ineligible(AgentDispatchStatus::Unknown),
            ),
        ];
        for (label, parent_spec, reason) in refused {
            for claim in [false, true] {
                let (db, _dir) = temp_db();
                let parent_id = if let Some((issue, status)) = parent_spec {
                    let id = put_row(&db, issue, "/wt/parent");
                    match status {
                        Some(AgentDispatchStatus::Unknown) => {
                            db.conn()
                                .execute(
                                    "UPDATE agent_dispatches SET status='future_state' WHERE id=?1",
                                    [id],
                                )
                                .unwrap();
                        }
                        Some(status) => {
                            db.update_dispatch_status(id, status).unwrap();
                        }
                        None => {}
                    }
                    id
                } else {
                    77_777
                };
                let mut child =
                    crate::issue::NewDispatch::new("linear:CHILD", "/wt/child", "coder");
                child.parent_id = Some(parent_id);
                let before = db.list_dispatches().unwrap().len();
                let error = if claim {
                    db.claim_dispatch_admitted(child, 10, None, None, None)
                        .unwrap_err()
                } else {
                    db.put_dispatch_with_parent_check(child).unwrap_err()
                };
                assert_eq!(
                    error
                        .downcast_ref::<ParentDispatchConflict>()
                        .map(|conflict| conflict.reason.clone()),
                    Some(reason.clone()),
                    "{label}; claim={claim}; error={error}"
                );
                let detail = match &reason {
                    ParentEdgeReason::Missing => "does not exist".to_string(),
                    ParentEdgeReason::CrossIssue => "belongs to another issue".to_string(),
                    ParentEdgeReason::Superseded => "was superseded".to_string(),
                    ParentEdgeReason::Ineligible(status) => {
                        format!("is {} and cannot parent new work", status.as_str())
                    }
                    ParentEdgeReason::WrongStage { .. } => unreachable!(),
                };
                assert!(error.to_string().contains(&detail), "{label}: {error}");
                assert_eq!(
                    db.list_dispatches().unwrap().len(),
                    before,
                    "{label}; claim={claim} must not insert a child"
                );
            }
        }

        for (label, status, worktree) in [
            ("queued", AgentDispatchStatus::Queued, "/wt/parent"),
            ("running", AgentDispatchStatus::Running, "/wt/parent"),
            ("done", AgentDispatchStatus::Done, "/wt/parent"),
            ("merged", AgentDispatchStatus::Merged, "/wt/parent"),
            ("cross worktree", AgentDispatchStatus::Queued, "/wt/other"),
        ] {
            for claim in [false, true] {
                let (db, _dir) = temp_db();
                let parent = put_row(&db, "linear:CHILD", worktree);
                if status != AgentDispatchStatus::Queued {
                    db.update_dispatch_status(parent, status).unwrap();
                }
                let mut child =
                    crate::issue::NewDispatch::new("linear:CHILD", "/wt/child", "coder");
                child.parent_id = Some(parent);
                let outcome = if claim {
                    db.claim_dispatch_admitted(child, 10, None, None, None)
                        .unwrap()
                        .is_ok()
                } else {
                    db.put_dispatch_with_parent_check(child).is_ok()
                };
                assert!(
                    outcome,
                    "{label}; claim={claim} should admit same-issue parent"
                );
            }
        }
    }

    #[test]
    fn superseded_parent_is_refused_except_for_resume_source() {
        for claim in [false, true] {
            let (db, _dir) = temp_db();
            let source = db
                .put_agent_dispatch(pipeline_row(
                    "linear:SUPERSEDE",
                    "/wt/source",
                    "code",
                    None,
                    None,
                ))
                .unwrap();
            db.update_dispatch_status(source, AgentDispatchStatus::Running)
                .unwrap();
            stamp_exited(&db, source);
            let finisher = db
                .claim_resume_dispatch(
                    source,
                    AgentDispatchStatus::Running,
                    pipeline_row(
                        "linear:SUPERSEDE",
                        "/wt/finisher",
                        "code",
                        None,
                        Some(source),
                    ),
                    10,
                )
                .unwrap()
                .unwrap();
            assert_eq!(
                db.dispatch_notes(source, None, 0).unwrap()[0].text,
                SUPERSEDED_DISPATCH_NOTE
            );

            let child = pipeline_row("linear:SUPERSEDE", "/wt/child", "code", None, Some(source));
            let error = if claim {
                db.claim_dispatch_admitted(child, 10, None, None, None)
                    .unwrap_err()
            } else {
                db.put_dispatch_with_parent_check(child).unwrap_err()
            };
            assert_eq!(
                error
                    .downcast_ref::<ParentDispatchConflict>()
                    .map(|conflict| conflict.reason.clone()),
                Some(ParentEdgeReason::Superseded),
                "claim={claim}; error={error}"
            );
            assert!(error.to_string().contains("was superseded"));
            assert_eq!(db.list_dispatches().unwrap().len(), 2);
            assert_eq!(
                db.get_dispatch(finisher).unwrap().unwrap().parent_id,
                Some(source)
            );

            db.set_dispatch_status_checked(
                source,
                AgentDispatchStatus::Failed,
                AgentDispatchStatus::Done,
                None,
            )
            .unwrap();
            let child = pipeline_row(
                "linear:SUPERSEDE",
                "/wt/done-child",
                "code",
                None,
                Some(source),
            );
            let error = db.put_dispatch_with_parent_check(child).unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<ParentDispatchConflict>()
                    .map(|conflict| conflict.reason.clone()),
                Some(ParentEdgeReason::Superseded),
                "claim={claim}; done superseded parent should remain refused: {error}"
            );
        }
    }

    #[test]
    fn admission_race_parent_superseded_under_a_held_write_lock_refuses_child() {
        for claim in [false, true] {
            let (db, dir) = temp_db();
            let source = db
                .put_agent_dispatch(pipeline_row(
                    "linear:SUPERSEDE-RACE",
                    "/wt/source",
                    "code",
                    None,
                    None,
                ))
                .unwrap();
            db.update_dispatch_status(source, AgentDispatchStatus::Running)
                .unwrap();
            let child = pipeline_row(
                "linear:SUPERSEDE-RACE",
                "/wt/child",
                "code",
                None,
                Some(source),
            );
            let path = dir.path().join("thegn.db");
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            db.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
            db.conn()
                .execute(
                    "UPDATE agent_dispatches SET status=?1 WHERE id=?2",
                    rusqlite::params![AgentDispatchStatus::Failed.as_str(), source],
                )
                .unwrap();
            db.append_dispatch_note(source, SUPERSEDED_DISPATCH_NOTE)
                .unwrap();

            let error = std::thread::scope(|scope| {
                let child_path = path.clone();
                let child_barrier = std::sync::Arc::clone(&barrier);
                let worker = scope.spawn(move || {
                    let other = Db::open_at(&child_path).unwrap();
                    child_barrier.wait();
                    if claim {
                        other
                            .claim_dispatch_admitted(child, 10, None, None, None)
                            .unwrap_err()
                    } else {
                        other.put_dispatch_with_parent_check(child).unwrap_err()
                    }
                });
                barrier.wait();
                db.conn().execute_batch("COMMIT").unwrap();
                worker.join().expect("child admission worker must finish")
            });

            assert_eq!(
                error
                    .downcast_ref::<ParentDispatchConflict>()
                    .map(|conflict| conflict.reason.clone()),
                Some(ParentEdgeReason::Superseded),
                "claim={claim}; committed supersession must be observed: {error}"
            );
            assert_eq!(db.list_dispatches().unwrap().len(), 1);
        }
    }

    #[test]
    fn parent_edge_issue_providers_stay_distinct() {
        let (db, _dir) = temp_db();
        let parent = put_row(&db, "jira:X-1", "/wt/x");
        let reason = |error: &anyhow::Error| {
            error
                .downcast_ref::<ParentDispatchConflict>()
                .map(|conflict| conflict.reason.clone())
        };

        let mut child = crate::issue::NewDispatch::new("linear:X-1", "/wt/y", "coder");
        child.parent_id = Some(parent);
        let error = db.put_dispatch_with_parent_check(child).unwrap_err();
        assert_eq!(
            reason(&error),
            Some(ParentEdgeReason::CrossIssue),
            "{error}"
        );

        let mut child = crate::issue::NewDispatch::new("linear:X-1", "/wt/y", "coder");
        child.stage = Some("code");
        child.parent_id = Some(parent);
        let error = db
            .claim_dispatch_admitted(child, 10, None, None, None)
            .unwrap_err();
        assert_eq!(
            reason(&error),
            Some(ParentEdgeReason::CrossIssue),
            "{error}"
        );

        assert_eq!(db.list_dispatches().unwrap().len(), 1);
    }

    #[test]
    fn parent_edge_issue_case_and_prefix_aliases_are_one_issue() {
        let (db, _dir) = temp_db();
        let parent = put_row(&db, "linear:the-74", "/wt/a");
        for (issue, wt) in [
            ("THE-74", "/wt/c1"),
            ("LINEAR:THE-74", "/wt/c2"),
            ("linear:The-74", "/wt/c3"),
        ] {
            let mut child = crate::issue::NewDispatch::new(issue, wt, "coder");
            child.parent_id = Some(parent);
            let result = db.put_dispatch_with_parent_check(child);
            assert!(result.is_ok(), "{issue}: {:?}", result.err());
        }
    }

    #[test]
    fn parent_edge_issue_different_key_still_cross_issue() {
        let (db, _dir) = temp_db();
        let parent = put_row(&db, "linear:A-1", "/wt/a");
        let mut child = crate::issue::NewDispatch::new("linear:A-2", "/wt/b", "coder");
        child.parent_id = Some(parent);
        let error = db.put_dispatch_with_parent_check(child).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<ParentDispatchConflict>()
                .map(|conflict| conflict.reason.clone()),
            Some(ParentEdgeReason::CrossIssue),
            "{error}"
        );
    }

    #[test]
    fn parent_edge_status_table_is_exhaustive() {
        fn parent_admits(status: AgentDispatchStatus) -> bool {
            match status {
                AgentDispatchStatus::Queued
                | AgentDispatchStatus::Spawning
                | AgentDispatchStatus::Running
                | AgentDispatchStatus::WaitingHuman
                | AgentDispatchStatus::PrOpen
                | AgentDispatchStatus::Merged
                | AgentDispatchStatus::Landed
                | AgentDispatchStatus::Superseded
                | AgentDispatchStatus::Keep
                | AgentDispatchStatus::Done => true,
                AgentDispatchStatus::Abandoned
                | AgentDispatchStatus::Failed
                | AgentDispatchStatus::Unknown => false,
            }
        }

        let statuses = [
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Spawning,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::WaitingHuman,
            AgentDispatchStatus::PrOpen,
            AgentDispatchStatus::Merged,
            AgentDispatchStatus::Done,
            AgentDispatchStatus::Abandoned,
            AgentDispatchStatus::Failed,
            AgentDispatchStatus::Unknown,
        ];
        for status in statuses {
            for claim in [false, true] {
                let (db, _dir) = temp_db();
                let parent = put_row(&db, "linear:CHILD", "/wt/parent");
                match status {
                    AgentDispatchStatus::Unknown => {
                        db.conn()
                            .execute(
                                "UPDATE agent_dispatches SET status='future_state' WHERE id=?1",
                                [parent],
                            )
                            .unwrap();
                    }
                    AgentDispatchStatus::Queued => {}
                    other_status => db.update_dispatch_status(parent, other_status).unwrap(),
                }
                let child = crate::issue::NewDispatch {
                    parent_id: Some(parent),
                    ..crate::issue::NewDispatch::new("linear:CHILD", "/wt/child", "coder")
                };
                if parent_admits(status) {
                    let admitted = if claim {
                        db.claim_dispatch_admitted(child, 10, None, None, None)
                            .unwrap()
                            .is_ok()
                    } else {
                        db.put_dispatch_with_parent_check(child).is_ok()
                    };
                    assert!(admitted, "{status:?}; claim={claim} should admit");
                } else {
                    let error = if claim {
                        db.claim_dispatch_admitted(child, 10, None, None, None)
                            .unwrap_err()
                    } else {
                        db.put_dispatch_with_parent_check(child).unwrap_err()
                    };
                    assert_eq!(
                        error
                            .downcast_ref::<ParentDispatchConflict>()
                            .map(|conflict| conflict.reason.clone()),
                        Some(ParentEdgeReason::Ineligible(status)),
                        "{status:?}; claim={claim}; error={error}"
                    );
                }
            }
        }
    }

    #[test]
    fn pruned_parent_refuses_a_new_child() {
        let (db, _dir) = temp_db();
        let parent = put_row(&db, "linear:CHILD", "/wt/gone");
        db.update_dispatch_status(parent, AgentDispatchStatus::Done)
            .unwrap();

        assert_eq!(
            db.prune_terminal_dispatches(crate::util::now_ms() + 100 * 24 * 60 * 60 * 1000)
                .unwrap(),
            1
        );
        assert!(db.get_dispatch(parent).unwrap().is_none());

        let child = crate::issue::NewDispatch {
            parent_id: Some(parent),
            ..crate::issue::NewDispatch::new("linear:CHILD", "/wt/child", "coder")
        };
        let error = db
            .claim_dispatch_admitted(child, 10, None, None, None)
            .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<ParentDispatchConflict>()
                .map(|conflict| conflict.reason.clone()),
            Some(ParentEdgeReason::Missing)
        );
        assert!(db.list_dispatches().unwrap().is_empty());
    }

    #[test]
    fn parent_with_a_live_child_survives_prune() {
        let (db, _dir) = temp_db();
        let parent = put_row(&db, "linear:CHILD", "/wt/gone");
        db.update_dispatch_status(parent, AgentDispatchStatus::Done)
            .unwrap();
        let first_child = crate::issue::NewDispatch {
            parent_id: Some(parent),
            ..crate::issue::NewDispatch::new("linear:CHILD", "/wt/child-1", "coder")
        };
        db.put_dispatch_with_parent_check(first_child).unwrap();

        assert_eq!(
            db.prune_terminal_dispatches(crate::util::now_ms() + 100 * 24 * 60 * 60 * 1000)
                .unwrap(),
            0
        );
        assert!(db.get_dispatch(parent).unwrap().is_some());

        let second_child = crate::issue::NewDispatch {
            parent_id: Some(parent),
            ..crate::issue::NewDispatch::new("linear:CHILD", "/wt/child-2", "coder")
        };
        assert!(
            db.claim_dispatch_admitted(second_child, 10, None, None, None)
                .unwrap()
                .is_ok()
        );
    }

    #[test]
    fn admission_race_parent_abandoned_under_a_held_write_lock_refuses_the_child() {
        for claim in [false, true] {
            let (db, dir) = temp_db();
            let parent = put_row(&db, "linear:CHILD", "/wt/parent");
            let child = crate::issue::NewDispatch {
                parent_id: Some(parent),
                ..crate::issue::NewDispatch::new("linear:CHILD", "/wt/child", "coder")
            };
            let path = dir.path().join("thegn.db");
            db.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
            db.conn()
                .execute(
                    "UPDATE agent_dispatches SET status='abandoned' WHERE id=?1",
                    [parent],
                )
                .unwrap();

            let error = std::thread::scope(|scope| {
                let child_path = path.clone();
                let worker = scope.spawn(move || {
                    let other = Db::open_at(&child_path).unwrap();
                    if claim {
                        other
                            .claim_dispatch_admitted(child, 10, None, None, None)
                            .unwrap_err()
                    } else {
                        other.put_dispatch_with_parent_check(child).unwrap_err()
                    }
                });
                std::thread::sleep(std::time::Duration::from_millis(25));
                db.conn().execute_batch("COMMIT").unwrap();
                worker.join().expect("child admission worker must finish")
            });

            assert_eq!(
                error
                    .downcast_ref::<ParentDispatchConflict>()
                    .map(|conflict| conflict.reason.clone()),
                Some(ParentEdgeReason::Ineligible(AgentDispatchStatus::Abandoned)),
                "claim={claim}; the committed parent transition must be observed: {error}"
            );
            assert_eq!(
                db.list_dispatches().unwrap().len(),
                1,
                "claim={claim}; a refused child must not be inserted"
            );
        }
    }

    #[test]
    fn admission_race_parent_check_precedes_capacity() {
        let (db, _dir) = temp_db();
        db.put_agent_dispatch(pipeline_row(
            "linear:CAPACITY",
            "/wt/active",
            "code",
            None,
            None,
        ))
        .unwrap();
        let child = pipeline_row("linear:CAPACITY", "/wt/child", "code", None, Some(77_777));
        let result = db.claim_dispatch_admitted(child, 1, None, None, None);

        assert!(
            matches!(result, Err(ref error)
            if error.downcast_ref::<ParentDispatchConflict>().is_some_and(|conflict| {
                conflict.reason == ParentEdgeReason::Missing
            })),
            "missing parent must be rejected before full-stage capacity; observed {result:?}"
        );
        assert_eq!(
            db.list_dispatches().unwrap().len(),
            1,
            "parent refusal must leave the active row as the only row"
        );
    }

    #[test]
    fn admission_race_concurrent_note_writers_never_exceed_the_count_quota() {
        let (db, dir) = temp_db();
        let id = put_row(&db, "linear:THE-243-race", "/wt/note-race");
        let prefill = crate::pipeline_report::NOTE_MAX_PER_ROW - 10;
        db.conn()
            .execute(
                "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n + 1 FROM seq WHERE n < ?2) \
                 INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) \
                 SELECT ?1, 1, 'n' FROM seq",
                rusqlite::params![id, prefill as i64],
            )
            .unwrap();
        assert_eq!(
            db.dispatch_note_count(id, None).unwrap(),
            prefill,
            "the deterministic prefill must leave exactly ten available slots"
        );
        let path = dir.path().join("thegn.db");

        let mut results = Vec::new();
        std::thread::scope(|scope| {
            let left_path = path.clone();
            let left = scope.spawn(move || {
                let writer = Db::open_at(&left_path).unwrap();
                (0..10)
                    .map(|_| writer.append_dispatch_note_record(id, "x"))
                    .collect::<Vec<_>>()
            });
            let right_path = path;
            let right = scope.spawn(move || {
                let writer = Db::open_at(&right_path).unwrap();
                (0..10)
                    .map(|_| writer.append_dispatch_note_record(id, "x"))
                    .collect::<Vec<_>>()
            });
            results.extend(left.join().expect("left note writer must finish"));
            results.extend(right.join().expect("right note writer must finish"));
        });

        let successes = results.iter().filter(|result| result.is_ok()).count();
        let refusals = results
            .iter()
            .filter(|result| {
                matches!(result, Err(error)
                if error.downcast_ref::<DispatchNoteQuotaExceeded>().is_some_and(|quota| {
                    quota.dispatch_id == id
                        && quota.kind == NoteQuotaKind::Count
                        && quota.notes == crate::pipeline_report::NOTE_MAX_PER_ROW
                }))
            })
            .count();
        assert_eq!(
            successes, 10,
            "two concurrent writers must fill exactly the ten remaining slots; successes={successes}"
        );
        assert_eq!(
            refusals, 10,
            "all excess concurrent writes must report typed count-quota refusals; refusals={refusals}"
        );
        assert_eq!(
            db.dispatch_note_count(id, None).unwrap(),
            crate::pipeline_report::NOTE_MAX_PER_ROW,
            "concurrent writers must never commit beyond the per-row count quota"
        );
    }

    #[test]
    fn parent_edge_resume_finisher_keeps_a_failed_source_parent() {
        let (db, _dir) = temp_db();
        let source = put_row(&db, "linear:RESUME", "/wt/source");
        db.update_dispatch_status(source, AgentDispatchStatus::Failed)
            .unwrap();
        let finisher = db
            .claim_resume_dispatch(
                source,
                AgentDispatchStatus::Failed,
                pipeline_row("linear:RESUME", "/wt/finisher", "code", None, Some(source)),
                10,
            )
            .unwrap()
            .expect("a failed source remains a valid resume parent");
        assert_eq!(
            db.get_dispatch(finisher).unwrap().unwrap().parent_id,
            Some(source)
        );
    }

    #[test]
    fn stage_artifact_is_stamped_by_claim_put_and_resume() {
        let (db, _dir) = temp_db();
        let put = db
            .put_dispatch_with_parent_check(pipeline_row(
                "linear:PUT",
                "/wt/put",
                "code",
                None,
                None,
            ))
            .unwrap();
        assert_eq!(
            db.get_dispatch(put)
                .unwrap()
                .unwrap()
                .artifact_path
                .as_deref(),
            Some(crate::pipeline_run::artifact_path("linear:PUT", "code", put).as_str())
        );

        let claim = db
            .claim_dispatch_admitted(
                pipeline_row("linear:CLAIM", "/wt/claim", "review", None, None),
                10,
                None,
                None,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get_dispatch(claim)
                .unwrap()
                .unwrap()
                .artifact_path
                .as_deref(),
            Some(crate::pipeline_run::artifact_path("linear:CLAIM", "review", claim).as_str())
        );
        let explicit_claim = db
            .claim_dispatch_admitted(
                pipeline_row(
                    "linear:CLAIM-EXPLICIT",
                    "/wt/claim-explicit",
                    "review",
                    Some("claim-chosen.md"),
                    None,
                ),
                10,
                None,
                None,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get_dispatch(explicit_claim)
                .unwrap()
                .unwrap()
                .artifact_path
                .as_deref(),
            Some("claim-chosen.md")
        );
        let plain_claim = db
            .claim_dispatch_admitted(
                crate::issue::NewDispatch::new("linear:CLAIM-PLAIN", "/wt/claim-plain", "coder"),
                10,
                None,
                None,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get_dispatch(plain_claim).unwrap().unwrap().artifact_path,
            None
        );

        let source = db
            .put_agent_dispatch(pipeline_row(
                "linear:RESUME",
                "/wt/resume",
                "code",
                Some("source.md"),
                None,
            ))
            .unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::Failed)
            .unwrap();
        let finisher = db
            .claim_resume_dispatch(
                source,
                AgentDispatchStatus::Failed,
                pipeline_row("linear:RESUME", "/wt/resume", "code", None, Some(source)),
                10,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get_dispatch(finisher)
                .unwrap()
                .unwrap()
                .artifact_path
                .as_deref(),
            Some(crate::pipeline_run::artifact_path("linear:RESUME", "code", finisher).as_str())
        );
        let explicit_source = db
            .put_agent_dispatch(pipeline_row(
                "linear:RESUME-EXPLICIT",
                "/wt/resume-explicit",
                "code",
                Some("source-explicit.md"),
                None,
            ))
            .unwrap();
        db.update_dispatch_status(explicit_source, AgentDispatchStatus::Failed)
            .unwrap();
        let explicit_finisher = db
            .claim_resume_dispatch(
                explicit_source,
                AgentDispatchStatus::Failed,
                pipeline_row(
                    "linear:RESUME-EXPLICIT",
                    "/wt/resume-explicit",
                    "code",
                    Some("finisher-chosen.md"),
                    Some(explicit_source),
                ),
                10,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get_dispatch(explicit_finisher)
                .unwrap()
                .unwrap()
                .artifact_path
                .as_deref(),
            Some("finisher-chosen.md")
        );
        let plain_source = db
            .put_agent_dispatch(crate::issue::NewDispatch::new(
                "linear:RESUME-PLAIN",
                "/wt/resume-plain",
                "coder",
            ))
            .unwrap();
        db.update_dispatch_status(plain_source, AgentDispatchStatus::Failed)
            .unwrap();
        let plain_finisher = db
            .claim_resume_dispatch(
                plain_source,
                AgentDispatchStatus::Failed,
                crate::issue::NewDispatch::new("linear:RESUME-PLAIN", "/wt/resume-plain", "coder"),
                10,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get_dispatch(plain_finisher)
                .unwrap()
                .unwrap()
                .artifact_path,
            None
        );
    }

    #[test]
    fn stage_artifact_explicit_path_and_plain_rows_are_untouched() {
        let (db, _dir) = temp_db();
        let automatic = db
            .claim_dispatch_admitted(
                pipeline_row("linear:AUTO", "/wt/auto", "code", None, None),
                10,
                None,
                None,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get_dispatch(automatic)
                .unwrap()
                .unwrap()
                .artifact_path
                .as_deref(),
            Some(crate::pipeline_run::artifact_path("linear:AUTO", "code", automatic).as_str())
        );
        let explicit = db
            .put_dispatch_with_parent_check(pipeline_row(
                "linear:EXPLICIT",
                "/wt/explicit",
                "code",
                Some("chosen.md"),
                None,
            ))
            .unwrap();
        assert_eq!(
            db.get_dispatch(explicit)
                .unwrap()
                .unwrap()
                .artifact_path
                .as_deref(),
            Some("chosen.md")
        );
        let plain = db
            .put_dispatch_with_parent_check(crate::issue::NewDispatch::new(
                "linear:PLAIN",
                "/wt/plain",
                "coder",
            ))
            .unwrap();
        assert_eq!(db.get_dispatch(plain).unwrap().unwrap().artifact_path, None);
    }

    #[test]
    fn dispatch_kind_is_written_by_put_for_stage_and_plain_rows() {
        let (db, _dir) = temp_db();
        let stage = db
            .put_agent_dispatch(crate::issue::NewDispatch {
                stage: Some("code"),
                ..crate::issue::NewDispatch::new("linear:KIND-S", "/wt/s", "coder")
            })
            .unwrap();
        let plain = db
            .put_agent_dispatch(crate::issue::NewDispatch::new(
                "linear:KIND-P",
                "/wt/p",
                "coder",
            ))
            .unwrap();
        assert_eq!(db.dispatch_kind(stage).unwrap().as_deref(), Some("stage"));
        assert_eq!(
            db.get_dispatch(stage)
                .unwrap()
                .unwrap()
                .artifact_path
                .as_deref(),
            Some(crate::pipeline_run::artifact_path("linear:KIND-S", "code", stage).as_str())
        );
        assert_eq!(db.dispatch_kind(plain).unwrap().as_deref(), Some("plain"));
        assert_eq!(db.dispatch_kind(i64::MAX).unwrap(), None);
    }

    fn running_row_with_fence(issue: &str) -> (Db, tempfile::TempDir, i64, DoneFence) {
        let (db, dir) = temp_db();
        let id = put_row(&db, issue, "/wt/fence");
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let fence = db.done_fence(id).unwrap().unwrap();
        (db, dir, id, fence)
    }

    fn assert_fence_refused(db: &Db, id: i64, fence: &DoneFence, field: &'static str) {
        let err = db
            .set_dispatch_done_fenced(
                id,
                AgentDispatchStatus::Running,
                fence,
                None,
                LeadProof::Unbound,
            )
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<DoneEvidenceChanged>(),
            Some(&DoneEvidenceChanged { id, field })
        );
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Running
        );
    }

    #[test]
    fn done_fence_refuses_a_republished_run_and_leaves_status_unchanged() {
        let (db, _dir, id, fence) = running_row_with_fence("linear:FENCE-RUN");
        assert!(db.bind_dispatch_session(id, "sess-new").unwrap());
        assert_fence_refused(&db, id, &fence, "run");
    }

    #[test]
    fn done_fence_refuses_a_report_edited_after_the_gate() {
        let (db, _dir, id, fence) = running_row_with_fence("linear:FENCE-REPORT");
        db.set_dispatch_report(id, "PASS: changed").unwrap();
        assert_fence_refused(&db, id, &fence, "report");
    }

    #[test]
    fn done_fence_refuses_an_artifact_stamped_after_the_gate() {
        let (db, _dir) = temp_db();
        let id = db
            .put_agent_dispatch(crate::issue::NewDispatch {
                stage: Some("code"),
                ..crate::issue::NewDispatch::new("linear:FENCE-ART", "/wt/fence", "coder")
            })
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let fence = db.done_fence(id).unwrap().unwrap();
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET artifact_path='other.md' WHERE id=?1",
                [id],
            )
            .unwrap();
        assert_fence_refused(&db, id, &fence, "artifact_path");
    }

    #[test]
    fn done_fence_accepts_an_unchanged_row_and_commits_done() {
        let (db, _dir, id, fence) = running_row_with_fence("linear:FENCE-OK");
        db.set_dispatch_done_fenced(
            id,
            AgentDispatchStatus::Running,
            &fence,
            Some("set-status done: ok"),
            LeadProof::Unbound,
        )
        .unwrap();
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
        let notes = db.dispatch_notes(id, None, 0).unwrap();
        assert!(notes.iter().any(|n| n.text.contains("set-status done: ok")));
    }

    #[test]
    fn done_fence_composes_with_the_status_cas() {
        let (db, _dir, id, fence) = running_row_with_fence("linear:FENCE-CAS");
        db.set_dispatch_status_checked(
            id,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::Abandoned,
            None,
        )
        .unwrap();
        let err = db
            .set_dispatch_done_fenced(
                id,
                AgentDispatchStatus::Running,
                &fence,
                None,
                LeadProof::Unbound,
            )
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<DispatchTransitionConflict>(),
            Some(DispatchTransitionConflict::Stale { .. })
        ));
    }

    #[test]
    fn newest_note_page_is_bounded_ordered_and_counted_in_sql() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:NOTES", "/wt/x");
        for text in ["a", "b", "c", "d"] {
            db.append_dispatch_note(id, text).unwrap();
        }
        db.conn()
            .execute(
                "UPDATE agent_dispatch_notes SET created_at_ms=10 WHERE dispatch_id=?1",
                [id],
            )
            .unwrap();
        let page = db.newest_dispatch_notes(id, None, 2).unwrap();
        assert_eq!(
            page.iter()
                .map(|note| note.text.as_str())
                .collect::<Vec<_>>(),
            ["c", "d"]
        );
        assert!(
            page[0].id < page[1].id,
            "ties use id as a stable tiebreaker"
        );
        let since_page = db.newest_dispatch_notes(id, Some(9), 2).unwrap();
        assert_eq!(since_page, page);
        assert_eq!(
            db.newest_dispatch_notes(id, None, usize::MAX)
                .unwrap()
                .len(),
            4
        );
        assert_eq!(db.dispatch_note_count(id, None).unwrap(), 4);
        assert_eq!(db.dispatch_note_count(id, Some(9)).unwrap(), 4);
        assert_eq!(db.dispatch_note_count(id, Some(10)).unwrap(), 0);
        assert_eq!(db.newest_dispatch_notes(id, None, 0).unwrap().len(), 0);
    }

    #[test]
    fn dispatch_note_queries_use_the_existing_index() {
        fn assert_uses_index<P: rusqlite::Params>(db: &Db, sql: &str, params: P) {
            let mut stmt = db
                .conn()
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let details = stmt
                .query_map(params, |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert!(
                details
                    .iter()
                    .any(|detail| detail.contains("idx_dispatch_notes_dispatch")),
                "query plan does not use idx_dispatch_notes_dispatch: {details:?}"
            );
            assert!(
                details.iter().all(|detail| !detail.contains("TEMP B-TREE")),
                "query plan creates a temporary b-tree: {details:?}"
            );
        }

        let db = Db::open_memory().unwrap();
        assert_uses_index(&db, DISPATCH_NOTE_COUNT_SQL, rusqlite::params![1_i64]);
        assert_uses_index(
            &db,
            DISPATCH_NOTE_COUNT_SINCE_SQL,
            rusqlite::params![1_i64, 0_i64],
        );
        assert_uses_index(
            &db,
            NEWEST_DISPATCH_NOTES_SQL,
            rusqlite::params![1_i64, 20_i64],
        );
        assert_uses_index(
            &db,
            NEWEST_DISPATCH_NOTES_SINCE_SQL,
            rusqlite::params![1_i64, 0_i64, 20_i64],
        );
    }

    #[test]
    fn terminal_status_resolves_the_lanes_attention_rows() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-7", "/wt/lane");
        let escalation = format!("escalation:{id}@abcdefg:awaiting-approval");
        let other_lane = format!("escalation:{}@abcdefg:awaiting-approval", id + 100);
        db.put_notification(
            "agent_attention",
            &escalation,
            "Pipeline lane needs you",
            "/wt/lane",
        )
        .unwrap();
        db.put_notification(
            "agent_attention",
            "agent-hook:claude@/wt/lane",
            "needs",
            "/wt/lane",
        )
        .unwrap();
        db.put_notification("agent_attention", &other_lane, "other lane", "/wt/other")
            .unwrap();
        db.put_notification("agent_attention", "0123456789abcdef", "hand", "/wt/lane")
            .unwrap();
        let unread = |db: &Db| db.get_unread_notifications().unwrap().len();
        db.update_dispatch_status_with_note(id, AgentDispatchStatus::WaitingHuman, "parked")
            .unwrap();
        assert_eq!(unread(&db), 4, "a non-terminal status resolves nothing");
        db.update_dispatch_status_with_note(id, AgentDispatchStatus::Failed, "gave up")
            .unwrap();
        let left: Vec<String> = db
            .get_unread_notifications()
            .unwrap()
            .into_iter()
            .map(|n| n.source_ref)
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(left.contains(&other_lane), "another lane's row stays");
        assert!(
            left.contains(&"0123456789abcdef".to_string()),
            "a session hand stays"
        );
    }

    #[test]
    fn status_and_reason_commit_together() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-6", "/wt/x");
        db.update_dispatch_status_with_note(id, AgentDispatchStatus::Failed, "why it failed")
            .unwrap();
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Failed
        );
        assert_eq!(
            db.dispatch_notes(id, None, 0).unwrap()[0].text,
            "why it failed"
        );
    }

    #[test]
    fn stale_status_compare_and_set_preserves_the_newer_decision() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-7", "/wt/x");
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Abandoned)
            .unwrap();

        assert!(
            !db.compare_and_set_dispatch_status(
                id,
                AgentDispatchStatus::Running,
                AgentDispatchStatus::Done,
                Some("stale reap"),
            )
            .unwrap()
        );
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Abandoned
        );
        assert!(db.dispatch_notes(id, None, 0).unwrap().is_empty());
    }

    #[test]
    fn successful_status_compare_and_set_commits_its_note_and_missing_rows_error() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-CAS", "/wt/x");
        assert!(
            db.compare_and_set_dispatch_status(
                id,
                AgentDispatchStatus::Queued,
                AgentDispatchStatus::Running,
                Some("worker published"),
            )
            .unwrap()
        );
        assert_eq!(
            db.dispatch_notes(id, None, 0).unwrap()[0].text,
            "worker published"
        );
        let error = db
            .update_dispatch_status_with_note(99_999, AgentDispatchStatus::Failed, "cannot exist")
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("roster row 99999 does not exist")
        );
        assert!(db.dispatch_run_ref(99_999).unwrap().is_none());
    }

    #[test]
    fn transport_retry_updates_are_expected_state_transitions() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-8", "/wt/x");
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();

        assert!(
            db.compare_and_set_dispatch_retry_park(
                id,
                AgentDispatchStatus::Running,
                "transport: retry 1",
            )
            .unwrap()
        );
        let parked = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(parked.status, AgentDispatchStatus::WaitingHuman);
        assert_eq!(parked.note.as_deref(), Some("transport: retry 1"));

        assert!(
            db.compare_and_set_dispatch_status(
                id,
                AgentDispatchStatus::WaitingHuman,
                AgentDispatchStatus::Spawning,
                None,
            )
            .unwrap()
        );
        db.update_dispatch_status(id, AgentDispatchStatus::Done)
            .unwrap();
        assert!(
            !db.compare_and_set_dispatch_retry_run(
                id,
                AgentDispatchStatus::Spawning,
                "replacement",
                "artifact.md",
            )
            .unwrap()
        );
        let closed = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(closed.status, AgentDispatchStatus::Done);
        assert_ne!(closed.session_id.as_deref(), Some("replacement"));
        assert!(
            !db.compare_and_set_dispatch_retry_park(
                id,
                AgentDispatchStatus::Running,
                "stale transport observer",
            )
            .unwrap()
        );
        let still_closed = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(still_closed.status, AgentDispatchStatus::Done);
        assert_eq!(still_closed.note.as_deref(), Some("transport: retry 1"));
    }

    fn pipeline_row<'a>(
        issue_id: &'a str,
        worktree: &'a str,
        stage: &'a str,
        artifact: Option<&'a str>,
        parent_id: Option<i64>,
    ) -> crate::issue::NewDispatch<'a> {
        crate::issue::NewDispatch {
            stage: Some(stage),
            artifact_path: artifact,
            parent_id,
            ..crate::issue::NewDispatch::new(issue_id, worktree, "claude")
        }
    }

    #[test]
    fn resume_claim_reconciles_active_source_and_creates_one_finisher_atomically() {
        let (db, _dir) = temp_db();
        let source = db
            .put_agent_dispatch(pipeline_row(
                "linear:X-RESUME",
                "/wt/resume",
                "code",
                Some("old.md"),
                None,
            ))
            .unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::Running)
            .unwrap();
        stamp_exited(&db, source);

        let finisher = db
            .claim_resume_dispatch(
                source,
                AgentDispatchStatus::Running,
                pipeline_row("linear:X-RESUME", "/wt/resume", "code", None, Some(source)),
                1,
            )
            .unwrap()
            .expect("the reconciled source frees the only slot");

        let source_row = db.get_dispatch(source).unwrap().unwrap();
        assert_eq!(source_row.status, AgentDispatchStatus::Failed);
        assert_eq!(
            db.dispatch_notes(source, None, 0).unwrap()[0].text,
            "superseded by a --resume-work finisher dispatch"
        );
        let finisher_row = db.get_dispatch(finisher).unwrap().unwrap();
        assert_eq!(finisher_row.status, AgentDispatchStatus::Queued);
        assert_eq!(finisher_row.parent_id, Some(source));
    }

    #[test]
    fn resume_claim_policy_refusal_rolls_back_source_reconciliation_and_note() {
        let (db, _dir) = temp_db();
        let source = db
            .put_agent_dispatch(pipeline_row(
                "linear:X-RESUME",
                "/wt/resume",
                "code",
                Some("old.md"),
                None,
            ))
            .unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::Running)
            .unwrap();
        stamp_exited(&db, source);
        let occupant = db
            .put_agent_dispatch(pipeline_row(
                "linear:X-OTHER",
                "/wt/other",
                "code",
                Some("other.md"),
                None,
            ))
            .unwrap();
        db.update_dispatch_status(occupant, AgentDispatchStatus::Running)
            .unwrap();

        let decision = db
            .claim_resume_dispatch(
                source,
                AgentDispatchStatus::Running,
                pipeline_row("linear:X-RESUME", "/wt/resume", "code", None, Some(source)),
                1,
            )
            .unwrap()
            .expect_err("the other row consumes the only stage slot");
        assert_eq!(
            decision,
            crate::pipeline_claim::ClaimDecision::AtCapacity {
                occupied: 1,
                limit: 1,
                stale: 0,
            }
        );
        assert_eq!(
            db.get_dispatch(source).unwrap().unwrap().status,
            AgentDispatchStatus::Running,
            "the refused transaction restores the source"
        );
        assert!(db.dispatch_notes(source, None, 0).unwrap().is_empty());
        assert_eq!(db.list_dispatches().unwrap().len(), 2);
    }

    #[test]
    fn resume_claim_accepts_a_terminal_source_without_rewriting_its_verdict() {
        let (db, _dir) = temp_db();
        let source = db
            .put_agent_dispatch(pipeline_row(
                "linear:X-CLOSED",
                "/wt/closed",
                "code",
                Some("old.md"),
                None,
            ))
            .unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::Done)
            .unwrap();

        let finisher = db
            .claim_resume_dispatch(
                source,
                AgentDispatchStatus::Done,
                pipeline_row("linear:X-CLOSED", "/wt/closed", "code", None, Some(source)),
                1,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get_dispatch(source).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
        assert!(db.dispatch_notes(source, None, 0).unwrap().is_empty());
        assert_eq!(
            db.get_dispatch(finisher).unwrap().unwrap().parent_id,
            Some(source)
        );
    }

    #[test]
    fn resume_claim_rejects_a_stale_or_missing_source_without_inserting() {
        let (db, _dir) = temp_db();
        let source = db
            .put_agent_dispatch(pipeline_row(
                "linear:X-STALE",
                "/wt/stale",
                "code",
                Some("old.md"),
                None,
            ))
            .unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::Abandoned)
            .unwrap();
        let new = || pipeline_row("linear:X-STALE", "/wt/stale", "code", None, Some(source));

        let stale = db
            .claim_resume_dispatch(source, AgentDispatchStatus::Running, new(), 1)
            .unwrap_err();
        assert!(matches!(
            stale.downcast_ref::<ResumeDispatchConflict>(),
            Some(ResumeDispatchConflict::SourceStatusChanged {
                source_id: id,
                expected: AgentDispatchStatus::Running,
                actual: AgentDispatchStatus::Abandoned,
            }) if *id == source
        ));
        assert!(
            stale
                .to_string()
                .contains("changed from running to abandoned")
        );
        let missing = db
            .claim_resume_dispatch(99_999, AgentDispatchStatus::Running, new(), 1)
            .unwrap_err();
        assert!(missing.downcast_ref::<ResumeDispatchConflict>().is_none());
        assert!(missing.to_string().contains("dispatch 99999 disappeared"));
        assert_eq!(db.list_dispatches().unwrap().len(), 1);
    }

    #[test]
    fn resume_claim_refuses_a_source_relaunched_after_preflight() {
        for status in [AgentDispatchStatus::Running, AgentDispatchStatus::Spawning] {
            let (db, _dir) = temp_db();
            let source = db
                .put_agent_dispatch(pipeline_row(
                    "linear:X-RELAUNCH",
                    "/wt/relaunch",
                    "code",
                    Some("old.md"),
                    None,
                ))
                .unwrap();
            db.update_dispatch_status(source, status).unwrap();
            // Preflight sees an exited run...
            let observed = db.dispatch_run_ref(source).unwrap().unwrap();
            assert_eq!(
                db.stamp_dispatch_exit(&observed, Some(1)).unwrap(),
                ExitStamp::Stamped
            );
            // ...then a retry-park and republish relaunches it in the gap:
            // same status, new session, bumped run_gen, exit pair cleared.
            db.conn()
                .execute(
                    "UPDATE agent_dispatches SET session_id='relaunched', \
                     run_gen=run_gen+1, exit_code=NULL, exited_at_ms=NULL WHERE id=?1",
                    [source],
                )
                .unwrap();
            let new = || {
                pipeline_row(
                    "linear:X-RELAUNCH",
                    "/wt/relaunch",
                    "code",
                    None,
                    Some(source),
                )
            };

            let error = db
                .claim_resume_dispatch(source, status, new(), 2)
                .unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref::<ResumeDispatchConflict>(),
                    Some(ResumeDispatchConflict::SourceRunLive { source_id, status: s })
                        if *source_id == source && *s == status
                ),
                "{error}"
            );
            assert!(error.to_string().contains("no exit stamp"), "{error}");
            let row = db.get_dispatch(source).unwrap().unwrap();
            assert_eq!(row.status, status, "the live run must not be failed");
            assert!(db.dispatch_notes(source, None, 0).unwrap().is_empty());
            assert_eq!(db.list_dispatches().unwrap().len(), 1);

            // Once the replacement run exits too, the source resumes.
            let relaunched = db.dispatch_run_ref(source).unwrap().unwrap();
            db.stamp_dispatch_exit(&relaunched, Some(1)).unwrap();
            let finisher = db
                .claim_resume_dispatch(source, status, new(), 2)
                .unwrap()
                .unwrap();
            assert_eq!(
                db.get_dispatch(source).unwrap().unwrap().status,
                AgentDispatchStatus::Failed
            );
            assert_eq!(
                db.get_dispatch(finisher).unwrap().unwrap().parent_id,
                Some(source)
            );
        }
    }

    #[test]
    fn failed_commit_releases_the_write_transaction() {
        let db = Db::open_memory().unwrap();
        let id = db
            .put_agent_dispatch(pipeline_row(
                "linear:X-COMMIT",
                "/wt/commit",
                "code",
                None,
                None,
            ))
            .unwrap();
        // A deferred foreign-key violation is only reported by COMMIT, and
        // SQLite keeps the transaction open after that failure, exactly like a
        // BUSY commit.
        db.conn()
            .execute_batch(
                "PRAGMA foreign_keys=ON; \
                 CREATE TEMP TABLE commit_parent(id INTEGER PRIMARY KEY); \
                 CREATE TEMP TABLE commit_child(pid INTEGER REFERENCES commit_parent(id) \
                     DEFERRABLE INITIALLY DEFERRED); \
                 CREATE TEMP TRIGGER fail_commit AFTER UPDATE ON agent_dispatches \
                 BEGIN INSERT INTO commit_child VALUES (999); END;",
            )
            .unwrap();

        let commit_error = db
            .set_dispatch_status_checked(
                id,
                AgentDispatchStatus::Queued,
                AgentDispatchStatus::Running,
                None,
            )
            .unwrap_err();
        assert!(
            commit_error
                .to_string()
                .contains("FOREIGN KEY constraint failed"),
            "expected the deferred foreign-key violation from COMMIT, got: {commit_error}"
        );
        assert!(
            db.conn().is_autocommit(),
            "a failed COMMIT must not leave the connection inside the transaction"
        );
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Queued
        );

        db.conn()
            .execute_batch("DROP TRIGGER temp.fail_commit")
            .unwrap();
        db.set_dispatch_status_checked(
            id,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Running,
            None,
        )
        .unwrap();
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Running
        );
    }

    #[test]
    fn resume_claim_refuses_a_foreign_parent_that_fails_validation() {
        let cases = [
            (None, ParentEdgeReason::Missing),
            (Some("cross-issue"), ParentEdgeReason::CrossIssue),
            (
                Some("abandoned"),
                ParentEdgeReason::Ineligible(AgentDispatchStatus::Abandoned),
            ),
        ];
        for (parent_kind, expected_reason) in cases {
            let (db, _dir) = temp_db();
            let source = db
                .put_agent_dispatch(pipeline_row("linear:X-RES", "/wt/res", "code", None, None))
                .unwrap();
            db.update_dispatch_status(source, AgentDispatchStatus::Running)
                .unwrap();
            stamp_exited(&db, source);
            let parent = match parent_kind {
                None => 99_999,
                Some("cross-issue") => put_row(&db, "linear:OTHER", "/wt/other"),
                Some("abandoned") => {
                    let id = put_row(&db, "linear:X-RES", "/wt/abandoned");
                    db.update_dispatch_status(id, AgentDispatchStatus::Abandoned)
                        .unwrap();
                    id
                }
                Some(_) => unreachable!(),
            };
            let before = db.list_dispatches().unwrap().len();
            let error = db
                .claim_resume_dispatch(
                    source,
                    AgentDispatchStatus::Running,
                    pipeline_row("linear:X-RES", "/wt/res", "code", None, Some(parent)),
                    4,
                )
                .unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<ParentDispatchConflict>()
                    .map(|conflict| conflict.reason.clone()),
                Some(expected_reason.clone()),
                "parent={parent}; error={error}"
            );
            assert_eq!(
                db.get_dispatch(source).unwrap().unwrap().status,
                AgentDispatchStatus::Running
            );
            assert!(db.dispatch_notes(source, None, 0).unwrap().is_empty());
            assert_eq!(db.list_dispatches().unwrap().len(), before);
        }
    }

    #[test]
    fn resume_claim_keeps_the_source_as_parent() {
        let (db, _dir) = temp_db();
        let source = db
            .put_agent_dispatch(pipeline_row("linear:X-RES", "/wt/res", "code", None, None))
            .unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::Failed)
            .unwrap();

        let finisher = db
            .claim_resume_dispatch(
                source,
                AgentDispatchStatus::Failed,
                pipeline_row("linear:X-RES", "/wt/res", "code", None, Some(source)),
                4,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            db.get_dispatch(finisher).unwrap().unwrap().parent_id,
            Some(source)
        );
    }

    #[test]
    fn retry_park_run_refuses_a_republished_run() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:P-1", "/wt/p");
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        db.stamp_dispatch_run(id, "old", "a.md").unwrap();
        let old = db.dispatch_run_ref(id).unwrap().unwrap();
        // The row is republished to a newer run after the exit was classified.
        db.stamp_dispatch_run(id, "new", "a.md").unwrap();
        assert!(
            !db.compare_and_set_dispatch_retry_park_run(&old, AgentDispatchStatus::Running, "n")
                .unwrap()
        );
        let row = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(
            row.status,
            AgentDispatchStatus::Running,
            "new run untouched"
        );
        assert_eq!(row.note, None);
        let new = db.dispatch_run_ref(id).unwrap().unwrap();
        assert!(
            db.compare_and_set_dispatch_retry_park_run(&new, AgentDispatchStatus::Running, "n")
                .unwrap()
        );
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::WaitingHuman
        );
    }

    #[test]
    fn native_session_id_is_fenced_by_run_generation_and_cleared_on_republish() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:N-1", "/wt/n");
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        db.stamp_dispatch_run(id, "sess-1", "a.md").unwrap();
        let first = db.dispatch_run_ref(id).unwrap().unwrap();
        assert_eq!(db.dispatch_native_session(&first).unwrap(), None);
        assert!(!db.set_dispatch_native_session(&first, "").unwrap());
        assert!(db.set_dispatch_native_session(&first, "native-1").unwrap());
        // Written once per run: a second id never replaces the first.
        assert!(!db.set_dispatch_native_session(&first, "native-x").unwrap());
        assert_eq!(
            db.dispatch_native_session(&first).unwrap().as_deref(),
            Some("native-1")
        );

        // A republication bumps the generation and clears the id in the same
        // UPDATE; the replaced run can neither read nor write.
        db.stamp_dispatch_run(id, "sess-1", "a.md").unwrap();
        let second = db.dispatch_run_ref(id).unwrap().unwrap();
        assert!(second.run_gen > first.run_gen);
        assert_eq!(db.dispatch_native_session(&second).unwrap(), None);
        assert_eq!(db.dispatch_native_session(&first).unwrap(), None);
        assert!(!db.set_dispatch_native_session(&first, "stale").unwrap());
        assert!(db.set_dispatch_native_session(&second, "native-2").unwrap());

        // The retry publication clears it too.
        assert!(
            db.compare_and_set_dispatch_retry_park(id, AgentDispatchStatus::Running, "t")
                .unwrap()
        );
        assert!(
            db.compare_and_set_dispatch_status(
                id,
                AgentDispatchStatus::WaitingHuman,
                AgentDispatchStatus::Spawning,
                None,
            )
            .unwrap()
        );
        assert!(
            db.compare_and_set_dispatch_retry_run(
                id,
                AgentDispatchStatus::Spawning,
                "sess-2",
                "a.md"
            )
            .unwrap()
        );
        let third = db.dispatch_run_ref(id).unwrap().unwrap();
        assert_eq!(db.dispatch_native_session(&third).unwrap(), None);
        assert_eq!(db.dispatch_native_session(&second).unwrap(), None);
    }

    #[test]
    fn native_session_id_is_cleared_when_a_session_is_bound_and_on_publish() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:N-2", "/wt/n2");
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET native_session_id='leftover' WHERE id=?1",
                [id],
            )
            .unwrap();
        assert!(db.bind_dispatch_session(id, "sess-b").unwrap());
        let bound = db.dispatch_run_ref(id).unwrap().unwrap();
        assert_eq!(db.dispatch_native_session(&bound).unwrap(), None);
        assert_eq!(db.dispatch_native_session(&run).unwrap(), None);
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET native_session_id='leftover' WHERE id=?1",
                [id],
            )
            .unwrap();
        db.publish_dispatch_run(id, "sess-c", "c.md").unwrap();
        let published = db.dispatch_run_ref(id).unwrap().unwrap();
        assert_eq!(db.dispatch_native_session(&published).unwrap(), None);
    }

    #[test]
    fn binding_a_session_clears_the_legacy_runs_exit_stamp() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-BIND", "/wt/bind");
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        // An identity-less (legacy) exit stamps the session-less run.
        let legacy_run = db.dispatch_run_ref(id).unwrap().unwrap();
        assert_eq!(legacy_run.session_id, "");
        assert_eq!(
            db.stamp_dispatch_exit(&legacy_run, Some(1)).unwrap(),
            ExitStamp::Stamped
        );

        // A relaunch binds its daemon session: that is a new run, and the old
        // run's exit must not make the live worker read as exited.
        assert!(db.bind_dispatch_session(id, "bound-session").unwrap());
        let bound = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(bound.exit_code, None);
        assert_eq!(bound.exited_at_ms, None);

        // The bound run's own exit is recorded rather than read as a repeat.
        let bound_run = db.dispatch_run_ref(id).unwrap().unwrap();
        assert!(bound_run.run_gen > legacy_run.run_gen);
        assert_eq!(
            db.stamp_dispatch_exit(&bound_run, Some(0)).unwrap(),
            ExitStamp::Stamped
        );
        assert_eq!(db.get_dispatch(id).unwrap().unwrap().exit_code, Some(0));
    }

    /// A `running` row whose first session `s1` is bound by daemon `d1`.
    fn watched_run(db: &Db) -> crate::issue::DispatchRunRef {
        let id = put_row(db, "linear:THE-4636", "/wt/4636");
        assert!(
            db.bind_dispatch_session_in_epoch(id, "s1", Some("d1"))
                .unwrap()
        );
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        db.dispatch_run_ref(id).unwrap().unwrap()
    }

    #[test]
    fn a_retry_never_replaces_a_newer_reservation() {
        let (db, _dir) = temp_db();
        let first = watched_run(&db);
        let reserved = db
            .reserve_dispatch_retry(&first, Some(1), "retrying")
            .unwrap()
            .expect("reserved");
        let row = db.get_dispatch(first.id).unwrap().unwrap();
        assert_eq!(row.status, AgentDispatchStatus::Spawning);
        assert_eq!(row.session_id.unwrap_or_default(), "");
        assert_eq!(row.exit_code, Some(1), "the observed exit is recorded");

        // A competitor publishes a newer run and reserves the row again.
        let newer = db
            .publish_dispatch_retry(&reserved, "s-newer")
            .unwrap()
            .expect("published");
        assert_eq!(db.dispatch_run_ref(first.id).unwrap().unwrap(), newer);
        let newer = db
            .reserve_dispatch_retry(&newer, Some(1), "retrying again")
            .unwrap()
            .expect("reserved again");

        assert_eq!(db.publish_dispatch_retry(&reserved, "s2").unwrap(), None);
        assert!(
            !db.close_dispatch_retry_reservation(
                &reserved,
                "s1",
                AgentDispatchStatus::Failed,
                "stale",
            )
            .unwrap()
        );
        assert_eq!(db.dispatch_run_ref(first.id).unwrap().unwrap(), newer);
        assert_eq!(
            db.get_dispatch(first.id).unwrap().unwrap().status,
            AgentDispatchStatus::Spawning
        );
        assert!(
            db.publish_dispatch_retry(&newer, "s3").unwrap().is_some(),
            "the newer reservation is still its owner's"
        );
    }

    #[test]
    fn a_retry_takes_back_a_daemon_park_but_not_a_supervisors() {
        type Run = crate::issue::DispatchRunRef;
        let (db, _dir) = temp_db();
        let reserve = |run: &Run| {
            db.reserve_dispatch_retry(run, Some(1), "retrying")
                .unwrap()
                .is_some()
        };
        let reap = |run: &Run| {
            assert!(
                db.compare_and_set_dispatch_status_run(
                    run,
                    AgentDispatchStatus::Running,
                    AgentDispatchStatus::WaitingHuman,
                    Some("reaped (daemon): worker vanished"),
                )
                .unwrap()
            );
        };
        let settle = |run: &Run| {
            db.stamp_dispatch_exit(run, Some(1)).unwrap();
            assert!(
                db.compare_and_set_dispatch_retry_settle_run(
                    run,
                    AgentDispatchStatus::Running,
                    crate::issue::UNCLASSIFIED_EXIT_NOTE,
                )
                .unwrap()
            );
        };

        let reaped = watched_run(&db);
        reap(&reaped);
        assert!(reserve(&reaped), "the reaper's park is the daemon's");
        let settled = watched_run(&db);
        settle(&settled);
        assert!(reserve(&settled), "the exit handler's park is the daemon's");
        // The reclaimed note cannot make a later supervisor park look like one.
        db.update_dispatch_status(settled.id, AgentDispatchStatus::WaitingHuman)
            .unwrap();
        let held = db.dispatch_run_ref(settled.id).unwrap().unwrap();
        assert_eq!(db.publish_dispatch_retry(&held, "s2").unwrap(), None);

        // `set-status waiting_human` without `--why`, then with it over each
        // kind of daemon park.
        let bare = watched_run(&db);
        db.stamp_dispatch_exit(&bare, Some(1)).unwrap();
        db.update_dispatch_status(bare.id, AgentDispatchStatus::WaitingHuman)
            .unwrap();
        assert!(!reserve(&bare));
        for park in [&reap as &dyn Fn(&Run), &settle] {
            let explained = watched_run(&db);
            park(&explained);
            db.update_dispatch_status_with_note(
                explained.id,
                AgentDispatchStatus::WaitingHuman,
                "set-status waiting_human: hold this",
            )
            .unwrap();
            assert!(!reserve(&explained), "a later decision wins");
        }
        // A supervisor who re-affirms a reaper park moves the status time.
        let reaffirmed = watched_run(&db);
        reap(&reaffirmed);
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET status_changed_at_ms=?1 WHERE id=?2",
                rusqlite::params![i64::MAX, reaffirmed.id],
            )
            .unwrap();
        assert!(!reserve(&reaffirmed));
    }

    #[test]
    fn closing_a_reservation_restores_the_first_session() {
        let (db, _dir) = temp_db();
        for (verdict, closed, want) in [
            (None, true, AgentDispatchStatus::Failed),
            (
                Some(AgentDispatchStatus::Abandoned),
                false,
                AgentDispatchStatus::Abandoned,
            ),
        ] {
            let first = watched_run(&db);
            let reserved = db
                .reserve_dispatch_retry(&first, Some(1), "retrying")
                .unwrap()
                .expect("reserved");
            if let Some(verdict) = verdict {
                db.update_dispatch_status(first.id, verdict).unwrap();
            }
            assert_eq!(
                db.close_dispatch_retry_reservation(
                    &reserved,
                    "s1",
                    AgentDispatchStatus::Failed,
                    "exited 1",
                )
                .unwrap(),
                closed
            );
            assert_eq!(db.get_dispatch(first.id).unwrap().unwrap().status, want);
            assert_eq!(db.dispatch_run_ref(first.id).unwrap().unwrap(), first);
        }
    }

    #[test]
    fn a_retried_run_clears_only_the_previous_runs_exit_stamp() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-9", "/wt/x");
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let first_run = db.dispatch_run_ref(id).unwrap().unwrap();
        assert_eq!(
            db.stamp_dispatch_exit(&first_run, Some(7)).unwrap(),
            ExitStamp::Stamped
        );
        assert!(
            db.compare_and_set_dispatch_retry_park(
                id,
                AgentDispatchStatus::Running,
                "transport: retry 1",
            )
            .unwrap()
        );
        assert!(
            db.compare_and_set_dispatch_status(
                id,
                AgentDispatchStatus::WaitingHuman,
                AgentDispatchStatus::Spawning,
                None,
            )
            .unwrap()
        );
        assert!(
            db.compare_and_set_dispatch_retry_run(
                id,
                AgentDispatchStatus::Spawning,
                "replacement",
                "artifact.md",
            )
            .unwrap()
        );
        let relaunched = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(relaunched.status, AgentDispatchStatus::Running);
        assert_eq!(relaunched.exit_code, None);
        assert_eq!(relaunched.exited_at_ms, None);

        // THE-238: the replaced run's exit, delivered late (a duplicate
        // observer, or an event reordered behind the retry publication), must
        // not close the run that replaced it.
        let second_run = db.dispatch_run_ref(id).unwrap().unwrap();
        assert_eq!(second_run.session_id, "replacement");
        assert!(second_run.run_gen > first_run.run_gen);
        assert_eq!(
            db.stamp_dispatch_exit(&first_run, Some(7)).unwrap(),
            ExitStamp::Stale
        );
        let still_live = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(still_live.exit_code, None);
        assert_eq!(still_live.exited_at_ms, None);
        // The live run stamps once; a duplicate observation changes nothing.
        assert_eq!(
            db.stamp_dispatch_exit(&second_run, Some(0)).unwrap(),
            ExitStamp::Stamped
        );
        let stamped_at = db.get_dispatch(id).unwrap().unwrap().exited_at_ms;
        assert_eq!(
            db.stamp_dispatch_exit(&second_run, Some(9)).unwrap(),
            ExitStamp::AlreadyStamped
        );
        let after = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(after.exit_code, Some(0));
        assert_eq!(after.exited_at_ms, stamped_at);
    }

    #[test]
    fn status_cas_run_fence_rejects_a_relaunched_run() {
        // THE-267: a plan built against run N must not park run N+1, even when
        // the relaunch reuses the session id and the status is unchanged.
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-11", "/wt/x");
        db.stamp_dispatch_run(id, "sess-a", "a.md").unwrap();
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let observed = db.dispatch_run_ref(id).unwrap().unwrap();
        db.stamp_dispatch_run(id, "sess-a", "a.md").unwrap();
        assert!(
            !db.compare_and_set_dispatch_status_run(
                &observed,
                AgentDispatchStatus::Running,
                AgentDispatchStatus::WaitingHuman,
                Some("reaped"),
            )
            .unwrap()
        );
        let row = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(row.status, AgentDispatchStatus::Running);
        assert!(db.dispatch_notes(id, None, 0).unwrap().is_empty());
        let current = db.dispatch_run_ref(id).unwrap().unwrap();
        assert!(
            db.compare_and_set_dispatch_status_run(
                &current,
                AgentDispatchStatus::Running,
                AgentDispatchStatus::WaitingHuman,
                Some("reaped"),
            )
            .unwrap()
        );
    }

    #[test]
    fn exit_stamp_is_fenced_by_generation_even_with_the_same_session() {
        // A relaunch that republishes the SAME session id still bumps run_gen,
        // so a run resolved before the relaunch cannot stamp the one after.
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-10", "/wt/x");
        db.stamp_dispatch_run(id, "sess-same", "a.md").unwrap();
        let before = db.dispatch_run_ref(id).unwrap().unwrap();
        db.stamp_dispatch_run(id, "sess-same", "a.md").unwrap();
        assert_eq!(
            db.stamp_dispatch_exit(&before, Some(0)).unwrap(),
            ExitStamp::Stale
        );
        let gone = crate::issue::DispatchRunRef {
            id: 99_999,
            ..before
        };
        assert_eq!(
            db.stamp_dispatch_exit(&gone, Some(1)).unwrap(),
            ExitStamp::Missing
        );
    }

    #[test]
    fn dispatch_notes_filters_by_since_and_caps() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-3", "/wt/x");
        let _n1 = db.append_dispatch_note(id, "early").unwrap();
        // Read the timestamp of the first note so we can filter strictly after it.
        let n1_ts = db.dispatch_notes(id, None, 0).unwrap()[0].created_at_ms;
        // Wait for a distinct millisecond so the strict `since` filter is
        // observable without imposing a human-scale delay on the test.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let _n2 = db.append_dispatch_note(id, "late").unwrap();

        // Filter by since: only "late" should return (created_at_ms > n1_ts)
        let filtered = db.dispatch_notes(id, Some(n1_ts), 0).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].text, "late");

        // Cap at 1
        let capped = db.dispatch_notes(id, None, 1).unwrap();
        assert_eq!(capped.len(), 1);
        assert_eq!(capped[0].text, "early");
    }

    #[test]
    fn set_report_overwrites() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-4", "/wt/x");
        db.set_dispatch_report(id, "first").unwrap();
        db.set_dispatch_report(id, "second").unwrap();
        let row = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(row.report.as_deref(), Some("second"));
    }

    #[test]
    fn db_writes_reapply_hostile_text_policy() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:X-5", "/wt/x");
        db.set_dispatch_report(id, "before\x1b[2J\nafter\r")
            .unwrap();
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().report.as_deref(),
            Some("before\u{fffd}[2J\nafter")
        );
        db.append_dispatch_note(id, "first\nsecond\x07").unwrap();
        assert_eq!(
            db.dispatch_notes(id, None, 0).unwrap()[0].text,
            "first second\u{fffd}"
        );
    }

    #[test]
    fn set_status_transition_table_covers_every_pair() {
        use AgentDispatchStatus::*;
        let statuses = [
            Queued,
            Spawning,
            Running,
            WaitingHuman,
            PrOpen,
            Merged,
            Landed,
            Superseded,
            Abandoned,
            Keep,
            Done,
            Failed,
            Unknown,
        ];
        for from in statuses {
            for to in statuses {
                let expected = matches!(
                    (from, to),
                    (
                        Queued,
                        Spawning
                            | Running
                            | WaitingHuman
                            | PrOpen
                            | Superseded
                            | Abandoned
                            | Keep
                            | Failed
                    ) | (
                        Spawning,
                        Spawning
                            | Running
                            | WaitingHuman
                            | PrOpen
                            | Done
                            | Superseded
                            | Abandoned
                            | Keep
                            | Failed
                    ) | (
                        Running,
                        Spawning
                            | Running
                            | WaitingHuman
                            | PrOpen
                            | Done
                            | Landed
                            | Superseded
                            | Abandoned
                            | Keep
                            | Failed
                    ) | (
                        WaitingHuman,
                        Spawning
                            | Running
                            | WaitingHuman
                            | PrOpen
                            | Done
                            | Superseded
                            | Abandoned
                            | Keep
                            | Failed
                    ) | (
                        PrOpen,
                        Spawning
                            | Running
                            | WaitingHuman
                            | PrOpen
                            | Merged
                            | Landed
                            | Superseded
                            | Abandoned
                            | Keep
                            | Failed
                    ) | (Merged, Merged)
                        | (Merged, Landed | Superseded | Keep)
                        | (Abandoned, Abandoned)
                        | (Done, Done | Merged | Landed | Superseded | Abandoned | Keep)
                        | (Failed, Failed | Done | Superseded | Abandoned | Keep)
                        | (Landed, Landed)
                        | (Superseded, Superseded)
                        | (Keep, Keep)
                        | (Unknown, Failed | Abandoned)
                );
                assert_eq!(
                    set_status_transition_allowed(from, to),
                    expected,
                    "transition {} -> {}",
                    from.as_str(),
                    to.as_str()
                );
            }
        }
    }

    #[test]
    fn run_fenced_and_retry_writers_refuse_terminal_resurrection() {
        let db = Db::open_memory().unwrap();
        let id = put_row(&db, "linear:THE-242-FENCED", "/wt/fenced");
        db.update_dispatch_status(id, AgentDispatchStatus::Done)
            .unwrap();
        let run = db.dispatch_run_ref(id).unwrap().unwrap();

        let results = [
            db.compare_and_set_dispatch_status_run(
                &run,
                AgentDispatchStatus::Done,
                AgentDispatchStatus::Running,
                None,
            ),
            db.compare_and_set_dispatch_retry_park(
                id,
                AgentDispatchStatus::Done,
                "late retry park",
            ),
            db.compare_and_set_dispatch_retry_park_run(
                &run,
                AgentDispatchStatus::Done,
                "late retry park",
            ),
            db.compare_and_set_dispatch_retry_run(
                id,
                AgentDispatchStatus::Done,
                "new-session",
                "artifact.md",
            ),
            db.compare_and_set_dispatch_retry_settle_run(
                &run,
                AgentDispatchStatus::Done,
                "late retry settle",
            ),
        ];

        for result in results {
            let error = result.expect_err("terminal rows cannot be reopened by retry writers");
            assert!(matches!(
                error.downcast_ref::<DispatchTransitionConflict>(),
                Some(DispatchTransitionConflict::Illegal {
                    id: conflict_id,
                    from: AgentDispatchStatus::Done,
                    ..
                }) if *conflict_id == id
            ));
        }
        let row = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(row.status, AgentDispatchStatus::Done);
        assert_eq!(row.session_id, None);
        assert!(db.dispatch_notes(id, None, 0).unwrap().is_empty());
    }

    #[test]
    fn retry_writers_require_their_operation_reservation_state() {
        let db = Db::open_memory().unwrap();
        let id = put_row(&db, "linear:THE-242-RETRY-STATE", "/wt/retry-state");
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        db.stamp_dispatch_run(id, "current-session", "artifact.md")
            .unwrap();
        let run = db.dispatch_run_ref(id).unwrap().unwrap();

        let results = [
            db.compare_and_set_dispatch_retry_run(
                id,
                AgentDispatchStatus::Running,
                "replacement-session",
                "replacement.md",
            ),
            db.compare_and_set_dispatch_retry_run(
                id,
                AgentDispatchStatus::WaitingHuman,
                "replacement-session",
                "replacement.md",
            ),
            db.compare_and_set_dispatch_retry_park_run(
                &run,
                AgentDispatchStatus::WaitingHuman,
                "late park",
            ),
            db.compare_and_set_dispatch_retry_settle_run(
                &run,
                AgentDispatchStatus::WaitingHuman,
                "late settle",
            ),
        ];

        for result in results {
            assert!(matches!(
                result
                    .expect_err("retry operations require a current operation reservation")
                    .downcast_ref::<DispatchTransitionConflict>(),
                Some(DispatchTransitionConflict::Illegal { id: conflict_id, .. })
                    if *conflict_id == id
            ));
        }
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Running
        );
        assert_eq!(db.dispatch_run_ref(id).unwrap().unwrap(), run);
        assert!(db.dispatch_notes(id, None, 0).unwrap().is_empty());
    }

    #[test]
    fn dispatch_illegal_transition_rejected() {
        let db = Db::open_memory().unwrap();
        let id = put_row(&db, "linear:THE-242", "/wt/done");
        db.update_dispatch_status(id, AgentDispatchStatus::Done)
            .unwrap();
        let err = db
            .set_dispatch_status_checked(
                id,
                AgentDispatchStatus::Done,
                AgentDispatchStatus::Running,
                None,
            )
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<DispatchTransitionConflict>(),
            Some(DispatchTransitionConflict::Illegal {
                from: AgentDispatchStatus::Done,
                to: AgentDispatchStatus::Running,
                ..
            })
        ));
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
    }

    #[test]
    fn checked_set_status_reports_stale_expected_status() {
        let db = Db::open_memory().unwrap();
        let id = put_row(&db, "linear:THE-242", "/wt/stale");
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let err = db
            .set_dispatch_status_checked(
                id,
                AgentDispatchStatus::Queued,
                AgentDispatchStatus::Failed,
                None,
            )
            .unwrap_err();
        assert!(err.to_string().contains("expected queued to running"));
        assert_eq!(
            err.downcast_ref::<DispatchTransitionConflict>(),
            Some(&DispatchTransitionConflict::Stale {
                id,
                expected: AgentDispatchStatus::Queued,
                actual: AgentDispatchStatus::Running,
            })
        );
        let missing = db
            .set_dispatch_status_checked(
                99_999,
                AgentDispatchStatus::Queued,
                AgentDispatchStatus::Failed,
                None,
            )
            .unwrap_err();
        assert!(missing.to_string().contains("no dispatch with id 99999"));
    }

    #[test]
    fn set_status_matrix_refuses_queued_target_and_early_done() {
        let db = Db::open_memory().unwrap();
        let queued = put_row(&db, "linear:THE-242-Q", "/wt/queued");
        let running = put_row(&db, "linear:THE-242-R", "/wt/running");
        db.update_dispatch_status(running, AgentDispatchStatus::Running)
            .unwrap();

        for (id, from, to) in [
            (
                queued,
                AgentDispatchStatus::Queued,
                AgentDispatchStatus::Done,
            ),
            (
                running,
                AgentDispatchStatus::Running,
                AgentDispatchStatus::Merged,
            ),
            (
                running,
                AgentDispatchStatus::Running,
                AgentDispatchStatus::Queued,
            ),
        ] {
            let result = db.set_dispatch_status_checked(id, from, to, None);
            assert!(matches!(
                result,
                Err(ref error)
                    if matches!(
                        error.downcast_ref::<DispatchTransitionConflict>(),
                        Some(DispatchTransitionConflict::Illegal { .. })
                    )
            ));
        }

        db.set_dispatch_status_checked(
            running,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::Done,
            None,
        )
        .unwrap();
    }

    #[test]
    fn set_status_matrix_missing_row_is_typed() {
        let db = Db::open_memory().unwrap();
        let result = db.set_dispatch_status_checked(
            99_999,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Running,
            None,
        );
        assert!(matches!(
            &result,
            Err(error)
                if error.downcast_ref::<MissingDispatch>()
                    == Some(&MissingDispatch { id: 99_999 })
        ));
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("no dispatch with id 99999")
        );
    }

    #[test]
    fn checked_set_status_allows_failed_reverification_and_unknown_reconciliation() {
        let db = Db::open_memory().unwrap();
        let failed = put_row(&db, "linear:THE-242-F", "/wt/failed");
        db.update_dispatch_status(failed, AgentDispatchStatus::Failed)
            .unwrap();
        db.set_dispatch_status_checked(
            failed,
            AgentDispatchStatus::Failed,
            AgentDispatchStatus::Done,
            Some("reverified artifact"),
        )
        .unwrap();
        assert_eq!(
            db.get_dispatch(failed).unwrap().unwrap().status,
            AgentDispatchStatus::Done
        );
        assert_eq!(db.dispatch_note_count(failed, None).unwrap(), 1);

        let unknown = put_row(&db, "linear:THE-242-U", "/wt/unknown");
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET status='legacy_state' WHERE id=?1",
                [unknown],
            )
            .unwrap();
        db.set_dispatch_status_checked(
            unknown,
            AgentDispatchStatus::Unknown,
            AgentDispatchStatus::Abandoned,
            None,
        )
        .unwrap();
        assert_eq!(
            db.get_dispatch(unknown).unwrap().unwrap().status,
            AgentDispatchStatus::Abandoned
        );
    }

    #[test]
    fn unknown_reconciliation_does_not_overwrite_new_terminal_lane_statuses() {
        for (index, status) in [
            AgentDispatchStatus::Landed,
            AgentDispatchStatus::Superseded,
            AgentDispatchStatus::Keep,
        ]
        .into_iter()
        .enumerate()
        {
            let db = Db::open_memory().unwrap();
            let id = put_row(&db, &format!("linear:TERMINAL-{index}"), "/wt/terminal");
            db.update_dispatch_status(id, status).unwrap();

            let checked = db.set_dispatch_status_checked(
                id,
                AgentDispatchStatus::Unknown,
                AgentDispatchStatus::Failed,
                None,
            );
            assert!(checked.is_err(), "checked update overwrote {status:?}");
            assert_eq!(db.get_dispatch(id).unwrap().unwrap().status, status);

            let changed = db
                .compare_and_set_dispatch_status(
                    id,
                    AgentDispatchStatus::Unknown,
                    AgentDispatchStatus::Failed,
                    None,
                )
                .unwrap();
            assert!(!changed, "CAS update overwrote {status:?}");
            assert_eq!(db.get_dispatch(id).unwrap().unwrap().status, status);
        }
    }

    #[test]
    fn forced_done_is_atomic_bounded_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("forced.db");
        let id;
        {
            let db = Db::open_at(&path).unwrap();
            id = put_row(&db, "linear:THE-270", "/wt/forced");
            db.update_dispatch_status(id, AgentDispatchStatus::Running)
                .unwrap();
            db.set_dispatch_status_forced(
                id,
                AgentDispatchStatus::Running,
                AgentDispatchStatus::Done,
                "reviewed exception",
            )
            .unwrap();
            let row = db.get_dispatch(id).unwrap().unwrap();
            assert_eq!(row.status, AgentDispatchStatus::Done);
            let override_record = db.dispatch_override(id).unwrap().unwrap();
            assert_eq!(override_record.kind, OVERRIDE_FORCE_DONE);
            assert_eq!(override_record.reason, "reviewed exception");
            assert!(override_record.at_ms > 0);
            assert_eq!(db.dispatch_note_count(id, None).unwrap(), 1);
            let note = db.newest_dispatch_notes(id, None, 1).unwrap();
            assert_eq!(note[0].text, "set-status done (forced): reviewed exception");
        }
        let reopened = Db::open_at(&path).unwrap();
        assert_eq!(
            reopened.dispatch_override(id).unwrap().unwrap().reason,
            "reviewed exception"
        );
        assert_eq!(reopened.dispatch_overrides().unwrap().len(), 1);
    }

    #[test]
    fn forced_done_refuses_bad_reason_wrong_target_and_stale_cas_without_writes() {
        let db = Db::open_memory().unwrap();
        let id = put_row(&db, "linear:THE-270-B", "/wt/forced-bad");
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        let oversized_reason = "x".repeat(FORCE_REASON_MAX_CHARS + 1);
        for reason in ["", "   ", oversized_reason.as_str()] {
            assert!(
                db.set_dispatch_status_forced(
                    id,
                    AgentDispatchStatus::Running,
                    AgentDispatchStatus::Done,
                    reason,
                )
                .is_err()
            );
            assert_eq!(
                db.get_dispatch(id).unwrap().unwrap().status,
                AgentDispatchStatus::Running
            );
            assert!(db.dispatch_override(id).unwrap().is_none());
            assert_eq!(db.dispatch_note_count(id, None).unwrap(), 0);
        }
        assert!(
            db.set_dispatch_status_forced(
                id,
                AgentDispatchStatus::Running,
                AgentDispatchStatus::Running,
                "wrong gate",
            )
            .is_err()
        );
        db.update_dispatch_status(id, AgentDispatchStatus::Abandoned)
            .unwrap();
        let stale = db.set_dispatch_status_forced(
            id,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::Done,
            "stale plan",
        );
        assert!(matches!(
            stale,
            Err(error) if matches!(
                error.downcast_ref::<DispatchTransitionConflict>(),
                Some(DispatchTransitionConflict::Stale { .. })
            )
        ));
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Abandoned
        );
        assert!(db.dispatch_override(id).unwrap().is_none());
        assert_eq!(db.dispatch_note_count(id, None).unwrap(), 0);
    }

    #[test]
    fn forced_done_rolls_back_status_and_override_when_note_insert_fails() {
        let db = Db::open_memory().unwrap();
        let id = put_row(&db, "linear:THE-270-ROLLBACK", "/wt/forced-rollback");
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_forced_note BEFORE INSERT ON agent_dispatch_notes
                 BEGIN SELECT RAISE(ABORT, 'forced note rejected'); END;",
            )
            .unwrap();
        assert!(
            db.set_dispatch_status_forced(
                id,
                AgentDispatchStatus::Running,
                AgentDispatchStatus::Done,
                "reason",
            )
            .is_err()
        );
        assert_eq!(
            db.get_dispatch(id).unwrap().unwrap().status,
            AgentDispatchStatus::Running
        );
        assert!(db.dispatch_override(id).unwrap().is_none());
        assert_eq!(db.dispatch_note_count(id, None).unwrap(), 0);
    }

    #[test]
    fn forced_set_status_missing_row_is_typed() {
        let db = Db::open_memory().unwrap();
        let result = db.set_dispatch_status_forced(
            99_999,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::Done,
            "reason",
        );

        assert!(matches!(
            &result,
            Err(error)
                if error.downcast_ref::<MissingDispatch>()
                    == Some(&MissingDispatch { id: 99_999 })
        ));
        assert!(
            result
                .as_ref()
                .err()
                .is_some_and(|error| { error.to_string().contains("no dispatch with id 99999") })
        );
    }

    #[test]
    fn admission_projection_scopes_terminals_and_omits_wide_text() {
        let db = Db::open_memory().unwrap();
        let terminal_elsewhere = put_row(&db, "linear:OTHER", "/wt/other");
        db.update_dispatch_status(terminal_elsewhere, AgentDispatchStatus::Done)
            .unwrap();
        let same_terminal = put_row(&db, "linear:THE-259", "/wt/target");
        db.update_dispatch_status(same_terminal, AgentDispatchStatus::Done)
            .unwrap();
        db.set_dispatch_report(same_terminal, "wide report")
            .unwrap();
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET note='wide note' WHERE id=?1",
                [same_terminal],
            )
            .unwrap();
        let rows = db.admission_rows("linear:THE-259", "/wt/target").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, same_terminal);
        assert_eq!(rows[0].status, AgentDispatchStatus::Done);
        assert_eq!(rows[0].note, None);
        assert_eq!(rows[0].report, None);
    }

    #[test]
    fn unrelated_terminal_with_malformed_projection_does_not_block_claim() {
        let db = Db::open_memory().unwrap();
        let unrelated = put_row(&db, "linear:OTHER-MALFORMED", "/wt/admission-malformed");
        db.update_dispatch_status(unrelated, AgentDispatchStatus::Done)
            .unwrap();
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET exit_code='not-an-integer' WHERE id=?1",
                [unrelated],
            )
            .unwrap();

        let result = db.claim_dispatch(
            crate::issue::NewDispatch::new(
                "linear:THE-259-MALFORMED",
                "/wt/admission-malformed",
                "claude",
            ),
            2,
            None,
        );
        assert!(
            result.as_ref().is_ok_and(|admission| admission.is_ok()),
            "unrelated terminal payload should not block admission: {result:?}"
        );
    }

    #[test]
    fn duplicate_issue_dispatch_refused() {
        let db = Db::open_memory().unwrap();
        let request =
            || crate::issue::NewDispatch::new("linear:THE-2940-DUP", "/wt/duplicate", "claude");
        let first = db.claim_dispatch(request(), 2, None).unwrap().unwrap();
        let duplicate = db.claim_dispatch(request(), 2, None).unwrap().unwrap_err();

        assert!(matches!(
            duplicate,
            crate::pipeline_claim::ClaimDecision::DuplicateOf { id, .. } if id == first
        ));
        assert_eq!(db.list_dispatches().unwrap().len(), 1);
    }

    #[test]
    fn stale_row_reclaimed_after_ttl() {
        let db = Db::open_memory().unwrap();
        let id = put_row(&db, "linear:THE-2940-STALE", "/wt/stale-terminal");
        db.update_dispatch_status(id, AgentDispatchStatus::Done)
            .unwrap();
        let now_ms = 2_000_000_000_000_i64;
        let cutoff_ms = now_ms - crate::db_vacuum::DISPATCH_TERMINAL_RETENTION_SECS * 1_000;
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET status_changed_at_ms=?1 WHERE id=?2",
                rusqlite::params![cutoff_ms, id],
            )
            .unwrap();

        assert_eq!(db.prune_terminal_dispatches(now_ms).unwrap(), 0);
        assert!(db.get_dispatch(id).unwrap().is_some());

        db.conn()
            .execute(
                "UPDATE agent_dispatches SET status_changed_at_ms=?1 WHERE id=?2",
                rusqlite::params![cutoff_ms - 1, id],
            )
            .unwrap();
        assert_eq!(db.prune_terminal_dispatches(now_ms).unwrap(), 1);
        assert!(db.get_dispatch(id).unwrap().is_none());
    }

    #[test]
    fn padded_active_status_occupies_capacity_after_v79_migration() {
        let db = Db::open_memory().unwrap();
        let active = put_row(&db, "linear:THE-259-A", "/wt/a");
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET stage='code', status=char(9)||'running'||char(10)
                 WHERE id=?1",
                [active],
            )
            .unwrap();
        crate::db_migrate::migrate_v79(db.conn()).unwrap();
        let decision = db
            .claim_dispatch(
                crate::issue::NewDispatch {
                    stage: Some("code"),
                    ..crate::issue::NewDispatch::new("linear:THE-259-B", "/wt/b", "claude")
                },
                1,
                None,
            )
            .unwrap()
            .unwrap_err();
        assert!(matches!(
            decision,
            crate::pipeline_claim::ClaimDecision::AtCapacity { .. }
        ));
    }

    #[test]
    fn admission_active_statuses_keep_parked_rows_for_redispatch_and_chunks() {
        assert!(
            ADMISSION_ACTIVE_STATUSES
                .iter()
                .all(|status| status.is_active())
        );
        assert!(ADMISSION_ACTIVE_STATUSES.iter().any(|status| matches!(
            status,
            AgentDispatchStatus::WaitingHuman | AgentDispatchStatus::PrOpen
        )));
        assert_eq!(
            ADMISSION_ACTIVE_STATUSES
                .iter()
                .copied()
                .filter(|status| status.holds_slot())
                .collect::<Vec<_>>(),
            crate::pipeline_claim::occupying_statuses()
        );
    }

    fn retry_budget_run(db: &Db, issue: &str) -> (i64, crate::issue::DispatchRunRef) {
        let id = put_row(db, issue, "/wt/retry-budget");
        assert_eq!(
            db.publish_dispatch_run(id, "retry-session-1", "artifact.md")
                .unwrap(),
            DispatchRunPublishOutcome::Published
        );
        (id, db.dispatch_run_ref(id).unwrap().unwrap())
    }

    #[test]
    fn retry_budget_counts_once_per_run_generation() {
        let db = Db::open_memory().unwrap();
        let (id, first) = retry_budget_run(&db, "linear:THE-976-count");
        assert_eq!(
            db.count_dispatch_retry_attempt_run(&first, "transport:x")
                .unwrap(),
            Some(1)
        );
        assert_eq!(
            db.count_dispatch_retry_attempt_run(&first, "transport:x")
                .unwrap(),
            None
        );
        assert_eq!(db.dispatch_retry_attempt(id).unwrap(), Some(1));

        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();
        assert!(
            db.compare_and_set_dispatch_retry_run(
                id,
                AgentDispatchStatus::Spawning,
                "retry-session-2",
                "artifact.md",
            )
            .unwrap()
        );
        let second = db.dispatch_run_ref(id).unwrap().unwrap();
        assert_eq!(
            db.count_dispatch_retry_attempt_run(&second, "transport:y")
                .unwrap(),
            Some(2)
        );
    }

    #[test]
    fn retry_budget_survives_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retry-budget.db");
        let (id, first) = {
            let db = Db::open_at(&path).unwrap();
            let (id, first) = retry_budget_run(&db, "linear:THE-976-reopen");
            assert_eq!(
                db.count_dispatch_retry_attempt_run(&first, "transport:x")
                    .unwrap(),
                Some(1)
            );
            db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
                .unwrap();
            assert!(
                db.compare_and_set_dispatch_retry_run(
                    id,
                    AgentDispatchStatus::Spawning,
                    "retry-session-2",
                    "artifact.md",
                )
                .unwrap()
            );
            (id, db.dispatch_run_ref(id).unwrap().unwrap())
        };
        let reopened = Db::open_at(&path).unwrap();
        assert_eq!(reopened.dispatch_retry_attempt(id).unwrap(), Some(1));
        assert_eq!(
            reopened
                .count_dispatch_retry_attempt_run(&first, "transport:y")
                .unwrap(),
            Some(2)
        );
    }

    #[test]
    fn retry_budget_survives_settlement_and_resets_on_a_fresh_launch() {
        let db = Db::open_memory().unwrap();
        let (id, run) = retry_budget_run(&db, "linear:THE-976-reset");
        assert_eq!(
            db.count_dispatch_retry_attempt_run(&run, "transport:x")
                .unwrap(),
            Some(1)
        );
        assert!(
            db.compare_and_set_dispatch_retry_settle_run(
                &run,
                AgentDispatchStatus::Running,
                "parked"
            )
            .unwrap()
        );
        assert_eq!(db.dispatch_retry_attempt(id).unwrap(), Some(1));
        assert_eq!(
            db.count_dispatch_retry_attempt_run(&run, "transport:duplicate-after-settle")
                .unwrap(),
            None,
            "settling preserves the count and this run's generation fence"
        );

        db.update_dispatch_status(id, AgentDispatchStatus::Queued)
            .unwrap();
        assert_eq!(
            db.publish_dispatch_run(id, "human-redrive", "artifact.md")
                .unwrap(),
            DispatchRunPublishOutcome::Published
        );
        let fresh = db.dispatch_run_ref(id).unwrap().unwrap();
        assert_eq!(db.dispatch_retry_attempt(id).unwrap(), Some(0));
        assert_eq!(
            db.count_dispatch_retry_attempt_run(&fresh, "transport:z")
                .unwrap(),
            Some(1)
        );
    }

    #[test]
    fn retry_budget_ignores_a_moved_run() {
        let db = Db::open_memory().unwrap();
        let (id, stale) = retry_budget_run(&db, "linear:THE-976-moved");
        db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
            .unwrap();
        assert!(
            db.compare_and_set_dispatch_retry_run(
                id,
                AgentDispatchStatus::Spawning,
                "replacement",
                "artifact.md",
            )
            .unwrap()
        );
        assert_eq!(
            db.count_dispatch_retry_attempt_run(&stale, "transport:x")
                .unwrap(),
            None
        );
        assert_eq!(db.dispatch_retry_attempt(id).unwrap(), Some(0));
    }

    #[test]
    fn note_quota_count_ceiling_refuses_the_next_note_and_inserts_nothing() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:THE-243-count", "/wt/note-count");
        for _ in 0..crate::pipeline_report::NOTE_MAX_PER_ROW {
            db.append_note_with_limits(id, "x", util::now_ms(), NO_RATE)
                .unwrap();
        }
        let result = db.append_dispatch_note_record(id, "x");
        assert!(matches!(
            result,
            Err(ref error)
                if error.downcast_ref::<DispatchNoteQuotaExceeded>().is_some_and(|quota| {
                    quota.dispatch_id == id
                        && quota.kind == NoteQuotaKind::Count
                        && quota.notes == crate::pipeline_report::NOTE_MAX_PER_ROW
                })
        ));
        assert_eq!(
            db.dispatch_note_count(id, None).unwrap(),
            crate::pipeline_report::NOTE_MAX_PER_ROW,
            "refusal must roll back without inserting a note"
        );
        let message = DispatchNoteQuotaExceeded {
            dispatch_id: id,
            kind: NoteQuotaKind::Count,
            notes: crate::pipeline_report::NOTE_MAX_PER_ROW,
            bytes: 2_000,
            retry_after_ms: 0,
        }
        .to_string();
        assert!(message.contains("thegn dispatch report"), "{message}");
    }

    #[test]
    fn note_quota_byte_ceiling_refuses_before_two_mebibytes() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:THE-243-bytes", "/wt/note-bytes");
        let note = "x".repeat(crate::pipeline_report::NOTE_MAX_CHARS);
        for _ in 0..512 {
            db.append_note_with_limits(id, &note, util::now_ms(), NO_RATE)
                .unwrap();
        }
        let bytes: i64 = db
            .conn()
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(CAST(text AS BLOB))), 0) \
                 FROM agent_dispatch_notes WHERE dispatch_id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        let expected = crate::pipeline_report::NOTE_MAX_BYTES_PER_ROW as i64;
        let result = db.append_dispatch_note_record(id, &note);
        assert!(
            matches!(result, Err(ref error)
            if error.downcast_ref::<DispatchNoteQuotaExceeded>().is_some_and(|quota| {
                quota.kind == NoteQuotaKind::Bytes
                    && quota.bytes == expected as u64
                    && quota.notes == 512
            })),
            "expected byte quota refusal at {bytes} stored bytes (ceiling {expected})"
        );
        assert_eq!(bytes, expected, "measured byte total before refusal");
        assert_eq!(db.dispatch_note_count(id, None).unwrap(), 512);
    }

    const NO_RATE: NoteLimits = NoteLimits {
        max_per_minute: usize::MAX,
    };

    fn rate_quota(error: &anyhow::Error) -> Option<DispatchNoteQuotaExceeded> {
        error
            .downcast_ref::<DispatchNoteQuotaExceeded>()
            .copied()
            .filter(|q| q.kind == NoteQuotaKind::Rate)
    }

    #[test]
    fn note_rate_trips_at_121_within_a_minute_not_at_120() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:THE-243-rate", "/wt/note-rate");
        let t0 = 1_000_000;
        for i in 0..crate::pipeline_report::NOTE_MAX_PER_MINUTE {
            db.append_note_with_limits(id, "x", t0 + i as i64, NoteLimits::DEFAULT)
                .unwrap();
        }
        let err = db
            .append_note_with_limits(id, "x", t0 + 1_000, NoteLimits::DEFAULT)
            .unwrap_err();
        let quota = rate_quota(&err).expect("rate refusal");
        assert_eq!(quota.notes, crate::pipeline_report::NOTE_MAX_PER_MINUTE);
        assert_eq!(
            db.dispatch_note_count(id, None).unwrap(),
            crate::pipeline_report::NOTE_MAX_PER_MINUTE
        );
        let msg = err.to_string();
        assert!(msg.contains("note rate limit reached"), "{msg}");
        assert!(msg.contains("retry in 59s"), "{msg}");
    }

    #[test]
    fn note_rate_old_note_frees_a_slot_and_retry_after_is_exact() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:THE-243-rate-step", "/wt/note-rate-step");
        let t0 = 5_000_000;
        let limits = NoteLimits { max_per_minute: 3 };
        for i in 0..3 {
            db.append_note_with_limits(id, "x", t0 + i * 10_000, limits)
                .unwrap();
        }
        let now = t0 + 30_000;
        let err = db
            .append_note_with_limits(id, "x", now, limits)
            .unwrap_err();
        let quota = rate_quota(&err).expect("rate refusal");
        assert_eq!(quota.retry_after_ms, 30_000);
        // Oldest note is exactly 60s old at t0+60_000: it no longer counts.
        db.append_note_with_limits(id, "x", t0 + 60_000, limits)
            .unwrap();
        // Window now holds t0+10k, t0+20k, t0+60k: full again until t0+70k.
        let err = db
            .append_note_with_limits(id, "x", t0 + 60_001, limits)
            .unwrap_err();
        assert_eq!(rate_quota(&err).unwrap().retry_after_ms, 9_999);
    }

    #[test]
    fn note_rate_does_not_override_count_or_bytes_precedence() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:THE-243-prec", "/wt/note-prec");
        let now = util::now_ms();
        let limits = NoteLimits { max_per_minute: 1 };
        db.append_note_with_limits(id, "x", now, limits).unwrap();
        db.conn()
            .execute(
                "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n + 1 FROM seq WHERE n < ?2) \
                 INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) \
                 SELECT ?1, ?3, 'n' FROM seq",
                rusqlite::params![id, crate::pipeline_report::NOTE_MAX_PER_ROW as i64, now],
            )
            .unwrap();
        let err = db
            .append_note_with_limits(id, "x", now, limits)
            .unwrap_err();
        let quota = err.downcast_ref::<DispatchNoteQuotaExceeded>().unwrap();
        assert_eq!(quota.kind, NoteQuotaKind::Count);
        assert_eq!(quota.retry_after_ms, 0);
    }

    #[test]
    fn note_rate_audit_lane_is_exempt() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:THE-243-audit-rate", "/wt/note-audit-rate");
        for _ in 0..=crate::pipeline_report::NOTE_MAX_PER_MINUTE {
            db.append_dispatch_note(id, "x").unwrap();
        }
        assert_eq!(
            db.dispatch_note_count(id, None).unwrap(),
            crate::pipeline_report::NOTE_MAX_PER_MINUTE + 1
        );
    }

    #[test]
    fn note_quota_audit_lane_is_never_refused() {
        let (db, _dir) = temp_db();
        let id = put_row(&db, "linear:THE-243-audit", "/wt/note-audit");
        for _ in 0..crate::pipeline_report::NOTE_MAX_PER_ROW {
            db.append_dispatch_note(id, "x").unwrap();
        }
        db.append_dispatch_note(id, "audit beyond worker quota")
            .unwrap();
        assert_eq!(
            db.dispatch_note_count(id, None).unwrap(),
            crate::pipeline_report::NOTE_MAX_PER_ROW + 1
        );

        let byte_id = put_row(&db, "linear:THE-243-audit-bytes", "/wt/note-audit-bytes");
        let note = "x".repeat(crate::pipeline_report::NOTE_MAX_CHARS);
        for _ in 0..512 {
            db.append_dispatch_note(byte_id, &note).unwrap();
        }
        db.append_dispatch_note(byte_id, "audit beyond byte quota")
            .unwrap();
        assert_eq!(db.dispatch_note_count(byte_id, None).unwrap(), 513);
    }

    #[test]
    fn note_quota_missing_row_still_errors() {
        let (db, _dir) = temp_db();
        let result = db.append_dispatch_note_record(99, "x");
        assert!(
            matches!(result, Err(ref error) if error.to_string().contains("roster row 99 does not exist"))
        );
        assert_eq!(db.dispatch_note_count(99, None).unwrap(), 0);
    }

    fn after_gate_put(db: &Db, stage: &str, path: &str, status: AgentDispatchStatus) -> i64 {
        let row = db
            .put_agent_dispatch(crate::issue::NewDispatch {
                stage: Some(stage),
                chunk_path: Some(path),
                ..crate::issue::NewDispatch::new("linear:THE-1094", "/wt/after-gate", "claude")
            })
            .unwrap();
        db.update_dispatch_status(row, status).unwrap();
        row
    }

    fn after_gate_claim(
        db: &Db,
        stage: &str,
        path: &str,
        after: &[&str],
    ) -> std::result::Result<i64, DispatchAdmissionDecision> {
        let mut prepared = admitted_chunk(path, Vec::new(), Vec::new());
        prepared.scope.after = after.iter().map(|name| (*name).to_string()).collect();
        db.claim_dispatch_admitted(
            crate::issue::NewDispatch {
                stage: Some(stage),
                chunk_path: Some(path),
                ..crate::issue::NewDispatch::new("linear:THE-1094", "/wt/after-gate", "claude")
            },
            10,
            None,
            Some(&prepared),
            None,
        )
        .unwrap()
    }

    #[test]
    fn after_gate_ignores_a_done_row_of_another_stage() {
        let db = Db::open_memory().unwrap();
        after_gate_put(
            &db,
            "review",
            "review/chunk-1.md",
            AgentDispatchStatus::Done,
        );
        let result = after_gate_claim(&db, "code", "code/chunk-3.md", &["chunk-1"]);
        let Err(DispatchAdmissionDecision::ScopeRefused(reason)) = result else {
            panic!("expected a stage-scoped after refusal, got {result:?}");
        };
        assert!(
            reason.contains("after chunk-1 is not done (no code dispatch row for it)"),
            "{reason}"
        );
    }

    #[test]
    fn after_gate_newest_attempt_governs_over_a_stale_done() {
        let db = Db::open_memory().unwrap();
        after_gate_put(&db, "code", "code/a/chunk-1.md", AgentDispatchStatus::Done);
        let newer = after_gate_put(
            &db,
            "code",
            "code/a/chunk-1.md",
            AgentDispatchStatus::Failed,
        );
        let result = after_gate_claim(&db, "code", "code/chunk-3.md", &["chunk-1"]);
        let Err(DispatchAdmissionDecision::ScopeRefused(reason)) = result else {
            panic!("expected a newest-attempt refusal, got {result:?}");
        };
        assert!(
            reason.contains(&format!("after chunk-1 is not done (row {newer}: failed)")),
            "{reason}"
        );
    }

    #[test]
    fn after_gate_stays_satisfied_when_the_prerequisite_is_merged() {
        let db = Db::open_memory().unwrap();
        after_gate_put(&db, "code", "code/chunk-1.md", AgentDispatchStatus::Merged);
        let result = after_gate_claim(&db, "code", "code/chunk-3.md", &["chunk-1"]);
        assert!(
            result.is_ok(),
            "merged prerequisite should satisfy after: {result:?}"
        );
    }

    #[test]
    fn after_gate_sees_a_done_prerequisite_filed_under_an_issue_alias() {
        // Issue ids are one issue case-insensitively and without a provider
        // prefix; the done prerequisite must satisfy `after:` even when the
        // claimant spells the issue differently from the stored row.
        let db = Db::open_memory().unwrap();
        after_gate_put(&db, "code", "code/chunk-1.md", AgentDispatchStatus::Done);
        let mut prepared = admitted_chunk("code/chunk-3.md", Vec::new(), Vec::new());
        prepared.scope.after = vec!["chunk-1".to_string()];
        let result = db
            .claim_dispatch_admitted(
                crate::issue::NewDispatch {
                    stage: Some("code"),
                    chunk_path: Some("code/chunk-3.md"),
                    ..crate::issue::NewDispatch::new("the-1094", "/wt/after-gate", "claude")
                },
                10,
                None,
                Some(&prepared),
                None,
            )
            .unwrap();
        assert!(
            result.is_ok(),
            "an aliased done prerequisite should satisfy after: {result:?}"
        );
    }

    #[test]
    fn after_gate_does_not_use_ambiguous_legacy_provider_evidence() {
        let db = Db::open_memory().unwrap();
        for issue in ["linear:THE-1094", "jira:THE-1094"] {
            let id = put_row(&db, issue, "/wt/after-gate");
            db.update_dispatch_status(id, AgentDispatchStatus::Done)
                .unwrap();
        }
        let legacy = db
            .put_agent_dispatch(crate::issue::NewDispatch {
                stage: Some("code"),
                chunk_path: Some("code/chunk-1.md"),
                ..crate::issue::NewDispatch::new("THE-1094", "/wt/after-gate", "claude")
            })
            .unwrap();
        db.update_dispatch_status(legacy, AgentDispatchStatus::Done)
            .unwrap();

        let result = after_gate_claim(&db, "code", "code/chunk-3.md", &["chunk-1"]);
        let Err(DispatchAdmissionDecision::ScopeRefused(reason)) = result else {
            panic!("expected provider-ambiguous prerequisite refusal, got {result:?}");
        };
        assert!(
            reason.contains("after chunk-1 is not done (no code dispatch row for it)"),
            "{reason}"
        );
    }

    #[test]
    fn admission_rows_include_terminal_rows_of_issue_aliases_only() {
        let db = Db::open_memory().unwrap();
        let mine = put_row(&db, "linear:THE-77", "/wt/alias");
        db.update_dispatch_status(mine, AgentDispatchStatus::Done)
            .unwrap();
        let other = put_row(&db, "linear:THE-78", "/wt/alias");
        db.update_dispatch_status(other, AgentDispatchStatus::Done)
            .unwrap();
        let ids: Vec<i64> = db
            .admission_rows("THE-77", "/wt/alias")
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(ids, vec![mine]);
    }

    #[test]
    fn after_gate_refuses_an_ambiguous_stem_naming_every_row() {
        let db = Db::open_memory().unwrap();
        let first = after_gate_put(&db, "code", "code/a/chunk-1.md", AgentDispatchStatus::Done);
        let second = after_gate_put(&db, "code", "code/b/chunk-1.md", AgentDispatchStatus::Done);
        let result = after_gate_claim(&db, "code", "code/chunk-3.md", &["chunk-1"]);
        let Err(DispatchAdmissionDecision::ScopeRefused(reason)) = result else {
            panic!("expected an ambiguous-stem refusal, got {result:?}");
        };
        assert!(
            reason.contains(&format!("{first} (code/a/chunk-1.md)")),
            "{reason}"
        );
        assert!(
            reason.contains(&format!("{second} (code/b/chunk-1.md)")),
            "{reason}"
        );
        assert!(
            reason.contains("share that chunk name in stage code"),
            "{reason}"
        );
    }

    #[test]
    fn after_gate_same_stage_done_prerequisite_admits() {
        let db = Db::open_memory().unwrap();
        after_gate_put(&db, "code", "code/chunk-1.md", AgentDispatchStatus::Done);
        let result = after_gate_claim(&db, "code", "code/chunk-3.md", &["chunk-1"]);
        assert!(
            result.is_ok(),
            "same-stage done prerequisite should admit: {result:?}"
        );
    }

    fn lead_claim(db: &Db, issue: &str, worktree: &str, proof: LeadProof<'_>) -> Result<i64> {
        db.claim_dispatch_admitted_led(
            crate::issue::NewDispatch::new(issue, worktree, "coder"),
            20,
            None,
            None,
            None,
            proof,
        )?
        .map_err(|decision| anyhow::anyhow!("unexpected admission refusal: {decision:?}"))
    }

    fn lead_note_count(db: &Db, id: i64) -> i64 {
        db.conn()
            .query_row(
                "SELECT COUNT(*) FROM agent_dispatch_notes WHERE dispatch_id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn lead_status(db: &Db, id: i64) -> AgentDispatchStatus {
        db.get_dispatch(id).unwrap().unwrap().status
    }

    #[test]
    fn lead_lease_claim_binds_the_row_to_the_presented_lease() {
        let db = Db::open_memory().unwrap();
        db.acquire_pipeline_lease("repo:linear:X-1", "owner-a", 300)
            .unwrap()
            .unwrap();
        let id = lead_claim(
            &db,
            "linear:X-1",
            "/wt/a",
            LeadProof::Lease {
                name: "repo:linear:X-1",
                owner: "owner-a",
            },
        )
        .unwrap();
        let bound: Option<String> = db
            .conn()
            .query_row(
                "SELECT lead_lease FROM agent_dispatches WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(bound.as_deref(), Some("repo:linear:X-1"));
    }

    #[test]
    fn fenced_claim_persists_the_original_lead_proof_for_the_terminal_lane() {
        let db = Db::open_memory().unwrap();
        let lease = "repo:linear:CLAIM-PROOF";
        let generation = db
            .acquire_pipeline_lease_fenced(lease, "lead-a", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        let id = lead_claim(
            &db,
            "linear:CLAIM-PROOF",
            "/wt/claim-proof",
            LeadProof::Fenced {
                name: lease,
                owner: "lead-a",
                generation,
            },
        )
        .unwrap();
        assert_eq!(
            db.dispatch_lead_proof(id).unwrap(),
            Some((lease.into(), "lead-a".into(), generation))
        );
    }

    #[test]
    fn lead_lease_claim_refuses_a_lease_the_owner_does_not_hold() {
        let db = Db::open_memory().unwrap();
        db.acquire_pipeline_lease("held", "owner-b", 300)
            .unwrap()
            .unwrap();
        for (name, owner) in [("absent", "owner-a"), ("held", "owner-a")] {
            let before: i64 = db
                .conn()
                .query_row("SELECT COUNT(*) FROM agent_dispatches", [], |row| {
                    row.get(0)
                })
                .unwrap();
            let result = lead_claim(&db, "linear:X-1", "/wt/a", LeadProof::Lease { name, owner });
            assert!(
                matches!(result, Err(ref error) if error.downcast_ref::<LeadLeaseConflict>().is_some_and(|conflict| matches!(conflict, LeadLeaseConflict::NotHeld { .. })))
            );
            let after: i64 = db
                .conn()
                .query_row("SELECT COUNT(*) FROM agent_dispatches", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(after, before);
        }
        db.acquire_pipeline_lease("expired", "owner-a", 300)
            .unwrap()
            .unwrap();
        db.conn()
            .execute(
                "UPDATE pipeline_leases SET expires_at_ms=1 WHERE name='expired'",
                [],
            )
            .unwrap();
        let before: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM agent_dispatches", [], |row| {
                row.get(0)
            })
            .unwrap();
        let result = lead_claim(
            &db,
            "linear:X-1",
            "/wt/a",
            LeadProof::Lease {
                name: "expired",
                owner: "owner-a",
            },
        );
        assert!(
            matches!(result, Err(ref error) if error.downcast_ref::<LeadLeaseConflict>().is_some())
        );
        let after: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM agent_dispatches", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn lead_lease_unbound_claim_refused_while_issue_has_a_bound_active_row() {
        let db = Db::open_memory().unwrap();
        db.acquire_pipeline_lease("repo:linear:X-1", "owner-a", 300)
            .unwrap()
            .unwrap();
        lead_claim(
            &db,
            "linear:X-1",
            "/wt/a",
            LeadProof::Lease {
                name: "repo:linear:X-1",
                owner: "owner-a",
            },
        )
        .unwrap();
        let same = lead_claim(&db, "linear:X-1", "/wt/b", LeadProof::Unbound);
        assert!(
            matches!(same, Err(ref error) if matches!(error.downcast_ref::<LeadLeaseConflict>(), Some(LeadLeaseConflict::Required { .. })))
        );
        db.acquire_pipeline_lease("other", "owner-b", 300)
            .unwrap()
            .unwrap();
        let other = lead_claim(
            &db,
            "linear:X-1",
            "/wt/b",
            LeadProof::Lease {
                name: "other",
                owner: "owner-b",
            },
        );
        assert!(
            matches!(other, Err(ref error) if matches!(error.downcast_ref::<LeadLeaseConflict>(), Some(LeadLeaseConflict::Mismatch { .. })))
        );
        assert!(lead_claim(&db, "linear:X-2", "/wt/c", LeadProof::Unbound).is_ok());
    }

    #[test]
    fn lead_lease_unbound_claim_refused_for_an_alias_of_a_bound_issue() {
        let db = Db::open_memory().unwrap();
        db.acquire_pipeline_lease("repo:linear:X-1", "owner-a", 300)
            .unwrap()
            .unwrap();
        lead_claim(
            &db,
            "linear:X-1",
            "/wt/a",
            LeadProof::Lease {
                name: "repo:linear:X-1",
                owner: "owner-a",
            },
        )
        .unwrap();
        let alias = lead_claim(&db, "X-1", "/wt/b", LeadProof::Unbound);
        assert!(matches!(
            alias,
            Err(ref error)
                if matches!(error.downcast_ref::<LeadLeaseConflict>(),
                    Some(LeadLeaseConflict::Required { .. }))
        ));
        assert!(lead_claim(&db, "jira:X-1", "/wt/c", LeadProof::Unbound).is_ok());
    }

    #[test]
    fn issue_alias_chunk_sibling_overlap_is_refused() {
        let db = Db::open_memory().unwrap();
        let worktree = "/wt/alias-scope";
        let mut first = crate::issue::NewDispatch::new("linear:X-1", worktree, "claude");
        first.chunk_path = Some("a.md");
        let sibling = db
            .claim_dispatch_admitted(
                first,
                10,
                None,
                Some(&admitted_chunk("a.md", vec!["a.rs".into()], vec![])),
                None,
            )
            .unwrap()
            .unwrap();
        let mut next = crate::issue::NewDispatch::new("X-1", worktree, "claude");
        next.chunk_path = Some("b.md");
        let overlap = crate::pipeline_chunk::PreparedSiblingScope {
            row: sibling,
            path: "a.md".into(),
            scope: Some(Ok(crate::pipeline_chunk::ChunkScope {
                files: vec!["a.rs".into()],
                ..Default::default()
            })),
        };
        let result = db
            .claim_dispatch_admitted(
                next,
                10,
                None,
                Some(&admitted_chunk("b.md", vec!["a.rs".into()], vec![overlap])),
                None,
            )
            .unwrap();
        assert!(matches!(
            result,
            Err(DispatchAdmissionDecision::ScopeRefused(_))
        ));
        assert_eq!(db.list_dispatches().unwrap().len(), 1);
    }

    #[test]
    fn lead_lease_set_status_refuses_other_owner_unbound_and_mismatched_lease() {
        let db = Db::open_memory().unwrap();
        db.acquire_pipeline_lease("lease-a", "owner-a", 300)
            .unwrap()
            .unwrap();
        db.acquire_pipeline_lease("lease-b", "owner-b", 300)
            .unwrap()
            .unwrap();
        let id = lead_claim(
            &db,
            "linear:X-1",
            "/wt/a",
            LeadProof::Lease {
                name: "lease-a",
                owner: "owner-a",
            },
        )
        .unwrap();
        let before_notes = lead_note_count(&db, id);
        for proof in [
            LeadProof::Unbound,
            LeadProof::Lease {
                name: "lease-b",
                owner: "owner-b",
            },
            LeadProof::Lease {
                name: "lease-a",
                owner: "owner-b",
            },
        ] {
            let result = db.set_dispatch_status_led(
                id,
                AgentDispatchStatus::Queued,
                AgentDispatchStatus::Running,
                None,
                proof,
            );
            assert!(
                matches!(result, Err(ref error) if error.downcast_ref::<LeadLeaseConflict>().is_some())
            );
            assert_eq!(lead_status(&db, id), AgentDispatchStatus::Queued);
            assert_eq!(lead_note_count(&db, id), before_notes);
        }
    }

    #[test]
    fn lead_lease_takeover_after_expiry_moves_authority() {
        let db = Db::open_memory().unwrap();
        db.acquire_pipeline_lease("lease", "owner-a", 300)
            .unwrap()
            .unwrap();
        let id = lead_claim(
            &db,
            "linear:X-1",
            "/wt/a",
            LeadProof::Lease {
                name: "lease",
                owner: "owner-a",
            },
        )
        .unwrap();
        db.conn()
            .execute(
                "UPDATE pipeline_leases SET expires_at_ms=1 WHERE name='lease'",
                [],
            )
            .unwrap();
        db.acquire_pipeline_lease("lease", "owner-b", 300)
            .unwrap()
            .unwrap();
        assert!(
            lead_claim(
                &db,
                "linear:X-1",
                "/wt/b",
                LeadProof::Lease {
                    name: "lease",
                    owner: "owner-b"
                }
            )
            .is_ok()
        );
        db.set_dispatch_status_led(
            id,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Running,
            None,
            LeadProof::Lease {
                name: "lease",
                owner: "owner-b",
            },
        )
        .unwrap();
        let old = db.set_dispatch_status_led(
            id,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::WaitingHuman,
            None,
            LeadProof::Lease {
                name: "lease",
                owner: "owner-a",
            },
        );
        assert!(
            matches!(old, Err(ref error) if matches!(error.downcast_ref::<LeadLeaseConflict>(), Some(LeadLeaseConflict::NotHeld { holder: Some(owner), .. }) if owner == "owner-b"))
        );
    }

    #[test]
    fn lead_lease_forced_done_requires_the_lease_on_a_bound_row() {
        let db = Db::open_memory().unwrap();
        db.acquire_pipeline_lease("lease", "owner-a", 300)
            .unwrap()
            .unwrap();
        let id = lead_claim(
            &db,
            "linear:X-1",
            "/wt/a",
            LeadProof::Lease {
                name: "lease",
                owner: "owner-a",
            },
        )
        .unwrap();
        db.set_dispatch_status_led(
            id,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Running,
            None,
            LeadProof::Lease {
                name: "lease",
                owner: "owner-a",
            },
        )
        .unwrap();
        let refused = db.set_dispatch_status_forced_led(
            id,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::Done,
            "override",
            LeadProof::Unbound,
        );
        assert!(
            matches!(refused, Err(ref error) if error.downcast_ref::<LeadLeaseConflict>().is_some())
        );
        db.set_dispatch_status_forced_led(
            id,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::Done,
            "override",
            LeadProof::Lease {
                name: "lease",
                owner: "owner-a",
            },
        )
        .unwrap();
        assert_eq!(
            db.dispatch_override(id).unwrap().unwrap().reason,
            "override"
        );
    }

    #[test]
    fn lead_lease_admin_bypass_records_the_reason() {
        let db = Db::open_memory().unwrap();
        db.acquire_pipeline_lease("lease", "owner-a", 300)
            .unwrap()
            .unwrap();
        let id = lead_claim(
            &db,
            "linear:X-1",
            "/wt/a",
            LeadProof::Lease {
                name: "lease",
                owner: "owner-a",
            },
        )
        .unwrap();
        let admin_claim = lead_claim(
            &db,
            "linear:X-1",
            "/wt/b",
            LeadProof::Admin {
                why: "operator correction",
            },
        )
        .unwrap();
        assert!(
            db.dispatch_notes(admin_claim, None, 10)
                .unwrap()
                .iter()
                .any(|note| note.text.contains("operator correction"))
        );
        db.set_dispatch_status_led(
            id,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Running,
            None,
            LeadProof::Admin {
                why: "operator moved row",
            },
        )
        .unwrap();
        assert!(
            db.dispatch_notes(id, None, 10)
                .unwrap()
                .iter()
                .any(|note| note.text.contains("operator moved row"))
        );
        let empty = db.set_dispatch_status_led(
            id,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::WaitingHuman,
            None,
            LeadProof::Admin { why: "  " },
        );
        assert!(empty.is_err());
    }

    #[test]
    fn lead_lease_unbound_rows_keep_legacy_behaviour() {
        let db = Db::open_memory().unwrap();
        let id = lead_claim(&db, "linear:X-1", "/wt/a", LeadProof::Unbound).unwrap();
        db.set_dispatch_status_led(
            id,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Running,
            None,
            LeadProof::Unbound,
        )
        .unwrap();
        assert_eq!(lead_status(&db, id), AgentDispatchStatus::Running);
    }

    #[test]
    fn lead_lease_conflicts_name_the_lease_and_recovery_options() {
        let conflicts = [
            (
                LeadLeaseConflict::NotHeld {
                    lease: "lease-not-held".into(),
                    holder: None,
                },
                "lease-not-held",
            ),
            (
                LeadLeaseConflict::Required {
                    lease: "lease-required".into(),
                },
                "lease-required",
            ),
            (
                LeadLeaseConflict::Mismatch {
                    bound: "lease-bound".into(),
                    presented: "lease-presented".into(),
                },
                "lease-bound",
            ),
        ];

        for (conflict, lease) in conflicts {
            let message = conflict.to_string();
            assert!(message.contains(lease), "{message}");
            assert!(message.contains("--admin --why"), "{message}");
        }
    }

    #[test]
    fn lead_lease_check_reports_missing_required_and_allows_unbound_rows() {
        let db = Db::open_memory().unwrap();
        let missing = db.check_dispatch_lead(999, LeadProof::Unbound);
        assert!(matches!(
            missing,
            Err(error) if error.downcast_ref::<MissingDispatch>().is_some()
        ));

        let unbound = lead_claim(&db, "linear:UNBOUND", "/wt/unbound", LeadProof::Unbound).unwrap();
        db.check_dispatch_lead(unbound, LeadProof::Unbound).unwrap();

        db.acquire_pipeline_lease("repo:linear:BOUND", "lead-a", 300)
            .unwrap()
            .unwrap();
        let bound = lead_claim(
            &db,
            "linear:BOUND",
            "/wt/bound",
            LeadProof::Lease {
                name: "repo:linear:BOUND",
                owner: "lead-a",
            },
        )
        .unwrap();
        let required = db.check_dispatch_lead(bound, LeadProof::Unbound);
        assert!(matches!(
            required,
            Err(error) if matches!(
                error.downcast_ref::<LeadLeaseConflict>(),
                Some(LeadLeaseConflict::Required { lease }) if lease == "repo:linear:BOUND"
            )
        ));
        let not_held = db.check_dispatch_lead(
            bound,
            LeadProof::Lease {
                name: "repo:linear:BOUND",
                owner: "lead-b",
            },
        );
        assert!(matches!(
            not_held,
            Err(error) if matches!(
                error.downcast_ref::<LeadLeaseConflict>(),
                Some(LeadLeaseConflict::NotHeld { lease, .. }) if lease == "repo:linear:BOUND"
            )
        ));
    }

    #[test]
    fn lead_lease_put_refuses_an_unbound_put_for_a_bound_issue() {
        let db = Db::open_memory().unwrap();
        let lease = "repo:linear:PUT";
        db.acquire_pipeline_lease(lease, "lead-a", 300)
            .unwrap()
            .unwrap();
        lead_claim(
            &db,
            "linear:PUT",
            "/wt/a",
            LeadProof::Lease {
                name: lease,
                owner: "lead-a",
            },
        )
        .unwrap();
        let before: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM agent_dispatches", [], |row| {
                row.get(0)
            })
            .unwrap();
        let result = db.put_dispatch_with_parent_check_led(
            crate::issue::NewDispatch::new("linear:PUT", "/wt/b", "coder"),
            LeadProof::Unbound,
        );
        assert!(
            matches!(result, Err(ref error) if matches!(error.downcast_ref::<LeadLeaseConflict>(), Some(LeadLeaseConflict::Required { .. })))
        );
        let after: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM agent_dispatches", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn lead_lease_put_with_the_lease_binds_the_row() {
        let db = Db::open_memory().unwrap();
        let lease = "repo:linear:PUT";
        db.acquire_pipeline_lease(lease, "lead-a", 300)
            .unwrap()
            .unwrap();
        lead_claim(
            &db,
            "linear:PUT",
            "/wt/a",
            LeadProof::Lease {
                name: lease,
                owner: "lead-a",
            },
        )
        .unwrap();
        let id = db
            .put_dispatch_with_parent_check_led(
                crate::issue::NewDispatch::new("linear:PUT", "/wt/b", "coder"),
                LeadProof::Lease {
                    name: lease,
                    owner: "lead-a",
                },
            )
            .unwrap();
        let bound: Option<String> = db
            .conn()
            .query_row(
                "SELECT lead_lease FROM agent_dispatches WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(bound.as_deref(), Some(lease));
    }

    #[test]
    fn lead_lease_put_admin_records_the_reason() {
        let db = Db::open_memory().unwrap();
        let lease = "repo:linear:PUT";
        db.acquire_pipeline_lease(lease, "lead-a", 300)
            .unwrap()
            .unwrap();
        lead_claim(
            &db,
            "linear:PUT",
            "/wt/a",
            LeadProof::Lease {
                name: lease,
                owner: "lead-a",
            },
        )
        .unwrap();
        let id = db
            .put_dispatch_with_parent_check_led(
                crate::issue::NewDispatch::new("linear:PUT", "/wt/b", "coder"),
                LeadProof::Admin { why: "manual fix" },
            )
            .unwrap();
        assert!(
            db.dispatch_notes(id, None, 10)
                .unwrap()
                .iter()
                .any(|note| note.text.contains("bypassed by admin: manual fix"))
        );
    }

    #[test]
    fn lead_lease_resume_refuses_another_owner() {
        let db = Db::open_memory().unwrap();
        let lease = "repo:linear:RESUME";
        db.acquire_pipeline_lease(lease, "lead-a", 300)
            .unwrap()
            .unwrap();
        let source = lead_claim(
            &db,
            "linear:RESUME",
            "/wt/a",
            LeadProof::Lease {
                name: lease,
                owner: "lead-a",
            },
        )
        .unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::Failed)
            .unwrap();
        let result = db.claim_resume_dispatch_led(
            source,
            AgentDispatchStatus::Failed,
            crate::issue::NewDispatch {
                stage: Some("code"),
                parent_id: Some(source),
                ..crate::issue::NewDispatch::new("linear:RESUME", "/wt/a", "coder")
            },
            3,
            LeadProof::Lease {
                name: lease,
                owner: "lead-b",
            },
        );
        assert!(
            matches!(result, Err(ref error) if matches!(error.downcast_ref::<LeadLeaseConflict>(), Some(LeadLeaseConflict::NotHeld { .. })))
        );
        assert_eq!(lead_status(&db, source), AgentDispatchStatus::Failed);
        assert_eq!(db.list_dispatches().unwrap().len(), 1);
    }

    #[test]
    fn lead_lease_resume_binds_the_finisher() {
        let db = Db::open_memory().unwrap();
        let lease = "repo:linear:RESUME";
        db.acquire_pipeline_lease(lease, "lead-a", 300)
            .unwrap()
            .unwrap();
        let source = lead_claim(
            &db,
            "linear:RESUME",
            "/wt/a",
            LeadProof::Lease {
                name: lease,
                owner: "lead-a",
            },
        )
        .unwrap();
        db.update_dispatch_status(source, AgentDispatchStatus::Failed)
            .unwrap();
        let finisher = db
            .claim_resume_dispatch_led(
                source,
                AgentDispatchStatus::Failed,
                crate::issue::NewDispatch {
                    stage: Some("code"),
                    parent_id: Some(source),
                    ..crate::issue::NewDispatch::new("linear:RESUME", "/wt/a", "coder")
                },
                3,
                LeadProof::Lease {
                    name: lease,
                    owner: "lead-a",
                },
            )
            .unwrap()
            .unwrap();
        let bound: Option<String> = db
            .conn()
            .query_row(
                "SELECT lead_lease FROM agent_dispatches WHERE id=?1",
                [finisher],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(bound.as_deref(), Some(lease));
    }

    #[test]
    fn lead_lease_unbound_put_and_resume_keep_legacy_behaviour() {
        let db = Db::open_memory().unwrap();
        let put = db
            .put_dispatch_with_parent_check_led(
                crate::issue::NewDispatch::new("linear:FREE", "/wt/a", "coder"),
                LeadProof::Unbound,
            )
            .unwrap();
        db.update_dispatch_status(put, AgentDispatchStatus::Failed)
            .unwrap();
        let finisher = db
            .claim_resume_dispatch_led(
                put,
                AgentDispatchStatus::Failed,
                crate::issue::NewDispatch {
                    stage: Some("code"),
                    parent_id: Some(put),
                    ..crate::issue::NewDispatch::new("linear:FREE", "/wt/a", "coder")
                },
                3,
                LeadProof::Unbound,
            )
            .unwrap()
            .unwrap();
        assert_eq!(lead_status(&db, finisher), AgentDispatchStatus::Queued);
    }

    #[test]
    fn lead_lease_race_two_leads_exactly_one_decision_chain() {
        use std::sync::{Arc, Barrier, Mutex};
        let (db, dir) = temp_db();
        let path = dir.path().join("thegn.db");
        let other = Db::open_at(&path).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let code = Arc::new(Mutex::new(None));
        let review = Arc::new(Mutex::new(None));
        let put = Arc::new(Mutex::new(None));

        let run_lead = |db: Db,
                        owner: &'static str,
                        barrier: Arc<Barrier>,
                        code: Arc<Mutex<Option<i64>>>,
                        review: Arc<Mutex<Option<i64>>>,
                        put: Arc<Mutex<Option<i64>>>| {
            std::thread::spawn(move || {
                let lease = "repo:linear:RACE";
                barrier.wait();
                let generation = match db.acquire_pipeline_lease_fenced(lease, owner, 300) {
                    Ok(Ok(generation)) => Some(generation),
                    Ok(Err(_)) => None,
                    Err(error) => panic!("pipeline lease acquisition failed: {error}"),
                };
                let acquired = generation.is_some();
                let proof = LeadProof::Fenced {
                    name: lease,
                    owner,
                    generation: generation.unwrap_or(1),
                };
                let code_result = db.claim_dispatch_admitted_led(
                    crate::issue::NewDispatch {
                        stage: Some("code"),
                        ..crate::issue::NewDispatch::new("linear:RACE", "/wt/race", "coder")
                    },
                    8,
                    None,
                    None,
                    None,
                    proof,
                );
                let (code_ok, code_conflict) = match code_result {
                    Ok(Ok(id)) => {
                        *code
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id);
                        (true, false)
                    }
                    Err(ref error) if error.downcast_ref::<LeadLeaseConflict>().is_some() => {
                        (false, true)
                    }
                    _ => (false, false),
                };
                barrier.wait();
                let code_id = code
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .expect("winning code claim published");
                let status_result = db.set_dispatch_status_led(
                    code_id,
                    AgentDispatchStatus::Queued,
                    AgentDispatchStatus::Running,
                    None,
                    proof,
                );
                let status_ok = status_result.is_ok();
                let status_conflict = matches!(status_result, Err(ref error) if error.downcast_ref::<LeadLeaseConflict>().is_some());
                barrier.wait();
                let review_result = db.claim_dispatch_admitted_led(
                    crate::issue::NewDispatch {
                        stage: Some("review"),
                        parent_id: Some(code_id),
                        ..crate::issue::NewDispatch::new("linear:RACE", "/wt/race", "reviewer")
                    },
                    8,
                    None,
                    None,
                    None,
                    proof,
                );
                let (review_ok, review_conflict) = match review_result {
                    Ok(Ok(id)) => {
                        *review
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id);
                        (true, false)
                    }
                    Err(ref error) if error.downcast_ref::<LeadLeaseConflict>().is_some() => {
                        (false, true)
                    }
                    _ => (false, false),
                };
                barrier.wait();
                let review_id = review
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .expect("winning review claim published");
                let put_result = db.put_dispatch_with_parent_check_led(
                    crate::issue::NewDispatch {
                        stage: Some("put"),
                        parent_id: Some(review_id),
                        ..crate::issue::NewDispatch::new("linear:RACE", "/wt/race", "lead")
                    },
                    proof,
                );
                let (put_ok, put_conflict) = match put_result {
                    Ok(id) => {
                        *put.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(id);
                        (true, false)
                    }
                    Err(ref error) if error.downcast_ref::<LeadLeaseConflict>().is_some() => {
                        (false, true)
                    }
                    _ => (false, false),
                };
                barrier.wait();
                let put_id = put
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .expect("winning put published");
                if acquired {
                    db.update_dispatch_status(put_id, AgentDispatchStatus::Failed)
                        .unwrap();
                }
                barrier.wait();
                let resume_result = db.claim_resume_dispatch_led(
                    put_id,
                    AgentDispatchStatus::Failed,
                    crate::issue::NewDispatch {
                        stage: Some("finish"),
                        parent_id: Some(put_id),
                        ..crate::issue::NewDispatch::new("linear:RACE", "/wt/race", "lead")
                    },
                    8,
                    proof,
                );
                let resume_ok = matches!(resume_result, Ok(Ok(_)));
                let resume_conflict = matches!(resume_result, Err(ref error) if error.downcast_ref::<LeadLeaseConflict>().is_some());
                barrier.wait();
                let candidate = crate::store::MergeCandidate {
                    branch_ref: "refs/heads/feature".into(),
                    candidate_oid: "a".repeat(40),
                };
                let identity = crate::store::MergeEnqueueIdentity {
                    common_dir: "/repo/.git".into(),
                    admin_dir: "/repo/.git/worktrees/race".into(),
                    common_dir_identity: "repo-id".into(),
                    admin_dir_identity: "race-id".into(),
                    worktree_root_identity: "root-id".into(),
                };
                let queue_result = db.enqueue_merge_candidate_with_identity_and_lead(
                    "/wt/race",
                    "feature",
                    "main",
                    &candidate,
                    &identity,
                    "linear:RACE",
                    proof,
                );
                let queue_ok = queue_result.is_ok();
                let queue_conflict = matches!(queue_result, Err(ref error) if error.downcast_ref::<LeadLeaseConflict>().is_some());
                barrier.wait();
                [
                    acquired,
                    code_ok,
                    code_conflict,
                    status_ok,
                    status_conflict,
                    review_ok,
                    review_conflict,
                    put_ok,
                    put_conflict,
                    resume_ok,
                    resume_conflict,
                    queue_ok,
                    queue_conflict,
                ]
            })
        };

        let a = run_lead(
            db,
            "lead-a",
            barrier.clone(),
            code.clone(),
            review.clone(),
            put.clone(),
        );
        let b = run_lead(
            other,
            "lead-b",
            barrier,
            code.clone(),
            review.clone(),
            put.clone(),
        );
        let a = a.join().unwrap();
        let b = b.join().unwrap();
        assert_eq!(usize::from(a[0] as u8) + usize::from(b[0] as u8), 1);
        for (success, conflict) in [(1, 2), (3, 4), (5, 6), (7, 8), (9, 10), (11, 12)] {
            assert_eq!(
                usize::from(a[success] as u8) + usize::from(b[success] as u8),
                1
            );
            assert_eq!(
                usize::from(a[conflict] as u8) + usize::from(b[conflict] as u8),
                1
            );
        }
        let winner = if a[0] { "lead-a" } else { "lead-b" };
        let check_db = Db::open_at(&path).unwrap();
        let rows = check_db.list_dispatches().unwrap();
        assert_eq!(rows.len(), 4);
        let mut stages: Vec<Option<String>> = rows.iter().map(|row| row.stage.clone()).collect();
        stages.sort();
        assert_eq!(
            stages,
            vec![
                Some("code".into()),
                Some("finish".into()),
                Some("put".into()),
                Some("review".into())
            ]
        );
        for row in rows {
            assert_eq!(row.issue_id, "linear:RACE");
        }
        let bound: Vec<Option<String>> = {
            let mut stmt = check_db
                .conn()
                .prepare("SELECT lead_lease FROM agent_dispatches ORDER BY id")
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert_eq!(bound, vec![Some("repo:linear:RACE".into()); 4]);
        assert_eq!(
            check_db
                .pipeline_lease_row("repo:linear:RACE")
                .unwrap()
                .unwrap()
                .0,
            winner
        );
        assert_eq!(usize::from(a[11] as u8) + usize::from(b[11] as u8), 1);
        assert_eq!(usize::from(a[12] as u8) + usize::from(b[12] as u8), 1);
        assert_eq!(check_db.list_merge_queue().unwrap().len(), 1);

        // Model the original Lead losing the issue lease before its terminal
        // action runs. The executor recovers the proof saved on the lane's
        // root dispatch; it must not borrow the replacement Lead's live proof.
        let old_proof = check_db
            .dispatch_lead_proof(*code.lock().unwrap().as_ref().unwrap())
            .unwrap()
            .unwrap();
        check_db
            .release_pipeline_lease_row("repo:linear:RACE", winner)
            .unwrap();
        let replacement = if winner == "lead-a" {
            "lead-b"
        } else {
            "lead-a"
        };
        let replacement_generation = check_db
            .acquire_pipeline_lease_fenced("repo:linear:RACE", replacement, 300)
            .unwrap()
            .unwrap();
        assert!(replacement_generation > old_proof.2);
        let removed = check_db
            .conn()
            .execute("DELETE FROM merge_queue WHERE worktree='/wt/race'", [])
            .unwrap();
        assert_eq!(removed, 1, "remove the winner's earlier enrollment");
        let stale_terminal = check_db.enqueue_merge_candidate_with_identity_and_lead(
            "/wt/race",
            "feature",
            "main",
            &crate::store::MergeCandidate {
                branch_ref: "refs/heads/feature".into(),
                candidate_oid: "d".repeat(40),
            },
            &crate::store::MergeEnqueueIdentity {
                common_dir: "/repo/.git".into(),
                admin_dir: "/repo/.git/worktrees/race".into(),
                common_dir_identity: "repo-id".into(),
                admin_dir_identity: "race-id".into(),
                worktree_root_identity: "root-id".into(),
            },
            "linear:RACE",
            LeadProof::Fenced {
                name: &old_proof.0,
                owner: &old_proof.1,
                generation: old_proof.2,
            },
        );
        assert!(matches!(
            stale_terminal,
            Err(ref error) if error.downcast_ref::<LeadLeaseConflict>().is_some()
        ));
        assert!(check_db.list_merge_queue().unwrap().is_empty());
    }

    #[test]
    fn merge_enrollment_rejects_a_stale_lead_generation_without_writing() {
        let (db, _dir) = temp_db();
        let lease = "repo:linear:ENROLL";
        let first_generation = db
            .acquire_pipeline_lease_fenced(lease, "lead", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        let lane_row = db
            .claim_dispatch_admitted_led(
                crate::issue::NewDispatch::new("linear:ENROLL", "/wt/enroll", "coder"),
                2,
                None,
                None,
                None,
                LeadProof::Fenced {
                    name: lease,
                    owner: "lead",
                    generation: first_generation,
                },
            )
            .unwrap()
            .unwrap();
        let (saved_lease, saved_owner, saved_generation) =
            db.dispatch_lead_proof(lane_row).unwrap().unwrap();
        db.release_pipeline_lease_row(lease, "lead").unwrap();
        let current_generation = db
            .acquire_pipeline_lease_fenced(lease, "lead", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        assert!(current_generation > first_generation);

        let candidate = crate::store::MergeCandidate {
            branch_ref: "refs/heads/feature".into(),
            candidate_oid: "b".repeat(40),
        };
        let identity = crate::store::MergeEnqueueIdentity {
            common_dir: "/repo/.git".into(),
            admin_dir: "/repo/.git/worktrees/enroll".into(),
            common_dir_identity: "repo-id".into(),
            admin_dir_identity: "enroll-id".into(),
            worktree_root_identity: "root-id".into(),
        };
        let error = db
            .enqueue_merge_candidate_with_identity_and_lead(
                "/wt/enroll",
                "feature",
                "main",
                &candidate,
                &identity,
                "linear:ENROLL",
                LeadProof::Fenced {
                    name: &saved_lease,
                    owner: &saved_owner,
                    generation: saved_generation,
                },
            )
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<LeadLeaseConflict>(),
            Some(LeadLeaseConflict::StaleGeneration {
                presented,
                current,
                ..
            }) if *presented == first_generation && *current == current_generation
        ));
        assert!(db.list_merge_queue().unwrap().is_empty());
    }

    #[test]
    fn merge_enrollment_rejects_a_valid_lead_for_another_worktree() {
        let (db, _dir) = temp_db();
        let lease = "repo:linear:WORKTREE";
        let generation = db
            .acquire_pipeline_lease_fenced(lease, "lead", MIN_LEASE_TTL_SECS)
            .unwrap()
            .unwrap();
        let proof = LeadProof::Fenced {
            name: lease,
            owner: "lead",
            generation,
        };
        db.claim_dispatch_admitted_led(
            crate::issue::NewDispatch {
                stage: Some("code"),
                ..crate::issue::NewDispatch::new("linear:WORKTREE", "/wt/issue", "coder")
            },
            2,
            None,
            None,
            None,
            proof,
        )
        .unwrap()
        .unwrap();

        let candidate = crate::store::MergeCandidate {
            branch_ref: "refs/heads/feature".into(),
            candidate_oid: "c".repeat(40),
        };
        let identity = crate::store::MergeEnqueueIdentity {
            common_dir: "/repo/.git".into(),
            admin_dir: "/repo/.git/worktrees/foreign".into(),
            common_dir_identity: "repo-id".into(),
            admin_dir_identity: "foreign-id".into(),
            worktree_root_identity: "root-id".into(),
        };
        let error = db
            .enqueue_merge_candidate_with_identity_and_lead(
                "/wt/other-issue",
                "feature",
                "main",
                &candidate,
                &identity,
                "linear:WORKTREE",
                proof,
            )
            .unwrap_err();
        assert!(error.to_string().contains("not an active lane"));
        assert!(db.list_merge_queue().unwrap().is_empty());
    }

    // Each round races two fresh connections to one file DB; no process,
    // lease, or clock participates, and the barrier is the only start signal.
    #[test]
    fn interleave_set_status_vs_run_fenced_exit_has_exactly_one_winner() {
        let (seed_db, dir) = temp_db();
        drop(seed_db);
        let path = dir.path().join("thegn.db");
        let mut a_wins = Vec::with_capacity(20);

        for round in 0..20_u32 {
            let a_db = Db::open_at(&path).unwrap();
            let b_db = Db::open_at(&path).unwrap();
            let id = put_row(
                &a_db,
                &format!("linear:INTERLEAVE-{round}"),
                &format!("/wt/interleave-{round}"),
            );
            a_db.update_dispatch_status(id, AgentDispatchStatus::Running)
                .unwrap();
            let run = a_db.dispatch_run_ref(id).unwrap().unwrap();
            let barrier = std::sync::Barrier::new(2);

            // Both writers start together. SQLite serializes their writes;
            // the losing checked transition must observe the winning status.
            let (a, b) = std::thread::scope(|scope| {
                let a_barrier = &barrier;
                let b_barrier = &barrier;
                let a_thread = scope.spawn(move || {
                    a_barrier.wait();
                    a_db.set_dispatch_status_checked(
                        id,
                        AgentDispatchStatus::Running,
                        AgentDispatchStatus::Abandoned,
                        None,
                    )
                });
                let b_thread = scope.spawn(move || {
                    b_barrier.wait();
                    b_db.compare_and_set_dispatch_status_run(
                        &run,
                        AgentDispatchStatus::Running,
                        AgentDispatchStatus::Done,
                        None,
                    )
                });
                (a_thread.join().unwrap(), b_thread.join().unwrap())
            });
            let b_won = b.unwrap();
            let a_won = a.is_ok();
            assert_ne!(a_won, b_won, "exactly one status writer wins");
            if !a_won {
                assert!(matches!(
                    a.unwrap_err().downcast_ref::<DispatchTransitionConflict>(),
                    Some(DispatchTransitionConflict::Stale {
                        id: stale_id,
                        expected: AgentDispatchStatus::Running,
                        actual: AgentDispatchStatus::Done,
                    }) if *stale_id == id
                ));
            }
            let check_db = Db::open_at(&path).unwrap();
            let final_row = check_db.get_dispatch(id).unwrap().unwrap();
            assert_eq!(
                final_row.status,
                if a_won {
                    AgentDispatchStatus::Abandoned
                } else {
                    AgentDispatchStatus::Done
                }
            );
            a_wins.push(a_won);
        }
    }

    // Each round races two fresh connections to one file DB; no process,
    // lease, or clock participates, and the barrier is the only start signal.
    #[test]
    fn interleave_relaunch_bind_vs_auto_exit_never_writes_through_the_new_run() {
        let (seed_db, dir) = temp_db();
        drop(seed_db);
        let path = dir.path().join("thegn.db");
        let mut bind_wins = Vec::with_capacity(20);

        for round in 0..20_u32 {
            let a_db = Db::open_at(&path).unwrap();
            let b_db = Db::open_at(&path).unwrap();
            let id = put_row(
                &a_db,
                &format!("linear:INTERLEAVE-{round}"),
                &format!("/wt/interleave-{round}"),
            );
            a_db.update_dispatch_status(id, AgentDispatchStatus::Running)
                .unwrap();
            let old_run = a_db.dispatch_run_ref(id).unwrap().unwrap();
            let old_run_for_exit = old_run.clone();
            let barrier = std::sync::Barrier::new(2);

            // The bind increments run_gen; an exit based on old_run must then
            // lose, while an exit that wins first prevents the bind.
            let (bound, exited) = std::thread::scope(|scope| {
                let bind_barrier = &barrier;
                let exit_barrier = &barrier;
                let bind_thread = scope.spawn(move || {
                    bind_barrier.wait();
                    a_db.bind_dispatch_session(id, "new-session")
                });
                let exit_thread = scope.spawn(move || {
                    exit_barrier.wait();
                    b_db.compare_and_set_dispatch_status_run(
                        &old_run_for_exit,
                        AgentDispatchStatus::Running,
                        AgentDispatchStatus::Done,
                        None,
                    )
                });
                (bind_thread.join().unwrap(), exit_thread.join().unwrap())
            });
            let bound = bound.unwrap();
            let exited = exited.unwrap();
            assert_ne!(bound, exited, "exactly one run writer wins");

            let check_db = Db::open_at(&path).unwrap();
            let final_row = check_db.get_dispatch(id).unwrap().unwrap();
            let final_run = check_db.dispatch_run_ref(id).unwrap().unwrap();
            if bound {
                assert_eq!(final_row.status, AgentDispatchStatus::Running);
                assert_eq!(final_row.session_id.as_deref(), Some("new-session"));
                assert_eq!(final_run.run_gen, old_run.run_gen + 1);
            } else {
                assert_eq!(final_row.status, AgentDispatchStatus::Done);
                assert_eq!(final_row.session_id, None);
                assert_eq!(final_run.run_gen, old_run.run_gen);
            }
            bind_wins.push(bound);
        }
    }

    // Each round races two fresh connections to one file DB; no process,
    // lease, or clock participates, and the barrier is the only start signal.
    #[test]
    fn interleave_publish_vs_abandon_preserves_exactly_one_verdict() {
        let (seed_db, dir) = temp_db();
        drop(seed_db);
        let path = dir.path().join("thegn.db");
        let mut publishes_win = Vec::with_capacity(20);

        for round in 0..20_u32 {
            let a_db = Db::open_at(&path).unwrap();
            let b_db = Db::open_at(&path).unwrap();
            let id = put_row(
                &a_db,
                &format!("linear:INTERLEAVE-{round}"),
                &format!("/wt/interleave-{round}"),
            );
            let barrier = std::sync::Barrier::new(2);

            // Publishing may advance Queued to Running, or abandonment may
            // retire the reservation first; neither outcome may be reversed.
            let (published, abandoned) = std::thread::scope(|scope| {
                let publish_barrier = &barrier;
                let abandon_barrier = &barrier;
                let publish_thread = scope.spawn(move || {
                    publish_barrier.wait();
                    a_db.publish_dispatch_run(id, "s1", "/art")
                });
                let abandon_thread = scope.spawn(move || {
                    abandon_barrier.wait();
                    b_db.set_dispatch_status_checked(
                        id,
                        AgentDispatchStatus::Queued,
                        AgentDispatchStatus::Abandoned,
                        None,
                    )
                });
                (
                    publish_thread.join().unwrap(),
                    abandon_thread.join().unwrap(),
                )
            });
            let published = published.unwrap();
            let check_db = Db::open_at(&path).unwrap();
            let final_row = check_db.get_dispatch(id).unwrap().unwrap();
            match (published, abandoned) {
                (crate::issue::DispatchRunPublishOutcome::Published, Ok(())) => {
                    panic!("publish and abandon both reported success");
                }
                (crate::issue::DispatchRunPublishOutcome::Published, Err(error)) => {
                    assert!(matches!(
                        error.downcast_ref::<DispatchTransitionConflict>(),
                        Some(DispatchTransitionConflict::Stale {
                            id: stale_id,
                            expected: AgentDispatchStatus::Queued,
                            actual: AgentDispatchStatus::Running,
                        }) if *stale_id == id
                    ));
                    assert_eq!(final_row.status, AgentDispatchStatus::Running);
                    assert_eq!(final_row.session_id.as_deref(), Some("s1"));
                    publishes_win.push(true);
                }
                (
                    crate::issue::DispatchRunPublishOutcome::StateChanged {
                        status: AgentDispatchStatus::Abandoned,
                    },
                    Ok(()),
                ) => {
                    assert_eq!(final_row.status, AgentDispatchStatus::Abandoned);
                    assert_eq!(final_row.session_id, None);
                    publishes_win.push(false);
                }
                (other, result) => {
                    panic!("unexpected publish/abandon outcomes: {other:?}, {result:?}")
                }
            }
        }
    }

    // Each round races two fresh connections to one file DB; no process,
    // lease, or clock participates, and the barrier is the only start signal.
    // Retry publication wins by changing Spawning to Running; abandonment
    // wins by retiring Spawning first, so the status-only retry CAS then misses.
    #[test]
    fn interleave_retry_publish_vs_abandon_has_exactly_one_winner() {
        let (seed_db, dir) = temp_db();
        drop(seed_db);
        let path = dir.path().join("thegn.db");

        for round in 0..20_u32 {
            let a_db = Db::open_at(&path).unwrap();
            let b_db = Db::open_at(&path).unwrap();
            let id = put_row(
                &a_db,
                &format!("linear:INTERLEAVE-R{round}"),
                &format!("/wt/interleave-r{round}"),
            );
            a_db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
                .unwrap();
            let before = a_db.dispatch_run_ref(id).unwrap().unwrap();
            let barrier = std::sync::Barrier::new(2);

            let (a, b) = std::thread::scope(|scope| {
                let a_barrier = &barrier;
                let b_barrier = &barrier;
                let a_thread = scope.spawn(move || {
                    a_barrier.wait();
                    a_db.compare_and_set_dispatch_retry_run(
                        id,
                        AgentDispatchStatus::Spawning,
                        "retry-session",
                        "retry.md",
                    )
                });
                let b_thread = scope.spawn(move || {
                    b_barrier.wait();
                    b_db.set_dispatch_status_checked(
                        id,
                        AgentDispatchStatus::Spawning,
                        AgentDispatchStatus::Abandoned,
                        None,
                    )
                });
                (a_thread.join().unwrap(), b_thread.join().unwrap())
            });
            let a_won = a.unwrap();
            let b_won = b.is_ok();
            assert_ne!(a_won, b_won, "exactly one retry/abandon writer wins");
            if !b_won {
                assert!(matches!(
                    b.unwrap_err().downcast_ref::<DispatchTransitionConflict>(),
                    Some(DispatchTransitionConflict::Stale {
                        id: stale_id,
                        expected: AgentDispatchStatus::Spawning,
                        actual: AgentDispatchStatus::Running,
                    }) if *stale_id == id
                ));
            }

            let check_db = Db::open_at(&path).unwrap();
            let final_row = check_db.get_dispatch(id).unwrap().unwrap();
            let final_run = check_db.dispatch_run_ref(id).unwrap().unwrap();
            if a_won {
                assert_eq!(final_row.status, AgentDispatchStatus::Running);
                assert_eq!(final_row.session_id.as_deref(), Some("retry-session"));
                assert_eq!(final_row.artifact_path.as_deref(), Some("retry.md"));
                assert_eq!(final_run.run_gen, before.run_gen + 1);
            } else {
                assert_eq!(final_row.status, AgentDispatchStatus::Abandoned);
                assert_eq!(final_row.session_id, None);
                assert_eq!(final_run.run_gen, before.run_gen);
            }
        }
    }

    // Each round races two fresh connections to one file DB; no process,
    // lease, or clock participates, and the barrier is the only start signal.
    // The park CAS writes WaitingHuman and its note; Done wins by status CAS,
    // while the run identity and generation remain unchanged in either order.
    #[test]
    fn interleave_retry_park_vs_set_status_has_exactly_one_winner() {
        let (seed_db, dir) = temp_db();
        drop(seed_db);
        let path = dir.path().join("thegn.db");

        for round in 0..20_u32 {
            let a_db = Db::open_at(&path).unwrap();
            let b_db = Db::open_at(&path).unwrap();
            let id = put_row(
                &a_db,
                &format!("linear:INTERLEAVE-R{round}"),
                &format!("/wt/interleave-r{round}"),
            );
            a_db.update_dispatch_status(id, AgentDispatchStatus::Running)
                .unwrap();
            a_db.stamp_dispatch_run(id, "park-session", "park.md")
                .unwrap();
            let run = a_db.dispatch_run_ref(id).unwrap().unwrap();
            let barrier = std::sync::Barrier::new(2);

            let (a, b) = std::thread::scope(|scope| {
                let a_barrier = &barrier;
                let b_barrier = &barrier;
                let run_for_park = &run;
                let a_thread = scope.spawn(move || {
                    a_barrier.wait();
                    a_db.compare_and_set_dispatch_retry_park_run(
                        run_for_park,
                        AgentDispatchStatus::Running,
                        "transport parked",
                    )
                });
                let b_thread = scope.spawn(move || {
                    b_barrier.wait();
                    b_db.set_dispatch_status_checked(
                        id,
                        AgentDispatchStatus::Running,
                        AgentDispatchStatus::Done,
                        None,
                    )
                });
                (a_thread.join().unwrap(), b_thread.join().unwrap())
            });
            let a_won = a.unwrap();
            let b_won = b.is_ok();
            assert_ne!(a_won, b_won, "exactly one retry-park/status writer wins");
            if !b_won {
                assert!(matches!(
                    b.unwrap_err().downcast_ref::<DispatchTransitionConflict>(),
                    Some(DispatchTransitionConflict::Stale {
                        id: stale_id,
                        expected: AgentDispatchStatus::Running,
                        actual: AgentDispatchStatus::WaitingHuman,
                    }) if *stale_id == id
                ));
            }

            let check_db = Db::open_at(&path).unwrap();
            let final_row = check_db.get_dispatch(id).unwrap().unwrap();
            let note = check_db
                .conn()
                .query_row(
                    "SELECT note FROM agent_dispatches WHERE id=?1",
                    [id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .unwrap();
            if a_won {
                assert_eq!(final_row.status, AgentDispatchStatus::WaitingHuman);
                assert_eq!(note, Some("transport parked".to_string()));
            } else {
                assert_eq!(final_row.status, AgentDispatchStatus::Done);
                assert_eq!(note, None);
            }
            assert_eq!(check_db.dispatch_run_ref(id).unwrap().unwrap(), run);
        }
    }

    // Each round races two fresh connections to one file DB; no process,
    // lease, or clock participates, and the barrier is the only start signal.
    // The generation predicate plus the atomic retry_counted_gen update lets
    // exactly one observation of a run consume its next retry attempt.
    #[test]
    fn interleave_duplicate_retry_counts_spend_exactly_one_attempt() {
        let (seed_db, dir) = temp_db();
        drop(seed_db);
        let path = dir.path().join("thegn.db");

        for round in 0..20_u32 {
            let a_db = Db::open_at(&path).unwrap();
            let b_db = Db::open_at(&path).unwrap();
            let id = put_row(
                &a_db,
                &format!("linear:INTERLEAVE-R{round}"),
                &format!("/wt/interleave-r{round}"),
            );
            a_db.update_dispatch_status(id, AgentDispatchStatus::Running)
                .unwrap();
            a_db.stamp_dispatch_run(id, "count-session", "count.md")
                .unwrap();
            let run = a_db.dispatch_run_ref(id).unwrap().unwrap();
            let run_b = run.clone();
            let barrier = std::sync::Barrier::new(2);

            let (a, b) = std::thread::scope(|scope| {
                let a_barrier = &barrier;
                let b_barrier = &barrier;
                let a_run = &run;
                let a_thread = scope.spawn(move || {
                    a_barrier.wait();
                    a_db.count_dispatch_retry_attempt_run(a_run, "transport")
                });
                let b_thread = scope.spawn(move || {
                    b_barrier.wait();
                    b_db.count_dispatch_retry_attempt_run(&run_b, "transport")
                });
                (a_thread.join().unwrap(), b_thread.join().unwrap())
            });
            let results = [a.unwrap(), b.unwrap()];
            assert_eq!(
                results.iter().filter(|result| **result == Some(1)).count(),
                1
            );
            assert_eq!(results.iter().filter(|result| result.is_none()).count(), 1);

            let check_db = Db::open_at(&path).unwrap();
            assert_eq!(check_db.dispatch_retry_attempt(id).unwrap(), Some(1));
        }
    }

    // Each round races two fresh connections to one file DB; no process or
    // lease participates, and the barrier is the only start signal. The DB
    // timestamp is asserted only for presence, never for an exact value.
    // The exit CAS has one winner, so an observer cannot overwrite the code
    // or timestamp recorded by the other observer.
    #[test]
    fn interleave_exit_duplicate_stamps_record_exactly_once() {
        let (seed_db, dir) = temp_db();
        drop(seed_db);
        let path = dir.path().join("thegn.db");

        for round in 0..20_u32 {
            let a_db = Db::open_at(&path).unwrap();
            let b_db = Db::open_at(&path).unwrap();
            let id = put_row(
                &a_db,
                &format!("linear:INTERLEAVE-X{round}"),
                &format!("/wt/interleave-x{round}"),
            );
            a_db.update_dispatch_status(id, AgentDispatchStatus::Running)
                .unwrap();
            a_db.stamp_dispatch_run(id, "exit-session", "exit.md")
                .unwrap();
            let run = a_db.dispatch_run_ref(id).unwrap().unwrap();
            let run_b = run.clone();
            let barrier = std::sync::Barrier::new(2);

            let (a, b) = std::thread::scope(|scope| {
                let a_barrier = &barrier;
                let b_barrier = &barrier;
                let a_run = &run;
                let a_thread = scope.spawn(move || {
                    a_barrier.wait();
                    a_db.stamp_dispatch_exit(a_run, Some(1))
                });
                let b_thread = scope.spawn(move || {
                    b_barrier.wait();
                    b_db.stamp_dispatch_exit(&run_b, Some(2))
                });
                (a_thread.join().unwrap(), b_thread.join().unwrap())
            });
            let results = [a.unwrap(), b.unwrap()];
            assert_eq!(
                results
                    .iter()
                    .filter(|result| **result == ExitStamp::Stamped)
                    .count(),
                1
            );
            assert_eq!(
                results
                    .iter()
                    .filter(|result| **result == ExitStamp::AlreadyStamped)
                    .count(),
                1
            );

            let check_db = Db::open_at(&path).unwrap();
            let final_row = check_db.get_dispatch(id).unwrap().unwrap();
            let expected_exit_code = if results[0] == ExitStamp::Stamped {
                Some(1)
            } else {
                Some(2)
            };
            assert_eq!(final_row.exit_code, expected_exit_code);
            assert!(final_row.exited_at_ms.is_some());
            assert_eq!(check_db.dispatch_run_ref(id).unwrap().unwrap(), run);
        }
    }

    // Each round races two fresh connections to one file DB; the reservation
    // keeps the old run identity while publication atomically replaces it.
    // If the old exit stamps first, publication clears that stamp; if
    // publication wins first, the exit is stale. The barrier is the only
    // start signal and the final generation must identify the new run.
    #[test]
    fn interleave_exit_late_stamp_vs_retry_publication_never_closes_the_new_run() {
        let (seed_db, dir) = temp_db();
        drop(seed_db);
        let path = dir.path().join("thegn.db");

        for round in 0..20_u32 {
            let a_db = Db::open_at(&path).unwrap();
            let b_db = Db::open_at(&path).unwrap();
            let id = put_row(
                &a_db,
                &format!("linear:INTERLEAVE-X{round}"),
                &format!("/wt/interleave-x{round}"),
            );
            a_db.update_dispatch_status(id, AgentDispatchStatus::Running)
                .unwrap();
            a_db.stamp_dispatch_run(id, "old-session", "old.md")
                .unwrap();
            a_db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
                .unwrap();
            let old_run = a_db.dispatch_run_ref(id).unwrap().unwrap();
            let old_run_for_exit = old_run.clone();
            let barrier = std::sync::Barrier::new(2);

            let (a, b) = std::thread::scope(|scope| {
                let a_barrier = &barrier;
                let b_barrier = &barrier;
                let a_thread = scope.spawn(move || {
                    a_barrier.wait();
                    a_db.compare_and_set_dispatch_retry_run(
                        id,
                        AgentDispatchStatus::Spawning,
                        "new-session",
                        "new.md",
                    )
                });
                let b_thread = scope.spawn(move || {
                    b_barrier.wait();
                    b_db.stamp_dispatch_exit(&old_run_for_exit, Some(1))
                });
                (a_thread.join().unwrap(), b_thread.join().unwrap())
            });
            assert!(a.unwrap());
            let exit_result = b.unwrap();
            assert!(matches!(exit_result, ExitStamp::Stamped | ExitStamp::Stale));

            let check_db = Db::open_at(&path).unwrap();
            let final_row = check_db.get_dispatch(id).unwrap().unwrap();
            let final_run = check_db.dispatch_run_ref(id).unwrap().unwrap();
            assert_eq!(final_row.status, AgentDispatchStatus::Running);
            assert_eq!(final_row.session_id.as_deref(), Some("new-session"));
            assert_eq!(final_row.exit_code, None);
            assert_eq!(final_row.exited_at_ms, None);
            assert_eq!(final_run.run_gen, old_run.run_gen + 1);
        }
    }

    // Each round races a run-fenced park and status-only retry publication
    // through two fresh connections to one file DB. If park wins, the changed
    // status rejects publication; if publication wins, its generation bump
    // rejects the stale park, so the replacement remains live.
    #[test]
    fn interleave_exit_stale_park_vs_retry_publication_has_exactly_one_winner() {
        let (seed_db, dir) = temp_db();
        drop(seed_db);
        let path = dir.path().join("thegn.db");

        for round in 0..20_u32 {
            let a_db = Db::open_at(&path).unwrap();
            let b_db = Db::open_at(&path).unwrap();
            let id = put_row(
                &a_db,
                &format!("linear:INTERLEAVE-X{round}"),
                &format!("/wt/interleave-x{round}"),
            );
            // A relaunched row is `spawning` until its replacement is published.
            a_db.update_dispatch_status(id, AgentDispatchStatus::Spawning)
                .unwrap();
            a_db.stamp_dispatch_run(id, "park-session", "park.md")
                .unwrap();
            let run = a_db.dispatch_run_ref(id).unwrap().unwrap();
            let barrier = std::sync::Barrier::new(2);

            let (a, b) = std::thread::scope(|scope| {
                let a_barrier = &barrier;
                let b_barrier = &barrier;
                let a_run = &run;
                let a_thread = scope.spawn(move || {
                    a_barrier.wait();
                    a_db.compare_and_set_dispatch_retry_park_run(
                        a_run,
                        AgentDispatchStatus::Spawning,
                        "transport parked",
                    )
                });
                let b_thread = scope.spawn(move || {
                    b_barrier.wait();
                    b_db.compare_and_set_dispatch_retry_run(
                        id,
                        AgentDispatchStatus::Spawning,
                        "relaunch-session",
                        "relaunch.md",
                    )
                });
                (a_thread.join().unwrap(), b_thread.join().unwrap())
            });
            let a_won = a.unwrap();
            let b_won = b.unwrap();
            assert_ne!(a_won, b_won, "exactly one run-fenced park/retry wins");

            let check_db = Db::open_at(&path).unwrap();
            let final_row = check_db.get_dispatch(id).unwrap().unwrap();
            let final_run = check_db.dispatch_run_ref(id).unwrap().unwrap();
            if a_won {
                assert_eq!(final_row.status, AgentDispatchStatus::WaitingHuman);
                assert_eq!(final_row.session_id.as_deref(), Some("park-session"));
                assert_eq!(final_row.note, Some("transport parked".to_string()));
                assert_eq!(final_run.run_gen, run.run_gen);
            } else {
                assert_eq!(final_row.status, AgentDispatchStatus::Running);
                assert_eq!(final_row.session_id.as_deref(), Some("relaunch-session"));
                assert_eq!(final_row.note, None);
                assert_eq!(final_run.run_gen, run.run_gen + 1);
            }
        }
    }

    fn rows_in_every_status(db: &Db) -> Vec<(i64, &'static str)> {
        let statuses = [
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Spawning,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::WaitingHuman,
            AgentDispatchStatus::PrOpen,
            AgentDispatchStatus::Merged,
            AgentDispatchStatus::Abandoned,
            AgentDispatchStatus::Done,
            AgentDispatchStatus::Failed,
        ];
        let mut rows = Vec::with_capacity(statuses.len() + 1);
        for (index, status) in statuses.into_iter().enumerate() {
            let issue_id = format!("linear:FENCE-{index}");
            let worktree = format!("/wt/fence-{index}");
            let id = put_row(db, &issue_id, &worktree);
            db.update_dispatch_status(id, status).unwrap();
            rows.push((id, status.as_str()));
        }
        let issue_id = "linear:FENCE-9";
        let id = put_row(db, issue_id, "/wt/fence-9");
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET status='zombie' WHERE id=?1",
                [id],
            )
            .unwrap();
        rows.push((id, "zombie"));
        rows
    }

    type RunFenceRowSnapshot = (
        String,
        Option<String>,
        Option<String>,
        i64,
        Option<i64>,
        Option<i64>,
    );

    fn run_fence_row_snapshot(db: &Db, id: i64) -> RunFenceRowSnapshot {
        db.conn()
            .query_row(
                "SELECT status, session_id, artifact_path, run_gen, exit_code, exited_at_ms \
                 FROM agent_dispatches WHERE id=?1",
                [id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .unwrap()
    }

    #[test]
    fn run_fence_table_publish_admits_only_reservations() {
        let db = Db::open_memory().unwrap();
        for (id, stored) in rows_in_every_status(&db) {
            let before = run_fence_row_snapshot(&db, id);
            let parsed = AgentDispatchStatus::parse(stored);
            let outcome = db.publish_dispatch_run(id, "s-new", "a.md").unwrap();
            if matches!(
                parsed,
                AgentDispatchStatus::Queued | AgentDispatchStatus::Spawning
            ) {
                assert_eq!(outcome, DispatchRunPublishOutcome::Published, "{stored}");
                let after = run_fence_row_snapshot(&db, id);
                assert_eq!(after.0, AgentDispatchStatus::Running.as_str(), "{stored}");
                assert_eq!(after.1.as_deref(), Some("s-new"), "{stored}");
                assert_eq!(after.2.as_deref(), Some("a.md"), "{stored}");
                assert_eq!(after.3, before.3 + 1, "{stored}");
            } else {
                assert_eq!(
                    outcome,
                    DispatchRunPublishOutcome::StateChanged { status: parsed },
                    "{stored}"
                );
                assert_eq!(run_fence_row_snapshot(&db, id), before, "{stored}");
            }
        }
    }

    #[test]
    fn run_fence_table_bind_admits_only_active_sessionless_rows() {
        let db = Db::open_memory().unwrap();
        for (id, stored) in rows_in_every_status(&db) {
            let before = run_fence_row_snapshot(&db, id);
            let parsed = AgentDispatchStatus::parse(stored);
            let bound = db.bind_dispatch_session(id, "s-bind").unwrap();
            assert_eq!(bound, parsed.is_active(), "{stored}");
            let after = run_fence_row_snapshot(&db, id);
            if parsed.is_active() {
                assert_eq!(after.0, before.0, "{stored}");
                assert_eq!(after.1.as_deref(), Some("s-bind"), "{stored}");
                assert_eq!(after.2, before.2, "{stored}");
                assert_eq!(after.3, before.3 + 1, "{stored}");
                assert!(
                    !db.bind_dispatch_session(id, "s-overwrite").unwrap(),
                    "{stored}"
                );
                assert_eq!(run_fence_row_snapshot(&db, id), after, "{stored}");
            } else {
                assert_eq!(after, before, "{stored}");
            }
        }
    }

    #[test]
    fn run_fence_table_fenced_cas_refuses_a_stale_run_for_every_status() {
        let db = Db::open_memory().unwrap();
        for (id, stored) in rows_in_every_status(&db) {
            let stale = db.dispatch_run_ref(id).unwrap().unwrap();
            let parsed = AgentDispatchStatus::parse(stored);
            if parsed.is_active() {
                assert!(db.bind_dispatch_session(id, "s-newer").unwrap(), "{stored}");
            } else {
                db.conn()
                    .execute(
                        "UPDATE agent_dispatches SET run_gen=run_gen+1 WHERE id=?1",
                        [id],
                    )
                    .unwrap();
            }
            let row_after_bump = run_fence_row_snapshot(&db, id);
            // A transition the status machine forbids is refused up front as a
            // typed error, for the stale and the fresh run alike, and leaves the
            // row untouched; the run fence only decides the legal cells.
            if !set_status_transition_allowed(parsed, AgentDispatchStatus::Failed) {
                for run in [&stale, &db.dispatch_run_ref(id).unwrap().unwrap()] {
                    let error = db
                        .compare_and_set_dispatch_status_run(
                            run,
                            parsed,
                            AgentDispatchStatus::Failed,
                            None,
                        )
                        .unwrap_err();
                    assert!(
                        matches!(
                            error.downcast_ref::<DispatchTransitionConflict>(),
                            Some(DispatchTransitionConflict::Illegal { .. })
                        ),
                        "{stored}: {error:#}"
                    );
                }
                assert_eq!(run_fence_row_snapshot(&db, id), row_after_bump, "{stored}");
                continue;
            }
            // The zombie legacy row's stale cell is refused by the status clause,
            // not the run fence.
            assert!(
                !db.compare_and_set_dispatch_status_run(
                    &stale,
                    parsed,
                    AgentDispatchStatus::Failed,
                    None,
                )
                .unwrap(),
                "stale generation must refuse for {stored}"
            );
            assert_eq!(run_fence_row_snapshot(&db, id), row_after_bump, "{stored}");

            let fresh = db.dispatch_run_ref(id).unwrap().unwrap();
            let changed = db
                .compare_and_set_dispatch_status_run(
                    &fresh,
                    parsed,
                    AgentDispatchStatus::Failed,
                    None,
                )
                .unwrap();
            if stored == "zombie" {
                // The fenced CAS binds expected.as_str(); today's SQL cannot match raw legacy text.
                assert!(!changed, "{stored}");
                assert_eq!(run_fence_row_snapshot(&db, id).0, "zombie");
            } else {
                assert!(changed, "{stored}");
                assert_eq!(run_fence_row_snapshot(&db, id).0, "failed", "{stored}");
            }
        }
    }

    #[test]
    fn run_fence_table_exit_stamp_is_run_fenced_not_status_fenced() {
        let db = Db::open_memory().unwrap();
        for (id, stored) in rows_in_every_status(&db) {
            let fresh = db.dispatch_run_ref(id).unwrap().unwrap();
            let before = run_fence_row_snapshot(&db, id);
            let stale = crate::issue::DispatchRunRef {
                run_gen: fresh.run_gen - 1,
                ..fresh.clone()
            };
            assert_eq!(
                db.stamp_dispatch_exit(&stale, Some(9)).unwrap(),
                ExitStamp::Stale,
                "{stored}"
            );
            let after_stale = run_fence_row_snapshot(&db, id);
            assert_eq!(after_stale, before, "{stored}");
            assert_eq!(
                after_stale.4, None,
                "stale stamp must leave exit_code NULL: {stored}"
            );
            assert_eq!(
                after_stale.5, None,
                "stale stamp must leave exited_at_ms NULL: {stored}"
            );
            assert_eq!(
                db.stamp_dispatch_exit(&fresh, Some(7)).unwrap(),
                ExitStamp::Stamped,
                "{stored}"
            );
            let after_fresh = run_fence_row_snapshot(&db, id);
            assert_eq!(after_fresh.4, Some(7), "{stored}");
            assert!(after_fresh.5.is_some(), "{stored}");
            assert_eq!(
                db.stamp_dispatch_exit(&fresh, Some(8)).unwrap(),
                ExitStamp::AlreadyStamped,
                "{stored}"
            );
            assert_eq!(run_fence_row_snapshot(&db, id), after_fresh, "{stored}");
        }
        let missing = crate::issue::DispatchRunRef {
            id: 999_999,
            issue_id: "linear:FENCE-MISSING".into(),
            session_id: String::new(),
            run_gen: 0,
        };
        assert_eq!(
            db.stamp_dispatch_exit(&missing, Some(1)).unwrap(),
            ExitStamp::Missing
        );
    }

    fn report_fence_running_row(db: &Db, issue: &str) -> i64 {
        use crate::store::NotificationStore;
        let id = put_row(db, issue, "/wt/report-fence");
        db.update_dispatch_status(id, AgentDispatchStatus::Running)
            .unwrap();
        id
    }

    #[test]
    fn report_fence_writes_when_the_run_is_unchanged() {
        let (db, _dir) = temp_db();
        let id = report_fence_running_row(&db, "linear:FENCE-OK");
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        db.set_dispatch_report_for_run(&run, "PASS\ngate: x", Some("abc"))
            .unwrap();
        let stored = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(stored.report.as_deref(), Some("PASS\ngate: x"));
        assert_eq!(db.dispatch_report_head(id).unwrap(), Some("abc".into()));
    }

    #[test]
    fn report_fence_refuses_a_republished_run_and_leaves_the_report_unchanged() {
        let (db, _dir) = temp_db();
        let id = report_fence_running_row(&db, "linear:FENCE-REPUB");
        db.set_dispatch_report(id, "old report").unwrap();
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        assert!(db.bind_dispatch_session(id, "sess-new").unwrap());
        let error = db
            .set_dispatch_report_for_run(&run, "stale run report", Some("def"))
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<ReportRunChanged>(),
            Some(&ReportRunChanged { id })
        );
        let stored = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(stored.report.as_deref(), Some("old report"));
        assert_ne!(db.dispatch_report_head(id).unwrap(), Some("def".into()));
    }

    #[test]
    fn report_fence_refuses_a_changed_session_with_the_same_run_gen() {
        let (db, _dir) = temp_db();
        let id = report_fence_running_row(&db, "linear:FENCE-SESSION");
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET session_id='other' WHERE id=?1",
                [id],
            )
            .unwrap();
        let error = db
            .set_dispatch_report_for_run(&run, "PASS\ngate: x", None)
            .unwrap_err();
        assert!(error.downcast_ref::<ReportRunChanged>().is_some());
    }

    #[test]
    fn report_fence_missing_row_keeps_the_existing_message() {
        let (db, _dir) = temp_db();
        let run = crate::issue::DispatchRunRef {
            id: 99_999,
            issue_id: "linear:X".into(),
            session_id: String::new(),
            run_gen: 0,
        };
        let error = db
            .set_dispatch_report_for_run(&run, "PASS\ngate: x", None)
            .unwrap_err();
        assert!(error.to_string().contains("does not exist"), "{error}");
        assert!(error.downcast_ref::<ReportRunChanged>().is_none());
    }

    fn old_done_parent(db: &Db) -> i64 {
        let parent = put_row(db, "linear:PRUNE-RACE", "/wt/parent");
        db.update_dispatch_status(parent, AgentDispatchStatus::Done)
            .unwrap();
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET status_changed_at_ms=0 WHERE id=?1",
                [parent],
            )
            .unwrap();
        parent
    }

    #[test]
    fn admission_race_prune_vs_child_claim_never_orphans() {
        for _ in 0..20 {
            let (db, dir) = temp_db();
            let parent = old_done_parent(&db);
            let child = crate::issue::NewDispatch {
                parent_id: Some(parent),
                ..crate::issue::NewDispatch::new("linear:PRUNE-RACE", "/wt/child", "coder")
            };
            let path = dir.path().join("thegn.db");
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let prune_at = crate::util::now_ms() + 100 * 24 * 60 * 60 * 1000;
            let (claim_result, prune_result) = std::thread::scope(|scope| {
                let claim_path = path.clone();
                let claim_barrier = std::sync::Arc::clone(&barrier);
                let claim_worker = scope.spawn(move || {
                    let other = Db::open_at(&claim_path).unwrap();
                    claim_barrier.wait();
                    other.claim_dispatch_admitted(child, 10, None, None, None)
                });
                let prune_path = path.clone();
                let prune_barrier = std::sync::Arc::clone(&barrier);
                let prune_worker = scope.spawn(move || {
                    let other = Db::open_at(&prune_path).unwrap();
                    prune_barrier.wait();
                    other.prune_terminal_dispatches(prune_at)
                });
                (
                    claim_worker.join().expect("child claim worker must finish"),
                    prune_worker.join().expect("prune worker must finish"),
                )
            });
            assert!(prune_result.is_ok(), "prune failed: {prune_result:?}");

            let claim_succeeded = matches!(&claim_result, Ok(Ok(_)));
            let missing_parent = claim_result.as_ref().err().is_some_and(|error| {
                error
                    .downcast_ref::<ParentDispatchConflict>()
                    .is_some_and(|conflict| conflict.reason == ParentEdgeReason::Missing)
            });
            let parent_present = db.get_dispatch(parent).unwrap().is_some();
            assert_eq!(
                claim_succeeded, parent_present,
                "claim={claim_result:?}; prune={prune_result:?}"
            );
            assert!(
                claim_succeeded || missing_parent,
                "claim must either commit with its parent or refuse a missing parent: {claim_result:?}"
            );
            let dangling: i64 = db
                .conn()
                .query_row(
                    "SELECT count(*) FROM agent_dispatches c
                     WHERE c.parent_id IS NOT NULL
                       AND NOT EXISTS (
                           SELECT 1 FROM agent_dispatches p WHERE p.id=c.parent_id
                       )",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                dangling, 0,
                "prune/claim race created a dangling parent edge"
            );
        }
    }

    #[test]
    fn admission_race_prune_commit_precedes_child_claim_refuses_missing_parent() {
        let (db, dir) = temp_db();
        let parent = old_done_parent(&db);
        let child = crate::issue::NewDispatch {
            parent_id: Some(parent),
            ..crate::issue::NewDispatch::new("linear:PRUNE-RACE", "/wt/child", "coder")
        };
        let path = dir.path().join("thegn.db");
        let prune_at = crate::util::now_ms() + 100 * 24 * 60 * 60 * 1000;
        db.conn().execute_batch("BEGIN IMMEDIATE").unwrap();
        let pruned = std::thread::scope(|scope| {
            let worker_path = path.clone();
            let worker = scope.spawn(move || {
                let other = Db::open_at(&worker_path).unwrap();
                other.prune_terminal_dispatches(prune_at)
            });
            std::thread::sleep(std::time::Duration::from_millis(25));
            db.conn().execute_batch("COMMIT").unwrap();
            worker.join().expect("prune worker must finish")
        })
        .unwrap();
        assert_eq!(pruned, 1);

        let error = db
            .claim_dispatch_admitted(child, 10, None, None, None)
            .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<ParentDispatchConflict>()
                .map(|conflict| conflict.reason.clone()),
            Some(ParentEdgeReason::Missing)
        );
        assert!(db.get_dispatch(parent).unwrap().is_none());
    }

    #[test]
    fn admission_race_child_claim_commit_precedes_prune_keeps_parent() {
        let (db, _dir) = temp_db();
        let parent = old_done_parent(&db);
        let child = crate::issue::NewDispatch {
            parent_id: Some(parent),
            ..crate::issue::NewDispatch::new("linear:PRUNE-RACE", "/wt/child", "coder")
        };
        assert!(
            db.claim_dispatch_admitted(child, 10, None, None, None)
                .unwrap()
                .is_ok()
        );
        assert_eq!(
            db.prune_terminal_dispatches(crate::util::now_ms() + 100 * 24 * 60 * 60 * 1000)
                .unwrap(),
            0
        );
        assert!(db.get_dispatch(parent).unwrap().is_some());
        let dangling: i64 = db
            .conn()
            .query_row(
                "SELECT count(*) FROM agent_dispatches c
                 WHERE c.parent_id IS NOT NULL
                   AND NOT EXISTS (
                       SELECT 1 FROM agent_dispatches p WHERE p.id=c.parent_id
                   )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(dangling, 0);
    }

    #[test]
    fn worktrees_with_active_dispatch_preserves_padded_active_statuses() {
        let db = Db::open_memory().unwrap();
        assert!(put_row(&db, "linear:W-ACTIVE", "/wt/active") > 0);
        assert!(put_row(&db, "linear:W-DONE", "/wt/done") > 0);
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET status='done' WHERE worktree_path='/wt/done'",
                [],
            )
            .unwrap();
        assert!(put_row(&db, "linear:W-PADDED", "/wt/padded") > 0);
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET status=?1 WHERE worktree_path='/wt/padded'",
                ["\trunning\n"],
            )
            .unwrap();
        // A second active row on the same worktree is listed only once.
        assert!(put_row(&db, "linear:W-PADDED-2", "/wt/padded") > 0);
        let mut got = db.worktrees_with_active_dispatch().unwrap();
        got.sort();
        assert_eq!(
            got,
            vec!["/wt/active".to_string(), "/wt/padded".to_string()]
        );
    }

    #[test]
    fn pipeline_issue_spellings_deduplicates_repeated_history_rows() {
        let db = Db::open_memory().unwrap();
        assert!(put_row(&db, "linear:DUP-1", "/wt/dup-1") > 0);
        assert!(put_row(&db, "linear:DUP-1", "/wt/dup-2") > 0);
        assert!(put_row(&db, "DUP-1", "/wt/dup-3") > 0);
        let mut spellings = db.pipeline_issue_spellings().unwrap();
        spellings.sort();
        assert_eq!(
            spellings,
            vec!["DUP-1".to_string(), "linear:DUP-1".to_string()]
        );
    }

    #[test]
    fn claim_reads_issue_spellings_once() {
        let mut db = Db::open_memory().unwrap();
        assert!(put_row(&db, "linear:SCAN-DUMMY", "/wt/scan-dummy") > 0);
        let (baseline_id, baseline_ops) = counted_db_ops(&mut db, |db| {
            db.claim_dispatch_admitted(
                crate::issue::NewDispatch::new("linear:SCAN-0", "/wt/scan-0", "claude"),
                10,
                None,
                None,
                None,
            )
            .unwrap()
            .unwrap()
        });
        assert!(baseline_id > 0);
        db.update_dispatch_status(baseline_id, AgentDispatchStatus::Done)
            .unwrap();
        seed_terminal_history(&db, "SCAN-HISTORY", 300);
        let (spellings, scan_ops) =
            counted_db_ops(&mut db, |db| db.pipeline_issue_spellings().unwrap());
        assert!(spellings.len() > 300);
        let (history_id, history_ops) = counted_db_ops(&mut db, |db| {
            db.claim_dispatch_admitted(
                crate::issue::NewDispatch::new("linear:SCAN-1", "/wt/scan-1", "claude"),
                10,
                None,
                None,
                None,
            )
            .unwrap()
            .unwrap()
        });
        assert!(history_id > 0);
        let delta = history_ops.saturating_sub(baseline_ops);
        assert!(
            delta <= scan_ops + scan_ops / 2,
            "claim must scan the spelling roster once: baseline={baseline_ops}, with-history={history_ops}, scan={scan_ops}"
        );
    }

    #[test]
    fn plain_claim_reads_no_chunk_scopes_and_ignores_unrelated_malformed_snapshots() {
        let mut db = Db::open_memory().unwrap();
        let worktree = "/wt/scope-plain";
        let prepared = admitted_chunk("existing.md", vec!["src/existing.rs".into()], vec![]);
        let mut existing = crate::issue::NewDispatch::new("linear:SCOPE-PLAIN", worktree, "claude");
        existing.chunk_path = Some("existing.md");
        assert!(
            db.claim_dispatch_admitted(existing, 10, None, Some(&prepared), None)
                .unwrap()
                .is_ok()
        );
        let unrelated = put_row(&db, "linear:SCOPE-OTHER", "/wt/scope-other");
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET chunk_path='other.md', chunk_scope=?1 WHERE id=?2",
                rusqlite::params![rusqlite::types::Value::Blob(vec![0xff, 0xfe]), unrelated],
            )
            .unwrap();
        let (plain, reads) = dispatch_columns_read(&mut db, |db| {
            db.claim_dispatch_admitted(
                crate::issue::NewDispatch::new("linear:SCOPE-PLAIN", worktree, "claude"),
                10,
                None,
                None,
                None,
            )
            .unwrap()
            .unwrap()
        });
        assert!(plain > 0);
        assert!(
            !reads.iter().any(|column| column.as_str() == "chunk_scope"),
            "plain claim read chunk_scope: {reads:?}"
        );
        let (admitted, admission_reads) = dispatch_columns_read(&mut db, |db| {
            db.admission_rows("linear:SCOPE-OTHER", "/wt/scope-other")
                .unwrap()
        });
        // Every active row is an admission candidate; only the malformed
        // snapshot must not matter.
        assert_eq!(admitted.len(), 3);
        assert!(admitted.iter().any(|row| row.id == unrelated));
        assert!(
            !admission_reads
                .iter()
                .any(|column| column.as_str() == "chunk_scope"),
            "admission rows read chunk_scope: {admission_reads:?}"
        );
        let prepared = admitted_chunk("second.md", vec!["docs/second.md".into()], vec![]);
        let mut second = crate::issue::NewDispatch::new("linear:SCOPE-PLAIN", worktree, "claude");
        second.chunk_path = Some("second.md");
        assert!(
            db.claim_dispatch_admitted(second, 10, None, Some(&prepared), None)
                .unwrap()
                .is_ok()
        );
    }

    #[test]
    fn chunk_scope_gate_reads_chunk_scopes_in_one_query() {
        let mut db = Db::open_memory().unwrap();
        let worktree = "/wt/scope-batch";
        for index in 0..5 {
            let path = format!("{index}.md");
            let prepared = admitted_chunk(&path, vec![format!("src/{index}.rs")], vec![]);
            let mut new = crate::issue::NewDispatch::new("linear:SCOPE-BATCH", worktree, "claude");
            new.chunk_path = Some(path.as_str());
            assert!(
                db.claim_dispatch_admitted(new, 10, None, Some(&prepared), None)
                    .unwrap()
                    .is_ok()
            );
        }
        let prepared = admitted_chunk("new.md", vec!["src/new.rs".into()], vec![]);
        let mut new = crate::issue::NewDispatch::new("linear:SCOPE-BATCH", worktree, "claude");
        new.chunk_path = Some("new.md");
        let (claimed, reads) = dispatch_columns_read(&mut db, |db| {
            db.claim_dispatch_admitted(new, 10, None, Some(&prepared), None)
                .unwrap()
                .unwrap()
        });
        assert!(claimed > 0);
        let scope_reads = reads
            .iter()
            .filter(|column| column.as_str() == "chunk_scope")
            .count();
        assert!(
            scope_reads <= 2,
            "expected one batched chunk_scope read, got {scope_reads}: {reads:?}"
        );
    }

    #[test]
    fn note_report_and_status_writes_do_not_read_wide_dispatch_columns() {
        let mut db = Db::open_memory().unwrap();
        let id = put_row(&db, "linear:WIDE-READ", "/wt/wide-read");
        let (note_id, note_reads) =
            dispatch_columns_read(&mut db, |db| db.append_dispatch_note(id, "hello").unwrap());
        assert!(note_id > 0);
        assert!(
            !note_reads
                .iter()
                .any(|column| column == "report" || column == "note"),
            "note append reads: {note_reads:?}"
        );

        let (_, report_reads) = dispatch_columns_read(&mut db, |db| {
            db.set_dispatch_report(id, "verdict: ok").unwrap();
        });
        assert!(
            !report_reads.iter().any(|column| column == "report"),
            "report write reads: {report_reads:?}"
        );

        let (_, status_reads) = dispatch_columns_read(&mut db, |db| {
            db.set_dispatch_status_checked(
                id,
                AgentDispatchStatus::Queued,
                AgentDispatchStatus::Running,
                Some("running"),
            )
            .unwrap();
        });
        assert!(
            !status_reads
                .iter()
                .any(|column| column == "report" || column == "note"),
            "status write reads: {status_reads:?}"
        );

        let (stale, stale_reads) = dispatch_columns_read(&mut db, |db| {
            db.set_dispatch_status_checked(
                id,
                AgentDispatchStatus::Queued,
                AgentDispatchStatus::Running,
                None,
            )
            .unwrap_err()
        });
        assert!(matches!(
            stale.downcast_ref::<DispatchTransitionConflict>(),
            Some(DispatchTransitionConflict::Stale { .. })
        ));
        assert!(
            !stale_reads
                .iter()
                .any(|column| column == "report" || column == "note"),
            "stale status read reads: {stale_reads:?}"
        );
    }

    fn plain_row_with_status(db: &Db, issue: &str, status: AgentDispatchStatus) -> i64 {
        let id = db
            .put_agent_dispatch(crate::issue::NewDispatch::new(issue, "/wt/plain", "coder"))
            .unwrap();
        db.update_dispatch_status(id, status).unwrap();
        id
    }

    fn latest_note(db: &Db, id: i64) -> String {
        db.dispatch_notes(id, None, 0)
            .unwrap()
            .last()
            .map(|note| note.text.clone())
            .unwrap_or_default()
    }

    #[test]
    fn plain_admission_supersedes_an_exited_waiting_human_row() {
        let (db, _dir) = temp_db();
        let old = plain_row_with_status(&db, "linear:X-4048", AgentDispatchStatus::Running);
        let run = db.dispatch_run_ref(old).unwrap().unwrap();
        db.stamp_dispatch_exit(&run, Some(1)).unwrap();
        db.update_dispatch_status(old, AgentDispatchStatus::WaitingHuman)
            .unwrap();
        let new = crate::issue::NewDispatch::new("linear:X-4048", "/wt/plain", "coder");
        let admission = db
            .put_plain_dispatch_if_issue_inactive(new, false)
            .unwrap()
            .expect("an exited parked row must not block");
        assert_eq!(admission.superseded, vec![old]);
        assert_eq!(
            db.get_dispatch(old).unwrap().unwrap().status,
            AgentDispatchStatus::Abandoned
        );
        assert_eq!(
            latest_note(&db, old),
            format!("superseded by dispatch {}", admission.id)
        );
    }

    #[test]
    fn plain_admission_still_refuses_a_live_row_without_supersede() {
        let (db, _dir) = temp_db();
        let old = plain_row_with_status(&db, "linear:X-4048", AgentDispatchStatus::Running);
        let new = crate::issue::NewDispatch::new("linear:X-4048", "/wt/plain", "coder");
        assert!(
            db.put_plain_dispatch_if_issue_inactive(new, false)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            db.get_dispatch(old).unwrap().unwrap().status,
            AgentDispatchStatus::Running
        );
    }

    #[test]
    fn plain_admission_supersede_live_abandons_a_running_row() {
        let (db, _dir) = temp_db();
        let old = plain_row_with_status(&db, "linear:X-4048", AgentDispatchStatus::Running);
        let new = crate::issue::NewDispatch::new("linear:X-4048", "/wt/plain", "coder");
        let admission = db
            .put_plain_dispatch_if_issue_inactive(new, true)
            .unwrap()
            .expect("supersede admits over a live row");
        assert_eq!(admission.superseded, vec![old]);
        assert_eq!(
            db.get_dispatch(old).unwrap().unwrap().status,
            AgentDispatchStatus::Abandoned
        );
        assert_eq!(
            latest_note(&db, old),
            format!("superseded by dispatch {}", admission.id)
        );
    }

    #[test]
    fn plain_admission_never_supersedes_a_lead_bound_row() {
        let (db, _dir) = temp_db();
        let old = plain_row_with_status(&db, "linear:X-4048", AgentDispatchStatus::Running);
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET lead_lease='lease-1' WHERE id=?1",
                [old],
            )
            .unwrap();
        let new = crate::issue::NewDispatch::new("linear:X-4048", "/wt/plain", "coder");
        assert!(
            db.put_plain_dispatch_if_issue_inactive(new, true)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            db.get_dispatch(old).unwrap().unwrap().status,
            AgentDispatchStatus::Running
        );
    }
}
