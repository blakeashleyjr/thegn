//! WorktreeAuxStore state — the embedded-SQLite implementation of the [`WorktreeAuxStore`] seam.
//! Sibling `impl` block (via the `conn()` accessor) so the pinned `db.rs`
//! only carries the schema DDL, not these bodies. The DB is a cache; git /
//! the live source is truth. A server backend implements this trait against
//! Postgres for shared, multi-user state.

use crate::attention::MqStatus;
use crate::db::{Db, ForwardRow, MergeQueueRow, PrQueueRow, ShareRow};
use crate::models::ContainerEvent;
use crate::store::{
    MERGE_CLAIM_LOST, MERGE_CLAIM_MAX_LEASE_MS, MERGE_CLAIM_OWNER_HINT_MAX,
    MERGE_QUEUE_EVENTS_PER_WORKTREE, MergeAttemptResult, MergeCandidate, MergeClaim,
    MergeClaimActive, MergeClaimPhase, MergeClaimRequest, MergeClaimView, MergeEnqueueIdentity,
    MergeEnqueueRegistry, MergeFinalOutcome, MergeFinalStatus, MergeOutcomeObservation,
    MergeOutcomeWrite, MergeQueueEvent, MergeRegistryIdentity, MergeRetryOutcome,
    MergeStatusFields, WorktreeAuxStore,
};
use crate::util;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
#[path = "db_merge_outcome_tests.rs"]
mod merge_outcome_tests;

#[cfg(test)]
#[path = "db_merge_status_tests.rs"]
mod merge_status_tests;

#[cfg(test)]
#[path = "db_merge_candidate_tests.rs"]
mod merge_candidate_tests;

#[cfg(test)]
#[path = "db_pr_review_viewed_tests.rs"]
mod pr_review_viewed_tests;

fn ensure_known_merge_status(status: &str) -> Result<()> {
    anyhow::ensure!(
        MqStatus::parse(status).is_some(),
        "unknown merge-queue status {status:?}: not in the canonical MqStatus vocabulary"
    );
    Ok(())
}

fn merge_queue_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MergeQueueRow> {
    Ok(MergeQueueRow {
        worktree: row.get(0)?,
        branch: row.get(1)?,
        target_branch: row.get(2)?,
        status: row.get(3)?,
        queued_at: row.get(4)?,
        updated_at: row.get(5)?,
        result_oid: row.get(6)?,
        conflict_paths: row.get(7)?,
        error_detail: row.get(8)?,
        // NULL (pre-v44 / unregistered worktree) = local / same store.
        location: row.get::<_, Option<String>>(9)?.unwrap_or_default(),
        agent_attempts: row.get::<_, Option<u32>>(10)?.unwrap_or_default(),
        isolated: row.get::<_, bool>(11)?,
    })
}

/// SQLite stores share generations as signed integers; preserve all u64 bits.
fn encode_share_generation(generation: u64) -> i64 {
    generation as i64
}

/// SQLite stores share generations as signed integers; this is a bit cast, not a range check.
pub(crate) fn decode_share_generation(generation: i64) -> u64 {
    generation as u64
}

// Caller holds a read snapshot or a write transaction for both SELECTs.
fn merge_outcome_observation(conn: &Connection, worktree: &str) -> Result<MergeOutcomeObservation> {
    let registry = conn
        .query_row(
            "SELECT branch,repo_path,location FROM worktrees WHERE worktree=?1",
            [worktree],
            |row| {
                Ok(MergeRegistryIdentity {
                    branch: row.get(0)?,
                    repo_path: row.get(1)?,
                    location: row.get(2)?,
                })
            },
        )
        .optional()?;
    let queue = conn
        .query_row(
            "SELECT worktree,branch,target_branch,status,queued_at,updated_at,\
                    result_oid,conflict_paths,error_detail,location,agent_attempts,isolated \
             FROM merge_queue WHERE worktree=?1",
            [worktree],
            |row| Ok((merge_queue_row(row)?, row.get::<_, Option<String>>(9)?)),
        )
        .optional()?;
    let (queue, queue_location) = match queue {
        Some((row, location)) => (Some(row), location),
        None => (None, None),
    };
    Ok(MergeOutcomeObservation {
        worktree: worktree.to_owned(),
        registry,
        queue,
        queue_location,
    })
}

fn merge_location(location: Option<&str>) -> &str {
    match location {
        None | Some("" | "local") => "",
        Some(other) => other,
    }
}

fn validate_merge_outcome(
    observed: &MergeOutcomeObservation,
    outcome: &MergeFinalOutcome<'_>,
) -> Result<()> {
    anyhow::ensure!(
        observed.worktree == outcome.worktree
            && !outcome.worktree.is_empty()
            && !outcome.branch.is_empty()
            && !outcome.repo_root.is_empty()
            && !outcome.target_branch.is_empty(),
        "merge outcome does not match its observed worktree/context"
    );
    if let Some(registry) = &observed.registry {
        anyhow::ensure!(
            registry.branch.as_deref() == Some(outcome.branch)
                && registry.repo_path.as_deref() == Some(outcome.repo_root)
                && merge_location(registry.location.as_deref())
                    == merge_location(Some(outcome.location)),
            "merge outcome does not match its observed registry context"
        );
    }
    if let Some(queue) = &observed.queue {
        anyhow::ensure!(
            queue.branch == outcome.branch
                && merge_location(Some(&queue.location)) == merge_location(Some(outcome.location)),
            "merge outcome does not match its observed queue branch/location"
        );
    }
    anyhow::ensure!(
        observed.registry.is_some()
            || observed.queue.is_some()
            || merge_location(Some(outcome.location)).is_empty(),
        "unregistered merge outcome has no observed remote location"
    );
    anyhow::ensure!(
        match outcome.status {
            MergeFinalStatus::Landed => outcome.result_oid.is_some_and(|oid| !oid.is_empty()),
            _ => outcome.result_oid.is_none(),
        },
        "merge outcome result OID is inconsistent with final status"
    );
    if let Some(provenance) = outcome.provenance {
        anyhow::ensure!(
            outcome.status == MergeFinalStatus::Landed,
            "landed provenance is only valid for a landed merge outcome"
        );
        ensure_landed_provenance_oid(provenance.source_oid, "source")?;
        if let Some(target_base_oid) = provenance.target_base_oid {
            ensure_landed_provenance_oid(target_base_oid, "target base")?;
        }
    }
    Ok(())
}

fn ensure_landed_provenance_oid(oid: &str, label: &str) -> Result<()> {
    anyhow::ensure!(
        (oid.len() == 40 || oid.len() == 64)
            && oid
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase() && byte <= b'f'),
        "landed {label} provenance OID must be 40 or 64 lowercase hexadecimal characters"
    );
    Ok(())
}

#[cfg(test)]
#[path = "db_cleanup_hold_tests.rs"]
mod cleanup_hold_tests;

#[cfg(test)]
#[path = "db_merge_claim_tests.rs"]
mod merge_claim_tests;

#[cfg(test)]
#[path = "db_pr_agent_head_tests.rs"]
mod pr_agent_head_tests;
#[cfg(test)]
#[path = "db_pr_agent_lease_tests.rs"]
mod pr_agent_lease_tests;
#[cfg(test)]
#[path = "db_pr_queue_removal_tests.rs"]
mod pr_queue_removal_tests;

#[cfg(test)]
#[path = "db_pr_agent_reap_tests.rs"]
mod pr_agent_reap_tests;
#[cfg(test)]
#[path = "db_pr_lease_fence_tests.rs"]
mod pr_lease_fence_tests;

#[cfg(test)]
#[path = "db_merge_refusal_tests.rs"]
mod merge_refusal_tests;

static MERGE_CLAIM_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The token is a row ownership identity, not a secret: any database writer can rewrite the row.
fn mint_claim_token() -> String {
    let state = std::collections::hash_map::RandomState::new();
    let counter = MERGE_CLAIM_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let first = state.hash_one((std::process::id(), nanos, counter));
    let second = state.hash_one((counter, nanos, std::process::id()));
    crate::util::hex_lower(Sha256::digest(
        format!("{first}:{second}:{nanos}:{counter}").as_bytes(),
    ))
}

fn valid_claim_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

#[derive(Clone, Copy)]
enum ClaimIdentity {
    Registered,
    UnregisteredLocal,
}

fn validate_claim_request(request: &MergeClaimRequest) -> Result<()> {
    for value in [
        &request.worktree,
        &request.branch,
        &request.repo_root,
        &request.target_branch,
    ] {
        anyhow::ensure!(
            valid_claim_text(value, 4096),
            "invalid merge claim identity"
        );
    }
    anyhow::ensure!(
        request.location.len() <= 4096 && !request.location.chars().any(char::is_control),
        "invalid merge claim location"
    );
    anyhow::ensure!(
        matches!(
            request.expected_status.as_str(),
            "queued"
                | "deferred"
                | "gate_failed"
                | "gate_error"
                | "needs_human"
                | "ready"
                | "agent_blocked"
        ),
        "invalid merge claim status"
    );
    if let Some(hint) = request.owner_hint.as_deref() {
        anyhow::ensure!(
            valid_claim_text(hint, MERGE_CLAIM_OWNER_HINT_MAX),
            "invalid merge claim owner hint"
        );
    }
    Ok(())
}

fn claim_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MergeClaim> {
    let phase: String = row.get(6)?;
    let phase = MergeClaimPhase::parse(&phase).ok_or_else(|| {
        rusqlite::Error::InvalidColumnType(6, "claim_phase".to_owned(), rusqlite::types::Type::Text)
    })?;
    Ok(MergeClaim {
        worktree: row.get(0)?,
        branch: row.get(1)?,
        repo_root: row.get(2)?,
        target_branch: row.get(3)?,
        location: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        generation: row.get(5)?,
        phase,
        lease_until_ms: row.get(7)?,
        owner_hint: row.get(8)?,
        owner_token: row.get(9)?,
    })
}

fn read_claim(tx: &Connection, worktree: &str, repo_root: &str) -> Result<Option<MergeClaim>> {
    Ok(tx
        .query_row(
            "SELECT q.worktree,q.branch,COALESCE(w.repo_path,?2),q.target_branch,q.location,q.claim_generation,\
                q.claim_phase,q.claim_lease_until_ms,q.claim_owner_hint,q.claim_owner \
         FROM merge_queue q LEFT JOIN worktrees w ON w.worktree=q.worktree WHERE q.worktree=?1",
            params![worktree, repo_root],
            claim_from_row,
        )
        .optional()?)
}

fn ensure_unclaimed(conn: &Connection, worktree: &str) -> Result<()> {
    let claimed: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM merge_queue WHERE worktree=?1 AND claim_owner IS NOT NULL)",
        [worktree],
        |row| row.get(0),
    )?;
    if claimed {
        return Err(anyhow::Error::new(MergeClaimActive));
    }
    Ok(())
}

/// Release the claim an EXPIRED drain left on a row that already landed. A landed row has no admissible status, so
/// admission can never recover it; without this the row's bookkeeping is refused for ever. The claim generation is
/// kept (monotonic), so the former owner stays fenced. A live lease, a NULL lease and every non-landed row are untouched.
pub(crate) fn reap_expired_landed_claim(conn: &Connection, worktree: &str) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE merge_queue SET claim_owner=NULL,claim_phase='unclaimed',claim_lease_until_ms=NULL, \
         claim_owner_hint=NULL,claim_launch_nonce=NULL,claim_diagnostic=NULL \
         WHERE worktree=?1 AND status='landed' AND claim_owner IS NOT NULL \
           AND claim_lease_until_ms IS NOT NULL AND claim_lease_until_ms<=?2",
        params![worktree, util::now_ms()],
    )?;
    if changed > 0 {
        tracing::warn!(target: "thegn::db", worktree = %worktree, "released the expired merge claim of a landed row");
    }
    Ok(changed > 0)
}

fn record_merge_event(conn: &Connection, event: &MergeQueueEvent) -> Result<()> {
    conn.execute(
        "INSERT INTO merge_queue_events \
         (worktree,operation,outcome,old_status,new_status,row_updated_at,candidate_oid,result_oid,target_base_oid,actor,at_ms) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![
            event.worktree,
            event.operation,
            event.outcome,
            event.old_status,
            event.new_status,
            event.row_updated_at,
            event.candidate_oid,
            event.result_oid,
            event.target_base_oid,
            event.actor,
            event.at_ms,
        ],
    )?;
    conn.execute(
        "DELETE FROM merge_queue_events WHERE worktree=?1 AND id NOT IN \
         (SELECT id FROM merge_queue_events WHERE worktree=?1 ORDER BY id DESC LIMIT ?2)",
        params![event.worktree, MERGE_QUEUE_EVENTS_PER_WORKTREE as i64],
    )?;
    Ok(())
}

fn write_merge_status_claimed(
    db: &Db,
    claim: &MergeClaim,
    status: &str,
    fields: &MergeStatusFields,
    target_base_oid: Option<&str>,
) -> Result<MergeClaim> {
    ensure_known_merge_status(status)?;
    let error_detail = fields
        .error_detail
        .as_deref()
        .map(crate::log_redact::redact_text);
    anyhow::ensure!(
        status != "landed"
            || fields
                .result_oid
                .as_deref()
                .is_some_and(|oid| !oid.is_empty()),
        "landed merge status requires a nonempty result OID"
    );
    let tx = Transaction::new_unchecked(db.conn(), TransactionBehavior::Immediate)?;
    let now = util::now_ms();
    let prior: Option<(String, i64, Option<String>)> = tx
        .query_row(
            "SELECT status,updated_at,candidate_oid FROM merge_queue \
             WHERE worktree=?1 AND claim_owner=?2 AND claim_generation=?3",
            params![claim.worktree, claim.owner_token, claim.generation],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let (landed_source, landed_base): (Option<String>, Option<&str>) =
        if status == "landed" && target_base_oid.is_some() {
            (
                prior
                    .as_ref()
                    .and_then(|(_, _, candidate)| candidate.clone()),
                target_base_oid,
            )
        } else {
            (None, None)
        };
    let changed = tx.execute(
        "UPDATE merge_queue SET status=?1,updated_at=?2,result_oid=?3,conflict_paths=?4,error_detail=?5, \
         landed_source_oid=?10,landed_target_base_oid=?11,isolated=?12 \
         WHERE worktree=?6 AND claim_owner=?7 AND claim_generation=?8 \
         AND (claim_phase='settled' OR \
              (claim_phase='claimed_no_child' AND claim_lease_until_ms>?9))",
        params![status, util::now(), fields.result_oid, fields.conflict_paths, error_detail,
            claim.worktree, claim.owner_token, claim.generation, now, landed_source, landed_base,
            fields.isolated],
    )?;
    anyhow::ensure!(changed == 1, MERGE_CLAIM_LOST);
    if let Some((old_status, old_updated_at, candidate_oid)) = prior
        && old_status != status
    {
        record_merge_event(
            &tx,
            &MergeQueueEvent {
                worktree: claim.worktree.clone(),
                operation: "drive".into(),
                outcome: "transition".into(),
                old_status,
                new_status: Some(status.to_string()),
                row_updated_at: old_updated_at,
                candidate_oid,
                result_oid: fields.result_oid.clone(),
                target_base_oid: target_base_oid.map(str::to_owned),
                actor: format!("thegn pid {}", std::process::id()),
                at_ms: now,
            },
        )?;
    }
    let updated = read_claim(&tx, &claim.worktree, &claim.repo_root)?
        .ok_or_else(|| anyhow::anyhow!(MERGE_CLAIM_LOST))?;
    tx.commit()?;
    Ok(updated)
}

impl Db {
    /// Mark a PR file as viewed for one worktree, replacing its timestamp.
    pub fn put_pr_file_viewed(
        &self,
        worktree: &str,
        pr_number: u64,
        file_path: &str,
    ) -> Result<()> {
        anyhow::ensure!(
            (1..=i64::MAX as u64).contains(&pr_number),
            "PR number must fit a positive SQLite integer"
        );
        self.conn().execute(
            "INSERT INTO pr_file_views(worktree, pr_number, file_path, viewed_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(worktree, pr_number, file_path)
             DO UPDATE SET viewed_at=excluded.viewed_at",
            params![worktree, pr_number as i64, file_path, util::now()],
        )?;
        Ok(())
    }

    /// List viewed file paths for one worktree and PR in stable path order.
    pub fn get_pr_files_viewed(&self, worktree: &str, pr_number: u64) -> Result<Vec<String>> {
        anyhow::ensure!(
            (1..=i64::MAX as u64).contains(&pr_number),
            "PR number must fit a positive SQLite integer"
        );
        let mut stmt = self.conn().prepare(
            "SELECT file_path FROM pr_file_views
             WHERE worktree=?1 AND pr_number=?2 ORDER BY file_path",
        )?;
        let rows = stmt.query_map(params![worktree, pr_number as i64], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Clear one file's viewed state, or all viewed files for a PR when
    /// `file_path` is `None`.
    pub fn clear_pr_file_viewed(
        &self,
        worktree: &str,
        pr_number: u64,
        file_path: Option<&str>,
    ) -> Result<()> {
        anyhow::ensure!(
            (1..=i64::MAX as u64).contains(&pr_number),
            "PR number must fit a positive SQLite integer"
        );
        if let Some(file_path) = file_path {
            self.conn().execute(
                "DELETE FROM pr_file_views WHERE worktree=?1 AND pr_number=?2 AND file_path=?3",
                params![worktree, pr_number as i64, file_path],
            )?;
        } else {
            self.conn().execute(
                "DELETE FROM pr_file_views WHERE worktree=?1 AND pr_number=?2",
                params![worktree, pr_number as i64],
            )?;
        }
        Ok(())
    }

    /// Read merge queue rows for one exact worktree path.
    pub fn merge_queue_for_worktree(&self, worktree: &str) -> Result<Vec<MergeQueueRow>> {
        let mut statement = self.conn().prepare(
            r#"SELECT worktree,branch,target_branch,status,queued_at,updated_at,
                      result_oid,conflict_paths,error_detail,location,agent_attempts,isolated
               FROM merge_queue WHERE worktree=?1 ORDER BY queued_at"#,
        )?;
        let rows = statement.query_map([worktree], merge_queue_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    fn admit_merge_claim_tx(
        &self,
        request: &MergeClaimRequest,
        token: &str,
        identity: ClaimIdentity,
    ) -> Result<Option<MergeClaim>> {
        self.admit_merge_claim_tx_at(request, token, identity, None)
    }

    fn admit_merge_claim_tx_at(
        &self,
        request: &MergeClaimRequest,
        token: &str,
        identity: ClaimIdentity,
        now: Option<i64>,
    ) -> Result<Option<MergeClaim>> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        // Read the clock only once the write lock is held: a lease can expire
        // while this admission waits behind another writer.
        let now = now.unwrap_or_else(util::now_ms);
        let location = merge_location(Some(&request.location));
        if request.lease_until_ms <= now
            || request.lease_until_ms.saturating_sub(now) > MERGE_CLAIM_MAX_LEASE_MS
        {
            tx.commit()?;
            return Ok(None);
        }
        let identity_matches: bool = match identity {
            ClaimIdentity::Registered => tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM worktrees WHERE worktree=?1 AND branch=?2 \
                   AND COALESCE(repo_path,'')=?3 \
                   AND CASE WHEN COALESCE(location,'') IN ('','local') THEN '' ELSE location END=?4)",
                params![request.worktree, request.branch, request.repo_root, location],
                |row| row.get(0),
            )?,
            ClaimIdentity::UnregisteredLocal => {
                tx.query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM worktrees WHERE worktree=?1)",
                    [&request.worktree],
                    |row| row.get(0),
                )?
            }
        };
        if !identity_matches {
            tx.commit()?;
            return Ok(None);
        }
        let changed = tx.execute(
            "UPDATE merge_queue SET claim_owner=?1,claim_generation=claim_generation+1, \
               claim_phase='claimed_no_child',claim_lease_until_ms=?2,claim_owner_hint=?3, \
               claim_diagnostic=NULL,claim_launch_nonce=NULL WHERE worktree=?4 AND branch=?5 \
               AND target_branch=?6 \
               AND ((claim_phase='unclaimed' AND status=?7) OR \
                    (claim_phase IN ('claimed_no_child','settled') AND claim_lease_until_ms<=?9)) \
               AND CASE WHEN COALESCE(location,'') IN ('','local') THEN '' ELSE location END=?8 \
               AND claim_generation<9223372036854775807",
            params![
                token,
                request.lease_until_ms,
                request.owner_hint,
                request.worktree,
                request.branch,
                request.target_branch,
                request.expected_status,
                location,
                now
            ],
        )?;
        let claim = if changed == 1 {
            read_claim(&tx, &request.worktree, &request.repo_root)?
        } else {
            None
        };
        tx.commit()?;
        Ok(claim)
    }

    /// Enqueue a remotely prepared worktree only while every registry fact
    /// verified before the provider/SSH round trip is still authoritative.
    /// `BEGIN IMMEDIATE` closes the final read/write gap: a concurrent rebind
    /// either wins before this transaction and returns `false`, or waits until
    /// the queue row has captured the verified metadata.
    pub fn enqueue_merge_if_worktree_matches(
        &self,
        worktree: &str,
        branch: &str,
        repo_root: &str,
        location: &str,
        target_branch: &str,
    ) -> Result<bool> {
        self.enqueue_merge_if_worktree_matches_inner(
            worktree,
            branch,
            repo_root,
            location,
            target_branch,
            None,
        )
    }

    /// Remotely enqueue a prepared worktree while atomically validating the
    /// pipeline lane identity and its generation-fenced Lead proof.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_merge_if_worktree_matches_with_lead(
        &self,
        worktree: &str,
        branch: &str,
        repo_root: &str,
        location: &str,
        target_branch: &str,
        issue_id: &str,
        proof: crate::db::LeadProof<'_>,
    ) -> Result<bool> {
        self.enqueue_merge_if_worktree_matches_inner(
            worktree,
            branch,
            repo_root,
            location,
            target_branch,
            Some((issue_id, proof)),
        )
    }

    fn enqueue_merge_if_worktree_matches_inner(
        &self,
        worktree: &str,
        branch: &str,
        repo_root: &str,
        location: &str,
        target_branch: &str,
        lead: Option<(&str, crate::db::LeadProof<'_>)>,
    ) -> Result<bool> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<bool> {
            if let Some((issue_id, proof)) = lead {
                crate::db_dispatch::validate_issue_lead_proof(conn, issue_id, worktree, proof)?;
            }
            let matches: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM worktrees \
                 WHERE worktree=?1 AND COALESCE(branch,'')=?2 \
                   AND COALESCE(repo_path,'')=?3 AND COALESCE(location,'')=?4)",
                params![worktree, branch, repo_root, location],
                |row| row.get(0),
            )?;
            if !matches {
                return Ok(false);
            }
            reap_expired_landed_claim(conn, worktree)?;
            let now = util::now();
            let changed = conn.execute(
                r#"INSERT INTO merge_queue
                     (worktree,branch,target_branch,status,queued_at,updated_at,
                      result_oid,conflict_paths,error_detail,location,branch_ref,candidate_oid,
                      enqueue_common_dir,enqueue_admin_dir,enqueue_root_identity,
                      enqueue_common_identity,enqueue_admin_identity)
                   VALUES(?1,?2,?3,'queued',?4,?4,NULL,NULL,NULL,?5,NULL,NULL,NULL,NULL,NULL,NULL,NULL)
                   ON CONFLICT(worktree) DO UPDATE SET
                     branch=?2, target_branch=?3, status='queued',
                     queued_at=?4, updated_at=?4,
                     result_oid=NULL, conflict_paths=NULL, error_detail=NULL,
                     isolated=0,
                     landed_source_oid=NULL, landed_target_base_oid=NULL,
                     agent_attempts=CASE WHEN merge_queue.status IN
                       ('queued','folding','verifying','agent_running')
                     THEN merge_queue.agent_attempts ELSE 0 END,
                     location=?5, branch_ref=NULL, candidate_oid=NULL,
                     enqueue_common_dir=NULL, enqueue_admin_dir=NULL,
                     enqueue_root_identity=NULL, enqueue_common_identity=NULL,
                     enqueue_admin_identity=NULL
                   WHERE merge_queue.claim_owner IS NULL"#,
                params![worktree, branch, target_branch, now, location],
            )?;
            if changed != 1 {
                return Err(anyhow::Error::new(MergeClaimActive));
            }
            Ok(true)
        })();
        match &result {
            Ok(true) => conn.execute_batch("COMMIT")?,
            _ => conn.execute_batch("ROLLBACK")?,
        }
        result
    }

    fn validate_merge_candidate(branch: &str, candidate: &MergeCandidate) -> Result<()> {
        anyhow::ensure!(
            candidate.branch_ref == format!("refs/heads/{branch}"),
            "invalid merge candidate branch_ref"
        );
        anyhow::ensure!(
            matches!(candidate.candidate_oid.len(), 40 | 64)
                && candidate
                    .candidate_oid
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "invalid merge candidate candidate_oid"
        );
        Ok(())
    }
}

fn enqueue_merge_row(
    db: &Db,
    worktree: &str,
    branch: &str,
    target_branch: &str,
    candidate: Option<&MergeCandidate>,
    identity: Option<&MergeEnqueueIdentity>,
    registry: Option<&MergeEnqueueRegistry>,
) -> Result<()> {
    let now = util::now();
    // The reap, the registry check and the upsert are one enqueue: outside a
    // caller's transaction, hold the write lock across all of them so a refused
    // upsert also undoes the reap and no admission or registry change can slip
    // in between them.
    let base = db.conn();
    let tx = if base.is_autocommit() {
        Some(Transaction::new_unchecked(
            base,
            TransactionBehavior::Immediate,
        )?)
    } else {
        None
    };
    let conn: &Connection = tx.as_deref().unwrap_or(base);
    reap_expired_landed_claim(conn, worktree)?;
    if let Some(registry) = registry {
        let matches: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM worktrees WHERE worktree=?1 AND branch IS ?2 \
             AND repo_path IS ?3 AND location IS ?4)",
            params![
                worktree,
                registry.branch,
                registry.repo_path,
                registry.location
            ],
            |row| row.get(0),
        )?;
        anyhow::ensure!(matches, "worktree registry changed before enqueue write");
    }
    enqueue_merge_row_inner(
        conn,
        worktree,
        branch,
        target_branch,
        candidate,
        identity,
        now,
    )?;
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(())
}

fn enqueue_merge_row_inner(
    conn: &Connection,
    worktree: &str,
    branch: &str,
    target_branch: &str,
    candidate: Option<&MergeCandidate>,
    identity: Option<&MergeEnqueueIdentity>,
    now: i64,
) -> Result<()> {
    let changed = conn.execute(
        r#"INSERT INTO merge_queue
             (worktree,branch,target_branch,status,queued_at,updated_at,
              result_oid,conflict_paths,error_detail,location,branch_ref,candidate_oid,
                      enqueue_common_dir,enqueue_admin_dir,enqueue_root_identity,
                      enqueue_common_identity,enqueue_admin_identity)
           VALUES(?1,?2,?3,'queued',?4,?4,NULL,NULL,NULL,
              (SELECT location FROM worktrees WHERE worktree=?1),?5,?6,?7,?8,?9,?10,?11)
           ON CONFLICT(worktree) DO UPDATE SET
             branch=?2, target_branch=?3, status='queued',
             queued_at=?4, updated_at=?4,
             result_oid=NULL, conflict_paths=NULL, error_detail=NULL,
             isolated=0,
             landed_source_oid=NULL, landed_target_base_oid=NULL,
             agent_attempts=CASE WHEN merge_queue.status IN
                   ('queued','folding','verifying','agent_running')
                 THEN merge_queue.agent_attempts ELSE 0 END,
             location=(SELECT location FROM worktrees WHERE worktree=?1),
             branch_ref=?5, candidate_oid=?6,
             enqueue_common_dir=?7, enqueue_admin_dir=?8,
             enqueue_root_identity=?9, enqueue_common_identity=?10,
             enqueue_admin_identity=?11
           WHERE merge_queue.claim_owner IS NULL"#,
        params![
            worktree,
            branch,
            target_branch,
            now,
            candidate.map(|value| value.branch_ref.as_str()),
            candidate.map(|value| value.candidate_oid.as_str()),
            identity.map(|value| value.common_dir.as_str()),
            identity.map(|value| value.admin_dir.as_str()),
            identity.map(|value| value.worktree_root_identity.as_str()),
            identity.map(|value| value.common_dir_identity.as_str()),
            identity.map(|value| value.admin_dir_identity.as_str())
        ],
    )?;
    if changed != 1 {
        return Err(anyhow::Error::new(MergeClaimActive));
    }
    Ok(())
}

/// Decode a stored typed PR-agent admission refusal.
///
/// The column is diagnostic cache, never authority: a payload this build cannot
/// read (corrupt, truncated, or written by a newer build) reads as no refusal
/// rather than failing the whole queue snapshot.
fn decode_pr_admission_refusal(
    raw: Option<String>,
) -> Option<crate::pr_queue::AgentAdmissionRefusal> {
    let raw = raw?;
    let Ok(refusal) = serde_json::from_str(&raw) else {
        return None;
    };
    Some(refusal)
}

impl WorktreeAuxStore for Db {
    // --- registers (persisted yank registers, v27) ------------------------
    /// Persist a register's value (upsert). The single-char `name` is the
    /// register id; the volatile `+` clipboard register is never stored here.
    fn put_register(&self, name: char, value: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO registers(name,value,updated_at) VALUES(?1,?2,?3)
             ON CONFLICT(name) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
            params![name.to_string(), value.as_bytes(), util::now()],
        )?;
        Ok(())
    }

    /// Delete every persisted register.
    fn clear_registers(&self) -> Result<()> {
        self.conn().execute("DELETE FROM registers", [])?;
        Ok(())
    }

    /// Load every persisted register as `(name, value)` pairs.
    fn all_registers(&self) -> Result<Vec<(char, String)>> {
        let mut stmt = self.conn().prepare("SELECT name, value FROM registers")?;
        let rows = stmt.query_map([], |r| {
            let name: String = r.get(0)?;
            let value: Vec<u8> = r.get(1)?;
            Ok((name, value))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (name, value) = row?;
            if let Some(ch) = name.chars().next() {
                out.push((ch, String::from_utf8_lossy(&value).into_owned()));
            }
        }
        Ok(out)
    }

    fn insert_share_if_absent(
        &self,
        worktree: &str,
        local_port: u16,
        generation: u64,
        provider: &str,
        public_url: Option<&str>,
        state: &str,
    ) -> Result<bool> {
        let changed = self.conn().execute(
            "INSERT INTO shares(worktree,local_port,provider,public_url,state,created_at,generation)
             VALUES(?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(worktree,local_port) DO NOTHING",
            params![
                worktree,
                local_port as i64,
                provider,
                public_url,
                state,
                util::now(),
                encode_share_generation(generation)
            ],
        )?;
        Ok(changed == 1)
    }

    // --- ingress shares (`[share]`; resurrection layer for tunnels) --------
    /// Atomically insert a share reservation or transition the row owned by the same generation.
    /// An existing row owned by another generation retains the canonical key; callers must not
    /// use an upsert to take over a row that another lifecycle may still own.
    fn upsert_share(
        &self,
        worktree: &str,
        local_port: u16,
        generation: u64,
        provider: &str,
        public_url: Option<&str>,
        state: &str,
    ) -> Result<()> {
        let guard = match crate::share::ShareState::parse(state) {
            Some(to) => {
                let all = crate::share::ShareState::ALL
                    .into_iter()
                    .map(|state| format!("'{}'", state.as_str()))
                    .collect::<Vec<_>>()
                    .join(",");
                let allowed = crate::share::ShareState::ALL
                    .into_iter()
                    .filter(|from| from.may_become(to))
                    .map(|state| format!("'{}'", state.as_str()))
                    .collect::<Vec<_>>()
                    .join(",");
                format!(" AND (shares.state NOT IN ({all}) OR shares.state IN ({allowed}))")
            }
            None => String::new(),
        };
        let sql = format!(
            "INSERT INTO shares(worktree,local_port,provider,public_url,state,created_at,generation)
             VALUES(?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(worktree,local_port) DO UPDATE SET
               provider=excluded.provider,
               public_url=excluded.public_url,
               state=excluded.state,
               generation=excluded.generation,
               owner_pid=CASE WHEN shares.generation=excluded.generation THEN shares.owner_pid ELSE NULL END,
               owner_start_ticks=CASE WHEN shares.generation=excluded.generation THEN shares.owner_start_ticks ELSE NULL END
             WHERE shares.generation=excluded.generation{}",
            guard
        );
        let changed = self.conn().execute(
            &sql,
            params![
                worktree,
                local_port as i64,
                provider,
                public_url,
                state,
                util::now(),
                encode_share_generation(generation)
            ],
        )?;
        if changed == 0 {
            return Err(anyhow::Error::new(crate::share::ShareTransitionRefused {
                worktree: worktree.to_string(),
                local_port,
                to: state.to_string(),
            }));
        }
        Ok(())
    }

    fn mark_share_stopping_if_owned(
        &self,
        worktree: &str,
        local_port: u16,
        generation: u64,
        provider: &str,
    ) -> Result<bool> {
        let generation = encode_share_generation(generation);
        let changed = self.conn().execute(
            "INSERT INTO shares(worktree,local_port,provider,public_url,state,created_at,generation)
             VALUES(?1,?2,?3,NULL,'stopping',?4,?5)
             ON CONFLICT(worktree,local_port) DO UPDATE SET state='stopping'
             WHERE shares.generation=excluded.generation",
            params![worktree, local_port as i64, provider, util::now(), generation],
        )?;
        Ok(changed > 0)
    }

    fn mark_share_failed_if_generation(
        &self,
        worktree: &str,
        local_port: u16,
        generation: u64,
    ) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE shares SET state='failed' WHERE worktree=?1 AND local_port=?2 AND generation=?3",
            params![worktree, local_port as i64, encode_share_generation(generation)],
        )?;
        Ok(changed == 1)
    }

    /// All persisted shares, newest first (restore + panel listing).
    fn list_shares(&self) -> Result<Vec<ShareRow>> {
        let mut stmt = self.conn().prepare(
            "SELECT worktree,local_port,provider,public_url,state,created_at,generation,owner_pid,owner_start_ticks \
             FROM shares ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], Self::map_share_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn delete_share_generation(
        &self,
        worktree: &str,
        local_port: u16,
        generation: u64,
    ) -> Result<bool> {
        let changed = self.conn().execute(
            "DELETE FROM shares WHERE worktree=?1 AND local_port=?2 AND generation=?3",
            params![
                worktree,
                local_port as i64,
                encode_share_generation(generation)
            ],
        )?;
        Ok(changed > 0)
    }

    fn rebind_share_generation(
        &self,
        worktree: &str,
        local_port: u16,
        from: u64,
        to: u64,
    ) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE shares SET generation=?4, owner_pid=NULL, owner_start_ticks=NULL WHERE worktree=?1 AND local_port=?2 AND generation=?3",
            params![
                worktree,
                local_port as i64,
                encode_share_generation(from),
                encode_share_generation(to)
            ],
        )?;
        Ok(changed > 0)
    }

    /// Unconditionally remove the share record; reserved for explicit CLI `share stop`.
    fn delete_share(&self, worktree: &str, local_port: u16) -> Result<()> {
        self.conn().execute(
            "DELETE FROM shares WHERE worktree=?1 AND local_port=?2",
            params![worktree, local_port as i64],
        )?;
        Ok(())
    }

    fn set_share_owner(
        &self,
        worktree: &str,
        local_port: u16,
        generation: u64,
        owner: crate::models::ShareOwner,
    ) -> Result<bool> {
        let start_ticks =
            i64::try_from(owner.start_ticks).context("share owner start time out of range")?;
        let changed = self.conn().execute(
            "UPDATE shares SET owner_pid=?4, owner_start_ticks=?5 WHERE worktree=?1 AND local_port=?2 AND generation=?3",
            params![worktree, local_port as i64, encode_share_generation(generation), i64::from(owner.pid), start_ticks],
        )?;
        Ok(changed > 0)
    }

    // --- auto port forwards (`[forward]`; resurrection layer) --------------
    /// Insert or update the forward record for `(worktree, container_port)`.
    fn upsert_forward(
        &self,
        worktree: &str,
        container_port: u16,
        host_port: u16,
        url: &str,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO forwards(worktree,container_port,host_port,url,created_at)
             VALUES(?1,?2,?3,?4,?5)
             ON CONFLICT(worktree,container_port) DO UPDATE SET
               host_port=excluded.host_port,
               url=excluded.url",
            params![
                worktree,
                container_port as i64,
                host_port as i64,
                url,
                util::now()
            ],
        )?;
        Ok(())
    }

    /// All persisted forwards, newest first (restore + panel listing).
    fn list_forwards(&self) -> Result<Vec<ForwardRow>> {
        let mut stmt = self.conn().prepare(
            "SELECT worktree,container_port,host_port,url,created_at \
             FROM forwards ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], Self::map_forward_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Remove the forward record for `(worktree, container_port)`.
    fn delete_forward(&self, worktree: &str, container_port: u16) -> Result<()> {
        self.conn().execute(
            "DELETE FROM forwards WHERE worktree=?1 AND container_port=?2",
            params![worktree, container_port as i64],
        )?;
        Ok(())
    }

    /// Enqueue (or re-enqueue) a worktree branch for the next fold. Re-enqueueing
    /// resets the row to `queued`, clears any prior result/conflict/error and
    /// zeroes `agent_attempts` in the same upsert (only when the existing row is
    /// finished, never for an active queued/folding/verifying/agent_running row,
    /// so a periodic re-add cannot refill an in-flight budget), so a branch that was deferred
    /// and then rebased starts fresh with a full agent budget (same as `merge
    /// retry`). Every caller is a deliberate user/API enqueue; internal outcome
    /// persistence goes through `persist_merge_outcome`, which preserves the
    /// counter. `location` mirrors `worktrees.location` via a correlated subquery;
    /// NULL when the worktree is unregistered is treated as local.
    fn enqueue_merge(&self, worktree: &str, branch: &str, target_branch: &str) -> Result<()> {
        enqueue_merge_row(self, worktree, branch, target_branch, None, None, None)
    }

    fn enqueue_merge_candidate(
        &self,
        worktree: &str,
        branch: &str,
        target_branch: &str,
        candidate: &MergeCandidate,
    ) -> Result<()> {
        Self::validate_merge_candidate(branch, candidate)?;
        enqueue_merge_row(
            self,
            worktree,
            branch,
            target_branch,
            Some(candidate),
            None,
            None,
        )
    }

    fn enqueue_merge_candidate_with_identity(
        &self,
        worktree: &str,
        branch: &str,
        target_branch: &str,
        candidate: &MergeCandidate,
        identity: &MergeEnqueueIdentity,
    ) -> Result<()> {
        Self::validate_merge_candidate(branch, candidate)?;
        anyhow::ensure!(
            valid_claim_text(&identity.common_dir, 4096)
                && valid_claim_text(&identity.admin_dir, 4096),
            "invalid merge enqueue identity"
        );
        enqueue_merge_row(
            self,
            worktree,
            branch,
            target_branch,
            Some(candidate),
            Some(identity),
            None,
        )
    }

    fn enqueue_merge_candidate_with_registry(
        &self,
        worktree: &str,
        branch: &str,
        target_branch: &str,
        candidate: &MergeCandidate,
        identity: &MergeEnqueueIdentity,
        registry: &MergeEnqueueRegistry,
    ) -> Result<()> {
        Self::validate_merge_candidate(branch, candidate)?;
        anyhow::ensure!(
            valid_claim_text(&identity.common_dir, 4096)
                && valid_claim_text(&identity.common_dir_identity, 4096)
                && valid_claim_text(&identity.admin_dir, 4096)
                && valid_claim_text(&identity.admin_dir_identity, 4096)
                && valid_claim_text(&identity.worktree_root_identity, 4096),
            "invalid merge enqueue identity"
        );
        enqueue_merge_row(
            self,
            worktree,
            branch,
            target_branch,
            Some(candidate),
            Some(identity),
            Some(registry),
        )
    }

    fn enqueue_merge_candidate_with_identity_and_lead(
        &self,
        worktree: &str,
        branch: &str,
        target_branch: &str,
        candidate: &MergeCandidate,
        identity: &MergeEnqueueIdentity,
        issue_id: &str,
        proof: crate::db::LeadProof<'_>,
    ) -> Result<()> {
        self.enqueue_merge_candidate_with_identity_and_lead_registry(
            worktree,
            branch,
            target_branch,
            candidate,
            identity,
            &MergeEnqueueRegistry {
                branch: None,
                repo_path: None,
                location: None,
            },
            issue_id,
            proof,
        )
    }

    fn enqueue_merge_candidate_with_identity_and_lead_registry(
        &self,
        worktree: &str,
        branch: &str,
        target_branch: &str,
        candidate: &MergeCandidate,
        identity: &MergeEnqueueIdentity,
        registry: &MergeEnqueueRegistry,
        issue_id: &str,
        proof: crate::db::LeadProof<'_>,
    ) -> Result<()> {
        Self::validate_merge_candidate(branch, candidate)?;
        anyhow::ensure!(
            valid_claim_text(&identity.common_dir, 4096)
                && valid_claim_text(&identity.admin_dir, 4096)
                && valid_claim_text(&identity.common_dir_identity, 4096)
                && valid_claim_text(&identity.admin_dir_identity, 4096)
                && valid_claim_text(&identity.worktree_root_identity, 4096),
            "invalid merge enqueue identity"
        );
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result =
            (|| -> Result<()> {
                reap_expired_landed_claim(conn, worktree)?;
                let registry_matches: bool =
                    if registry.branch.is_none()
                        && registry.repo_path.is_none()
                        && registry.location.is_none()
                    {
                        true
                    } else {
                        conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM worktrees WHERE worktree=?1 AND branch IS ?2 \
                 AND repo_path IS ?3 AND location IS ?4)",
                params![worktree, registry.branch, registry.repo_path, registry.location],
                |row| row.get(0),
            )?
                    };
                anyhow::ensure!(
                    registry_matches,
                    "worktree registry changed before enqueue write"
                );
                crate::db_dispatch::validate_issue_lead_proof(conn, issue_id, worktree, proof)?;
                enqueue_merge_row_inner(
                    conn,
                    worktree,
                    branch,
                    target_branch,
                    Some(candidate),
                    Some(identity),
                    util::now(),
                )
            })();
        match result {
            Ok(()) => conn.execute_batch("COMMIT")?,
            Err(error) => {
                conn.execute_batch("ROLLBACK")?;
                return Err(error);
            }
        }
        Ok(())
    }

    fn merge_enqueue_identity(&self, worktree: &str) -> Result<Option<MergeEnqueueIdentity>> {
        let pair = self
            .conn()
            .query_row(
                "SELECT enqueue_common_dir, enqueue_admin_dir, enqueue_root_identity, \
                        enqueue_common_identity, enqueue_admin_identity \
                 FROM merge_queue WHERE worktree=?1",
                [worktree],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?;
        Ok(pair.and_then(
            |(common_dir, admin_dir, root_identity, common_identity, admin_identity)| match (
                common_dir,
                admin_dir,
                root_identity,
                common_identity,
                admin_identity,
            ) {
                (
                    Some(common_dir),
                    Some(admin_dir),
                    Some(worktree_root_identity),
                    Some(common_dir_identity),
                    Some(admin_dir_identity),
                ) => Some(MergeEnqueueIdentity {
                    common_dir,
                    admin_dir,
                    worktree_root_identity,
                    common_dir_identity,
                    admin_dir_identity,
                }),
                _ => None,
            },
        ))
    }

    fn merge_queue_row_is_legacy(&self, worktree: &str) -> Result<bool> {
        let legacy: bool = self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM merge_queue WHERE worktree=?1 \
             AND (enqueue_common_dir IS NULL OR enqueue_admin_dir IS NULL \
               OR enqueue_root_identity IS NULL OR enqueue_common_identity IS NULL \
               OR enqueue_admin_identity IS NULL))",
            [worktree],
            |row| row.get(0),
        )?;
        Ok(legacy)
    }

    fn merge_candidate(&self, worktree: &str) -> Result<Option<MergeCandidate>> {
        let pair = self
            .conn()
            .query_row(
                "SELECT branch_ref, candidate_oid FROM merge_queue WHERE worktree=?1",
                [worktree],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()?;
        Ok(pair.and_then(
            |(branch_ref, candidate_oid)| match (branch_ref, candidate_oid) {
                (Some(branch_ref), Some(candidate_oid)) => Some(MergeCandidate {
                    branch_ref,
                    candidate_oid,
                }),
                _ => None,
            },
        ))
    }

    fn adopt_merge_candidate(
        &self,
        worktree: &str,
        expected: &MergeCandidate,
        candidate_oid: &str,
    ) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE merge_queue SET candidate_oid=?1, updated_at=?2 \
             WHERE worktree=?3 AND branch_ref=?4 AND candidate_oid=?5 \
             AND status='folding'",
            params![
                candidate_oid,
                util::now(),
                worktree,
                expected.branch_ref,
                expected.candidate_oid
            ],
        )?;
        Ok(changed == 1)
    }

    fn record_merge_candidate_claimed(
        &self,
        claim: &MergeClaim,
        expected: &MergeCandidate,
        candidate_oid: &str,
    ) -> Result<bool> {
        let candidate = MergeCandidate {
            branch_ref: expected.branch_ref.clone(),
            candidate_oid: candidate_oid.to_owned(),
        };
        Self::validate_merge_candidate(&claim.branch, &candidate)?;
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let now = util::now_ms();
        let changed = tx.execute(
            "UPDATE merge_queue SET candidate_oid=?1,updated_at=?2 \
             WHERE worktree=?3 AND branch_ref=?4 AND candidate_oid=?5 \
             AND claim_owner=?6 AND claim_generation=?7 AND claim_phase='claimed_no_child' \
             AND claim_lease_until_ms>?8 AND status='agent_running'",
            params![
                candidate_oid,
                util::now(),
                claim.worktree,
                expected.branch_ref,
                expected.candidate_oid,
                claim.owner_token,
                claim.generation,
                now
            ],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    fn observe_merge_outcome(&self, worktree: &str) -> Result<MergeOutcomeObservation> {
        let tx = self.conn().unchecked_transaction()?;
        let observed = merge_outcome_observation(&tx, worktree)?;
        tx.commit()?;
        Ok(observed)
    }

    fn persist_merge_outcome(
        &self,
        observed: &MergeOutcomeObservation,
        outcome: &MergeFinalOutcome<'_>,
    ) -> Result<MergeOutcomeWrite> {
        validate_merge_outcome(observed, outcome)?;
        let error_detail = outcome.error_detail.map(crate::log_redact::redact_text);
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let has_claim_owner: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('merge_queue') WHERE name = 'claim_owner')",
            [],
            |row| row.get(0),
        )?;
        if has_claim_owner
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM merge_queue WHERE worktree=?1 AND claim_owner IS NOT NULL)",
                [outcome.worktree],
                |row| row.get(0),
            )?
        {
            return Ok(MergeOutcomeWrite::Claimed);
        }
        let current = merge_outcome_observation(&tx, outcome.worktree)?;
        if current.registry != observed.registry {
            return Ok(MergeOutcomeWrite::RegistryChanged);
        }
        if current.queue != observed.queue || current.queue_location != observed.queue_location {
            return Ok(MergeOutcomeWrite::QueueChanged);
        }
        // A repeated manual land is deliberately idempotent.  Once a row is
        // landed, its result identity and updated_at are part of the sweep's
        // grace-period record; refreshing either would move the clock and could
        // keep a worktree alive forever.  Other final statuses retain the
        // queue driver's existing transition behavior.
        if outcome.status == MergeFinalStatus::Landed
            && current
                .queue
                .as_ref()
                .is_some_and(|row| row.status == "landed")
        {
            tx.commit()?;
            return Ok(MergeOutcomeWrite::Written);
        }
        // Mirror the observed registry's exact location representation, or the
        // observed queue's when unregistered. Never canonicalize a remote descriptor.
        let location = observed
            .registry
            .as_ref()
            .map(|registry| registry.location.as_deref())
            .unwrap_or(observed.queue_location.as_deref());
        let has_current_events: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('merge_queue_events') WHERE name = 'target_base_oid')",
            [],
            |row| row.get(0),
        )?;
        let records_event = has_current_events
            && current
                .queue
                .as_ref()
                .is_none_or(|row| row.status != outcome.status.as_str());
        let candidate_oid = if records_event {
            if let Some(provenance) = outcome.provenance {
                Some(provenance.source_oid.to_owned())
            } else {
                tx.query_row(
                    "SELECT candidate_oid FROM merge_queue WHERE worktree=?1",
                    [outcome.worktree],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
            }
        } else {
            None
        };
        let landed_source_oid = outcome.provenance.map(|provenance| provenance.source_oid);
        let landed_target_base_oid = outcome
            .provenance
            .and_then(|provenance| provenance.target_base_oid);
        let changed = if has_current_events {
            let upsert = if has_claim_owner {
                "INSERT INTO merge_queue \
                    (worktree,branch,target_branch,status,queued_at,updated_at,\
                     result_oid,conflict_paths,landed_source_oid,landed_target_base_oid,\
                     error_detail,location,agent_attempts,isolated) \
                 VALUES(?1,?2,?3,?4,?5,?5,?6,?7,?8,?9,?10,?11,0,?12) \
                 ON CONFLICT(worktree) DO UPDATE SET \
                    branch=excluded.branch,target_branch=excluded.target_branch,\
                    status=excluded.status,updated_at=excluded.updated_at,\
                    result_oid=excluded.result_oid,conflict_paths=excluded.conflict_paths,\
                    landed_source_oid=excluded.landed_source_oid,\
                    landed_target_base_oid=excluded.landed_target_base_oid,\
                    error_detail=excluded.error_detail,location=excluded.location,\
                    isolated=excluded.isolated \
                 WHERE merge_queue.claim_owner IS NULL"
            } else {
                "INSERT INTO merge_queue \
                    (worktree,branch,target_branch,status,queued_at,updated_at,\
                     result_oid,conflict_paths,landed_source_oid,landed_target_base_oid,\
                     error_detail,location,agent_attempts,isolated) \
                 VALUES(?1,?2,?3,?4,?5,?5,?6,?7,?8,?9,?10,?11,0,?12) \
                 ON CONFLICT(worktree) DO UPDATE SET \
                    branch=excluded.branch,target_branch=excluded.target_branch,\
                    status=excluded.status,updated_at=excluded.updated_at,\
                    result_oid=excluded.result_oid,conflict_paths=excluded.conflict_paths,\
                    landed_source_oid=excluded.landed_source_oid,\
                    landed_target_base_oid=excluded.landed_target_base_oid,\
                    error_detail=excluded.error_detail,location=excluded.location,\
                    isolated=excluded.isolated"
            };
            tx.execute(
                upsert,
                params![
                    outcome.worktree,
                    outcome.branch,
                    outcome.target_branch,
                    outcome.status.as_str(),
                    util::now(),
                    outcome.result_oid,
                    outcome.conflict_paths,
                    landed_source_oid,
                    landed_target_base_oid,
                    error_detail,
                    location,
                    outcome.isolated,
                ],
            )?
        } else {
            let upsert = if has_claim_owner {
                "INSERT INTO merge_queue \
                    (worktree,branch,target_branch,status,queued_at,updated_at,\
                     result_oid,conflict_paths,error_detail,location,agent_attempts,isolated) \
                 VALUES(?1,?2,?3,?4,?5,?5,?6,?7,?8,?9,0,?10) \
                 ON CONFLICT(worktree) DO UPDATE SET \
                    branch=excluded.branch,target_branch=excluded.target_branch,\
                    status=excluded.status,updated_at=excluded.updated_at,\
                    result_oid=excluded.result_oid,conflict_paths=excluded.conflict_paths,\
                    landed_source_oid=NULL,landed_target_base_oid=NULL,\
                    error_detail=excluded.error_detail,location=excluded.location,\
                    isolated=excluded.isolated \
                 WHERE merge_queue.claim_owner IS NULL"
            } else {
                "INSERT INTO merge_queue \
                    (worktree,branch,target_branch,status,queued_at,updated_at,\
                     result_oid,conflict_paths,error_detail,location,agent_attempts,isolated) \
                 VALUES(?1,?2,?3,?4,?5,?5,?6,?7,?8,?9,0,?10) \
                 ON CONFLICT(worktree) DO UPDATE SET \
                    branch=excluded.branch,target_branch=excluded.target_branch,\
                    status=excluded.status,updated_at=excluded.updated_at,\
                    result_oid=excluded.result_oid,conflict_paths=excluded.conflict_paths,\
                    landed_source_oid=NULL,landed_target_base_oid=NULL,\
                    error_detail=excluded.error_detail,location=excluded.location,\
                    isolated=excluded.isolated"
            };
            tx.execute(
                upsert,
                params![
                    outcome.worktree,
                    outcome.branch,
                    outcome.target_branch,
                    outcome.status.as_str(),
                    util::now(),
                    outcome.result_oid,
                    outcome.conflict_paths,
                    error_detail,
                    location,
                    outcome.isolated,
                ],
            )?
        };
        if has_claim_owner && changed == 0 {
            return Ok(MergeOutcomeWrite::Claimed);
        }
        if records_event {
            let prior = current.queue.as_ref();
            record_merge_event(
                &tx,
                &MergeQueueEvent {
                    worktree: outcome.worktree.to_owned(),
                    operation: outcome.operation.as_str().into(),
                    outcome: if prior.is_some() {
                        "transition"
                    } else {
                        "created"
                    }
                    .into(),
                    old_status: prior.map_or_else(String::new, |row| row.status.clone()),
                    new_status: Some(outcome.status.as_str().into()),
                    row_updated_at: prior.map_or(0, |row| row.updated_at),
                    candidate_oid,
                    result_oid: outcome.result_oid.map(str::to_owned),
                    target_base_oid: outcome
                        .provenance
                        .and_then(|provenance| provenance.target_base_oid)
                        .map(str::to_owned),
                    actor: format!("thegn pid {}", std::process::id()),
                    at_ms: util::now_ms(),
                },
            )?;
        }
        tx.commit()?;
        Ok(MergeOutcomeWrite::Written)
    }

    /// Replace every nullable outcome field; `None` clears it to SQL NULL.
    /// Missing rows fail rather than pretending the transition was persisted.
    fn replace_merge_status(
        &self,
        worktree: &str,
        status: &str,
        fields: &MergeStatusFields,
    ) -> Result<()> {
        ensure_known_merge_status(status)?;
        let error_detail = fields
            .error_detail
            .as_deref()
            .map(crate::log_redact::redact_text);
        anyhow::ensure!(
            status != "landed"
                || fields
                    .result_oid
                    .as_deref()
                    .is_some_and(|oid| !oid.is_empty()),
            "landed merge status requires a nonempty result OID"
        );
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE merge_queue SET status=?2, updated_at=?3, result_oid=?4, \
             conflict_paths=?5, error_detail=?6, isolated=?7, landed_source_oid=NULL, \
             landed_target_base_oid=NULL WHERE worktree=?1 AND claim_owner IS NULL",
            params![
                worktree,
                status,
                util::now(),
                fields.result_oid,
                fields.conflict_paths,
                error_detail,
                fields.isolated
            ],
        )?;
        if changed == 0 {
            ensure_unclaimed(&tx, worktree)?;
        }
        anyhow::ensure!(
            changed == 1,
            "merge status replacement requires one existing row"
        );
        tx.commit()?;
        Ok(())
    }

    /// Update a queued worktree's status and (optionally) its result oid,
    /// conflicted paths (newline-joined), and error detail. Passing `None` leaves
    /// the corresponding column unchanged.
    fn update_merge_status(
        &self,
        worktree: &str,
        status: &str,
        result_oid: Option<&str>,
        conflict_paths: Option<&str>,
        error_detail: Option<&str>,
    ) -> Result<()> {
        ensure_known_merge_status(status)?;
        let error_detail = error_detail.map(crate::log_redact::redact_text);
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        if status == "landed" {
            anyhow::ensure!(
                result_oid.is_none_or(|oid| !oid.is_empty()),
                "landed merge status requires a nonempty result OID"
            );
            // `result_oid` is nullable, so read it as `Option<String>`: `.optional()`
            // only absorbs a MISSING ROW, and `row.get::<_, String>` on a NULL
            // column is a hard rusqlite type error. Reading it as non-optional
            // panicked on precisely the rows this guard exists for — a landed row
            // whose OID is NULL (THE-687).
            let existing: Option<String> = tx
                .query_row(
                    "SELECT result_oid FROM merge_queue WHERE worktree=?1",
                    params![worktree],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            anyhow::ensure!(
                result_oid
                    .or(existing.as_deref())
                    .is_some_and(|oid| !oid.is_empty()),
                "landed merge status requires a nonempty result OID"
            );
        }
        let changed = tx.execute(
            r#"UPDATE merge_queue SET
                 status=?2, updated_at=?3,
                 result_oid=COALESCE(?4, result_oid),
                 isolated=0,
                 landed_source_oid=CASE WHEN ?2='landed' THEN landed_source_oid ELSE NULL END,
                 landed_target_base_oid=CASE WHEN ?2='landed' THEN landed_target_base_oid ELSE NULL END,
                 conflict_paths=COALESCE(?5, conflict_paths),
                 error_detail=COALESCE(?6, error_detail)
               WHERE worktree=?1 AND claim_owner IS NULL"#,
            params![
                worktree,
                status,
                util::now(),
                result_oid,
                conflict_paths,
                error_detail
            ],
        )?;
        if changed == 0 {
            ensure_unclaimed(&tx, worktree)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn backfill_landed_result_oid(
        &self,
        expected: &MergeQueueRow,
        result_oid: &str,
    ) -> Result<bool> {
        anyhow::ensure!(!result_oid.is_empty(), "landed result OID cannot be empty");
        anyhow::ensure!(
            expected.status == "landed" && expected.result_oid.as_deref().is_none_or(str::is_empty),
            "backfill requires a landed row with a missing result OID"
        );
        let changed = self.conn().execute(
            "UPDATE merge_queue SET result_oid=?1 \
             WHERE worktree=?2 AND branch=?3 AND target_branch=?4 \
               AND status='landed' AND updated_at=?5 \
               AND (result_oid IS NULL OR result_oid='')",
            params![
                result_oid,
                expected.worktree,
                expected.branch,
                expected.target_branch,
                expected.updated_at,
            ],
        )?;
        Ok(changed == 1)
    }

    fn set_merge_target(&self, worktree: &str, target_branch: &str) -> Result<()> {
        let conn = self.conn();
        let changed = conn.execute(
            r#"UPDATE merge_queue SET target_branch=?2, updated_at=?3
               WHERE worktree=?1 AND claim_owner IS NULL"#,
            params![worktree, target_branch, util::now()],
        )?;
        if changed == 0 {
            ensure_unclaimed(conn, worktree)?;
        }
        Ok(())
    }

    fn set_merge_agent_attempts(&self, worktree: &str, attempts: u32) -> Result<()> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE merge_queue SET agent_attempts=?2, updated_at=?3 WHERE worktree=?1 AND claim_owner IS NULL",
            params![worktree, attempts, util::now()],
        )?;
        if changed == 0 {
            ensure_unclaimed(conn, worktree)?;
        }
        Ok(())
    }

    fn retry_held_merge_entry(&self, worktree: &str) -> Result<MergeRetryOutcome> {
        let base = self.conn();
        let tx = if base.is_autocommit() {
            Some(Transaction::new_unchecked(
                base,
                TransactionBehavior::Immediate,
            )?)
        } else {
            None
        };
        let conn: &Connection = tx.as_deref().unwrap_or(base);
        let row: Option<MergeRowSnapshot> = conn
            .query_row(
                "SELECT status, claim_owner, updated_at, candidate_oid, result_oid \
                 FROM merge_queue WHERE worktree=?1",
                [worktree],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((status, claim_owner, updated_at, candidate_oid, result_oid)) = row else {
            if let Some(tx) = tx {
                tx.commit()?;
            }
            return Ok(MergeRetryOutcome::NotQueued);
        };
        if claim_owner.is_some() {
            record_merge_event(
                conn,
                &MergeQueueEvent {
                    worktree: worktree.to_string(),
                    operation: "retry".into(),
                    outcome: "claimed".into(),
                    old_status: status,
                    new_status: None,
                    row_updated_at: updated_at,
                    candidate_oid,
                    result_oid,
                    target_base_oid: None,
                    actor: format!("thegn pid {}", std::process::id()),
                    at_ms: util::now_ms(),
                },
            )?;
            if let Some(tx) = tx {
                tx.commit()?;
            }
            return Ok(MergeRetryOutcome::Claimed);
        }
        if !MqStatus::parse(&status).is_some_and(MqStatus::is_held) {
            record_merge_event(
                conn,
                &MergeQueueEvent {
                    worktree: worktree.to_string(),
                    operation: "retry".into(),
                    outcome: "not_retryable".into(),
                    old_status: status.clone(),
                    new_status: None,
                    row_updated_at: updated_at,
                    candidate_oid,
                    result_oid,
                    target_base_oid: None,
                    actor: format!("thegn pid {}", std::process::id()),
                    at_ms: util::now_ms(),
                },
            )?;
            if let Some(tx) = tx {
                tx.commit()?;
            }
            return Ok(MergeRetryOutcome::NotRetryable { status });
        }

        let held = MqStatus::ALL
            .iter()
            .filter(|status| status.is_held())
            .map(|status| format!("'{}'", status.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "UPDATE merge_queue SET status='queued', agent_attempts=0, isolated=0, updated_at=?2, \
             result_oid=NULL, conflict_paths=NULL, error_detail=NULL, \
             landed_source_oid=NULL, landed_target_base_oid=NULL \
             WHERE worktree=?1 AND claim_owner IS NULL AND status IN ({held})"
        );
        let changed = conn.execute(&sql, params![worktree, util::now()])?;
        let outcome = if changed == 1 {
            MergeRetryOutcome::Rearmed
        } else {
            MergeRetryOutcome::NotRetryable {
                status: status.clone(),
            }
        };
        record_merge_event(
            conn,
            &MergeQueueEvent {
                worktree: worktree.to_string(),
                operation: "retry".into(),
                outcome: if changed == 1 {
                    "rearmed"
                } else {
                    "not_retryable"
                }
                .into(),
                old_status: status,
                new_status: (changed == 1).then(|| "queued".into()),
                row_updated_at: updated_at,
                candidate_oid,
                result_oid,
                target_base_oid: None,
                actor: format!("thegn pid {}", std::process::id()),
                at_ms: util::now_ms(),
            },
        )?;
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(outcome)
    }

    fn retry_held_merge_entry_if_matches(
        &self,
        expected: &MergeQueueRow,
    ) -> Result<MergeRetryOutcome> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let saved: Option<(MergeQueueRow, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT worktree,branch,target_branch,status,queued_at,updated_at,\
                        result_oid,conflict_paths,error_detail,location,agent_attempts,isolated,\
                        claim_owner,candidate_oid \
                 FROM merge_queue WHERE worktree=?1",
                [&expected.worktree],
                |row| Ok((merge_queue_row(row)?, row.get(12)?, row.get(13)?)),
            )
            .optional()?;
        let Some((saved, claim_owner, candidate_oid)) = saved else {
            tx.commit()?;
            return Ok(MergeRetryOutcome::NotQueued);
        };
        if &saved != expected {
            tx.commit()?;
            return Ok(MergeRetryOutcome::Stale);
        }
        if claim_owner.is_some() {
            tx.commit()?;
            return Ok(MergeRetryOutcome::Claimed);
        }
        if !MqStatus::parse(&saved.status).is_some_and(MqStatus::is_held) {
            let status = saved.status;
            tx.commit()?;
            return Ok(MergeRetryOutcome::NotRetryable { status });
        }
        if saved.target_branch.trim().is_empty() {
            tx.commit()?;
            return Ok(MergeRetryOutcome::MissingTarget);
        }

        let changed = tx.execute(
            "UPDATE merge_queue SET status='queued', agent_attempts=0, isolated=0, updated_at=?2, \
             result_oid=NULL, conflict_paths=NULL, error_detail=NULL, \
             landed_source_oid=NULL, landed_target_base_oid=NULL \
             WHERE worktree=?1 AND branch=?3 AND target_branch=?4 AND status=?5 \
               AND queued_at=?6 AND updated_at=?7 AND claim_owner IS NULL",
            params![
                expected.worktree,
                util::now(),
                expected.branch,
                expected.target_branch,
                expected.status,
                expected.queued_at,
                expected.updated_at,
            ],
        )?;
        if changed != 1 {
            tx.commit()?;
            return Ok(MergeRetryOutcome::Stale);
        }
        record_merge_event(
            &tx,
            &MergeQueueEvent {
                worktree: expected.worktree.clone(),
                operation: "retry".into(),
                outcome: "rearmed".into(),
                old_status: expected.status.clone(),
                new_status: Some("queued".into()),
                row_updated_at: expected.updated_at,
                candidate_oid,
                result_oid: expected.result_oid.clone(),
                target_base_oid: None,
                actor: format!("thegn pid {}", std::process::id()),
                at_ms: util::now_ms(),
            },
        )?;
        tx.commit()?;
        Ok(MergeRetryOutcome::Rearmed)
    }

    /// Drop a worktree's merge-queue row (e.g. after a clean land is recorded
    /// elsewhere, or the worktree is removed). When called inside a caller's
    /// transaction, the row deletion and event join it and commit or roll back together.
    fn remove_merge_entry(&self, worktree: &str) -> Result<()> {
        self.remove_merge_entry_as(worktree, &format!("thegn pid {}", std::process::id()))
    }

    fn remove_merge_entry_as(&self, worktree: &str, actor: &str) -> Result<()> {
        let base = self.conn();
        let tx = if base.is_autocommit() {
            Some(Transaction::new_unchecked(
                base,
                TransactionBehavior::Immediate,
            )?)
        } else {
            None
        };
        let conn: &Connection = tx.as_deref().unwrap_or(base);
        reap_expired_landed_claim(conn, worktree)?;
        let row: Option<MergeRowSnapshot> = conn
            .query_row(
                "SELECT status, claim_owner, updated_at, candidate_oid, result_oid \
                 FROM merge_queue WHERE worktree=?1",
                [worktree],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((status, claim_owner, updated_at, candidate_oid, result_oid)) = row else {
            if let Some(tx) = tx {
                tx.commit()?;
            }
            return Ok(());
        };
        let event = MergeQueueEvent {
            worktree: worktree.to_string(),
            operation: "remove".into(),
            outcome: if claim_owner.is_some() {
                "claimed"
            } else {
                "deleted"
            }
            .into(),
            old_status: status,
            new_status: None,
            row_updated_at: updated_at,
            candidate_oid,
            result_oid,
            target_base_oid: None,
            actor: actor.to_string(),
            at_ms: util::now_ms(),
        };
        if claim_owner.is_some() {
            record_merge_event(conn, &event)?;
            if let Some(tx) = tx {
                tx.commit()?;
            }
            return Err(anyhow::Error::new(MergeClaimActive));
        }
        conn.execute("DELETE FROM merge_queue WHERE worktree=?1", [worktree])?;
        record_merge_event(conn, &event)?;
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(())
    }

    fn merge_queue_events(&self, worktree: &str, limit: usize) -> Result<Vec<MergeQueueEvent>> {
        let mut statement = self.conn().prepare(
            "SELECT worktree,operation,outcome,old_status,new_status,row_updated_at,\
                    candidate_oid,result_oid,target_base_oid,actor,at_ms \
             FROM merge_queue_events WHERE worktree=?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let events = statement
            .query_map(params![worktree, limit as i64], |row| {
                Ok(MergeQueueEvent {
                    worktree: row.get(0)?,
                    operation: row.get(1)?,
                    outcome: row.get(2)?,
                    old_status: row.get(3)?,
                    new_status: row.get(4)?,
                    row_updated_at: row.get(5)?,
                    candidate_oid: row.get(6)?,
                    result_oid: row.get(7)?,
                    target_base_oid: row.get(8)?,
                    actor: row.get(9)?,
                    at_ms: row.get(10)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(events)
    }

    fn record_merge_refusal(&self, worktree: &str, operation: &str, outcome: &str) -> Result<bool> {
        let base = self.conn();
        let tx = if base.is_autocommit() {
            Some(Transaction::new_unchecked(
                base,
                TransactionBehavior::Immediate,
            )?)
        } else {
            None
        };
        let conn: &Connection = tx.as_deref().unwrap_or(base);
        let has_current_events: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('merge_queue_events') WHERE name = 'target_base_oid')",
            [],
            |row| row.get(0),
        )?;
        if !has_current_events {
            if let Some(tx) = tx {
                tx.commit()?;
            }
            return Ok(false);
        }
        let row: Option<(String, i64, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT status, updated_at, candidate_oid, result_oid \
                 FROM merge_queue WHERE worktree=?1",
                [worktree],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((status, updated_at, candidate_oid, result_oid)) = row else {
            if let Some(tx) = tx {
                tx.commit()?;
            }
            return Ok(false);
        };
        record_merge_event(
            conn,
            &MergeQueueEvent {
                worktree: worktree.to_owned(),
                operation: operation.to_owned(),
                outcome: outcome.to_owned(),
                old_status: status,
                new_status: None,
                row_updated_at: updated_at,
                candidate_oid,
                result_oid,
                target_base_oid: None,
                actor: format!("thegn pid {}", std::process::id()),
                at_ms: util::now_ms(),
            },
        )?;
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(true)
    }

    fn hold_merge_cleanup(&self, row: &MergeQueueRow) -> Result<bool> {
        use crate::merge_sweep::CleanupHold;
        if row.status != "landed"
            || row.result_oid.as_deref().is_none_or(str::is_empty)
            || CleanupHold::from_detail(row.error_detail.as_deref()).is_some()
        {
            return Ok(false);
        }
        let changed = self.conn().execute(
            "UPDATE merge_queue SET error_detail=?12 WHERE worktree=?1 AND branch=?2 AND target_branch=?3 AND status=?4 AND queued_at=?5 AND updated_at=?6 AND result_oid IS ?7 AND conflict_paths IS ?8 AND error_detail IS ?9 AND COALESCE(location,'')=?10 AND COALESCE(agent_attempts,0)=?11",
            params![row.worktree, row.branch, row.target_branch, row.status, row.queued_at, row.updated_at,
                row.result_oid, row.conflict_paths, row.error_detail, row.location, row.agent_attempts,
                CleanupHold::BranchRetained.marker()],
        )?;
        Ok(changed == 1)
    }

    fn defer_merge_cleanup(
        &self,
        row: &MergeQueueRow,
        retry: crate::merge_sweep::CleanupRetry,
    ) -> Result<bool> {
        use crate::merge_sweep::CleanupHold;
        let missing_identity_repair = row.result_oid.as_deref().is_none_or(str::is_empty)
            && matches!(retry.class_id.as_deref(), Some("identity" | "database"));
        if row.status != "landed"
            || (row.result_oid.as_deref().is_none_or(str::is_empty) && !missing_identity_repair)
            || CleanupHold::from_detail(row.error_detail.as_deref()).is_some()
        {
            return Ok(false);
        }
        let changed = self.conn().execute(
            "UPDATE merge_queue SET error_detail=?12 WHERE worktree=?1 AND branch=?2 AND target_branch=?3 AND status=?4 AND queued_at=?5 AND updated_at=?6 AND result_oid IS ?7 AND conflict_paths IS ?8 AND error_detail IS ?9 AND COALESCE(location,'')=?10 AND COALESCE(agent_attempts,0)=?11",
            params![row.worktree, row.branch, row.target_branch, row.status, row.queued_at, row.updated_at,
                row.result_oid, row.conflict_paths, row.error_detail, row.location, row.agent_attempts,
                retry.marker()],
        )?;
        Ok(changed == 1)
    }

    /// The whole queue, oldest-queued first (the fold order + UI feed).
    fn list_merge_queue(&self) -> Result<Vec<MergeQueueRow>> {
        let mut stmt = self.conn().prepare(
            r#"SELECT worktree,branch,target_branch,status,queued_at,updated_at,
                      result_oid,conflict_paths,error_detail,location,agent_attempts,isolated
               FROM merge_queue ORDER BY queued_at"#,
        )?;
        let rows = stmt.query_map([], merge_queue_row)?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row?);
        }
        Ok(v)
    }

    fn list_merge_queue_with_enqueue_identity(
        &self,
    ) -> Result<Vec<(MergeQueueRow, Option<MergeEnqueueIdentity>)>> {
        let mut stmt = self.conn().prepare(
            r#"SELECT worktree,branch,target_branch,status,queued_at,updated_at,
                      result_oid,conflict_paths,error_detail,location,agent_attempts,isolated,
                      enqueue_common_dir,enqueue_admin_dir,enqueue_root_identity,
                      enqueue_common_identity,enqueue_admin_identity
               FROM merge_queue ORDER BY queued_at"#,
        )?;
        let rows = stmt.query_map([], |row| {
            let queue_row = merge_queue_row(row)?;
            let identity = match (
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<String>>(13)?,
                row.get::<_, Option<String>>(14)?,
                row.get::<_, Option<String>>(15)?,
                row.get::<_, Option<String>>(16)?,
            ) {
                (
                    Some(common_dir),
                    Some(admin_dir),
                    Some(worktree_root_identity),
                    Some(common_dir_identity),
                    Some(admin_dir_identity),
                ) => Some(MergeEnqueueIdentity {
                    common_dir,
                    common_dir_identity,
                    admin_dir,
                    admin_dir_identity,
                    worktree_root_identity,
                }),
                _ => None,
            };
            Ok((queue_row, identity))
        })?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row?);
        }
        Ok(v)
    }

    fn admit_merge_claim(&self, request: &MergeClaimRequest) -> Result<Option<MergeClaim>> {
        validate_claim_request(request)?;
        let token = mint_claim_token();
        self.admit_merge_claim_tx(request, &token, ClaimIdentity::Registered)
    }

    fn admit_unregistered_local_merge_claim(
        &self,
        request: &MergeClaimRequest,
    ) -> Result<Option<MergeClaim>> {
        validate_claim_request(request)?;
        anyhow::ensure!(
            merge_location(Some(&request.location)).is_empty(),
            "unregistered merge claim requires a local row"
        );
        let token = mint_claim_token();
        self.admit_merge_claim_tx(request, &token, ClaimIdentity::UnregisteredLocal)
    }

    fn observe_merge_claim(&self, worktree: &str) -> Result<Option<MergeClaimView>> {
        Ok(self.conn().query_row(
            "SELECT worktree,claim_generation,claim_phase,claim_lease_until_ms,claim_owner_hint \
             FROM merge_queue WHERE worktree=?1",
            [worktree],
            |row| Ok(MergeClaimView {
                worktree: row.get(0)?, generation: row.get(1)?, phase: row.get(2)?,
                lease_until_ms: row.get(3)?, owner_hint: row.get(4)?,
            }),
        ).optional()?)
    }

    fn renew_merge_claim(&self, claim: &MergeClaim, lease_until_ms: i64) -> Result<MergeClaim> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let now = util::now_ms();
        anyhow::ensure!(
            lease_until_ms > now && lease_until_ms.saturating_sub(now) <= MERGE_CLAIM_MAX_LEASE_MS,
            "invalid merge claim lease"
        );
        let changed = tx.execute(
            "UPDATE merge_queue SET claim_lease_until_ms=?1 WHERE worktree=?2 AND claim_owner=?3 \
             AND claim_generation=?4 AND claim_phase='claimed_no_child' AND claim_lease_until_ms>?5",
            params![lease_until_ms, claim.worktree, claim.owner_token, claim.generation, now],
        )?;
        anyhow::ensure!(changed == 1, MERGE_CLAIM_LOST);
        let mut renewed = read_claim(&tx, &claim.worktree, &claim.repo_root)?
            .ok_or_else(|| anyhow::anyhow!(MERGE_CLAIM_LOST))?;
        tx.commit()?;
        renewed.lease_until_ms = lease_until_ms;
        Ok(renewed)
    }

    fn settle_merge_claim_no_child(&self, claim: &MergeClaim) -> Result<MergeClaim> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE merge_queue SET claim_phase='settled' WHERE worktree=?1 AND claim_owner=?2 \
             AND claim_generation=?3 AND claim_phase='claimed_no_child'",
            params![claim.worktree, claim.owner_token, claim.generation],
        )?;
        anyhow::ensure!(changed == 1, MERGE_CLAIM_LOST);
        let settled = read_claim(&tx, &claim.worktree, &claim.repo_root)?
            .ok_or_else(|| anyhow::anyhow!(MERGE_CLAIM_LOST))?;
        tx.commit()?;
        Ok(settled)
    }

    fn release_merge_claim(&self, claim: &MergeClaim) -> Result<()> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE merge_queue SET claim_owner=NULL,claim_phase='unclaimed',claim_lease_until_ms=NULL, \
             claim_owner_hint=NULL,claim_launch_nonce=NULL,claim_diagnostic=NULL WHERE worktree=?1 \
             AND claim_owner=?2 AND claim_generation=?3 AND claim_phase='settled'",
            params![claim.worktree, claim.owner_token, claim.generation],
        )?;
        anyhow::ensure!(changed == 1, MERGE_CLAIM_LOST);
        tx.commit()?;
        Ok(())
    }

    fn consume_merge_agent_attempt(
        &self,
        claim: &MergeClaim,
        max: u32,
    ) -> Result<MergeAttemptResult> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let now = util::now_ms();
        let changed = tx.execute(
            "UPDATE merge_queue SET agent_attempts=agent_attempts+1,updated_at=?1 WHERE worktree=?2 \
             AND claim_owner=?3 AND claim_generation=?4 AND claim_phase='claimed_no_child' \
             AND claim_lease_until_ms>?5 AND agent_attempts<?6",
            params![util::now(), claim.worktree, claim.owner_token, claim.generation, now, max],
        )?;
        let result =
            if changed == 1 {
                MergeAttemptResult::Consumed
            } else {
                let row: Option<(Option<i64>, Option<u32>)> = tx.query_row(
                "SELECT claim_lease_until_ms,agent_attempts FROM merge_queue WHERE worktree=?1 \
                 AND claim_owner=?2 AND claim_generation=?3 AND claim_phase='claimed_no_child'",
                params![claim.worktree, claim.owner_token, claim.generation],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?;
                if row.is_some_and(|(lease, attempts)| {
                    lease.is_some_and(|lease| lease > now) && attempts.unwrap_or_default() >= max
                }) {
                    MergeAttemptResult::BudgetExhausted
                } else {
                    MergeAttemptResult::ClaimLost
                }
            };
        tx.commit()?;
        Ok(result)
    }

    fn refund_merge_agent_attempt(&self, claim: &MergeClaim) -> Result<bool> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let now = util::now_ms();
        let changed = tx.execute(
            "UPDATE merge_queue SET agent_attempts=agent_attempts-1,updated_at=?1 WHERE worktree=?2 \
             AND claim_owner=?3 AND claim_generation=?4 AND claim_phase='claimed_no_child' \
             AND claim_lease_until_ms>?5 AND agent_attempts>0",
            params![util::now(), claim.worktree, claim.owner_token, claim.generation, now],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    fn replace_merge_status_claimed(
        &self,
        claim: &MergeClaim,
        status: &str,
        fields: &MergeStatusFields,
    ) -> Result<MergeClaim> {
        write_merge_status_claimed(self, claim, status, fields, None)
    }

    fn land_merge_status_claimed(
        &self,
        claim: &MergeClaim,
        fields: &MergeStatusFields,
        target_base_oid: &str,
    ) -> Result<MergeClaim> {
        anyhow::ensure!(
            !target_base_oid.trim().is_empty(),
            "landed target base OID must not be empty"
        );
        write_merge_status_claimed(self, claim, "landed", fields, Some(target_base_oid))
    }

    // --- PR queue (v50) ---------------------------------------------------

    fn enqueue_pr(
        &self,
        repo_root: &str,
        number: u64,
        worktree: Option<&str>,
        branch: &str,
        base_branch: &str,
        forge: &str,
    ) -> Result<()> {
        let now = util::now();
        let key = crate::db::PrQueueRow::make_key(repo_root, forge, None, number);
        // Re-queueing resets the row: back to `watching`, blocker/detail/attempts
        // cleared. That is the "I fixed it, watch again" gesture, and it is why
        // there is no separate retry verb for the PR queue.
        //
        // `worktree` is COALESCEd rather than overwritten so re-queueing by
        // number from outside a checkout doesn't drop the checkout an earlier
        // enqueue found — losing it would silently disable agent handoff.
        self.conn().execute(
            "INSERT INTO pr_queue(key,repo_root,number,worktree,branch,base_branch,forge,
                                  status,blocker,detail,agent_attempts,last_head_oid,
                                  queued_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,'watching',NULL,NULL,0,NULL,?8,?8)
             ON CONFLICT(key) DO UPDATE SET
               worktree=COALESCE(excluded.worktree, pr_queue.worktree),
               branch=excluded.branch,
               base_branch=excluded.base_branch,
               forge=excluded.forge,
               status='watching',
               blocker=NULL,
               detail=NULL,
               agent_attempts=0,
               admission_refusal=NULL,
               admission_refusal_head=NULL,
               updated_at=excluded.updated_at",
            // SQLite integers are signed; a PR number never approaches i64::MAX.
            params![
                key,
                repo_root,
                number as i64,
                worktree,
                branch,
                base_branch,
                forge,
                now
            ],
        )?;
        Ok(())
    }

    fn enqueue_bound_pr(
        &self,
        repo_root: &str,
        number: u64,
        worktree: Option<&str>,
        branch: &str,
        base_branch: &str,
        forge: &str,
        pr_url: &str,
    ) -> Result<()> {
        let identity = crate::forge::model::repo_identity_from_pr_url(pr_url).ok_or_else(|| {
            anyhow::anyhow!("invalid PR URL; rebind the queue row after verifying its identity")
        })?;
        anyhow::ensure!(
            crate::pr_queue::pr_url_number_matches(pr_url, number),
            "PR URL does not identify PR #{number}"
        );
        let now = util::now();
        let key = crate::db::PrQueueRow::make_key(repo_root, forge, Some(&identity), number);
        let host = identity.host.to_ascii_lowercase();
        let project = identity.path.to_ascii_lowercase();
        let tx = self.conn().unchecked_transaction()?;
        let legacy_key = crate::db::PrQueueRow::make_key(repo_root, forge, None, number);
        tx.execute(
            "DELETE FROM pr_queue WHERE key=?1 AND pr_url IS NULL",
            [&legacy_key],
        )?;
        let existing = tx
            .query_row(
                "SELECT worktree,branch FROM pr_queue WHERE key=?1",
                [&key],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        if let Some((old_worktree, old_branch)) = existing {
            anyhow::ensure!(
                old_worktree.as_deref() == worktree && old_branch == branch,
                "PR queue checkout changed; run `thegn pr queue rebind --pr {number}`"
            );
            tx.execute("UPDATE pr_queue SET base_branch=?2,forge_host=?3,project=?4,pr_url=?5,status='watching',blocker=NULL,detail=NULL,agent_attempts=0,admission_refusal=NULL,admission_refusal_head=NULL,updated_at=?6 WHERE key=?1",
                params![key,base_branch,host,project,pr_url,now])?;
            tx.commit()?;
            return Ok(());
        }
        tx.execute(
            "INSERT INTO pr_queue(key,repo_root,number,worktree,branch,base_branch,forge,
                                  status,blocker,detail,agent_attempts,last_head_oid,
                                  queued_at,updated_at,pr_url,forge_host,project,checkout_gen)
             VALUES(?1,?2,?3,?4,?5,?6,?7,'watching',NULL,NULL,0,NULL,?8,?8,?9,?10,?11,0)",
            params![
                key,
                repo_root,
                number as i64,
                worktree,
                branch,
                base_branch,
                forge,
                now,
                pr_url,
                host,
                project
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn rebind_pr(&self, old_key: &str, binding: &crate::db::PrRebind) -> Result<String> {
        let identity = crate::forge::model::repo_identity_from_pr_url(&binding.pr_url)
            .ok_or_else(|| anyhow::anyhow!("invalid PR URL for rebind"))?;
        let tx = self.conn().unchecked_transaction()?;
        let old = tx
            .query_row(
                "SELECT repo_root,number,agent_claim_owner,agent_claim_lease_until_ms FROM pr_queue WHERE key=?1",
                [old_key],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, Option<i64>>(3)?)),
            )
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("PR queue row {old_key} no longer exists"))?;
        if old.2.is_some() && old.3.is_some_and(|until| until >= util::now_ms()) {
            anyhow::bail!("a PR agent is running for this row; rebind after it finishes");
        }
        anyhow::ensure!(
            crate::pr_queue::pr_url_number_matches(&binding.pr_url, old.1.max(0) as u64),
            "PR URL does not match the queued PR number"
        );
        let new_key = crate::db::PrQueueRow::make_key(
            &old.0,
            &binding.forge,
            Some(&identity),
            old.1.max(0) as u64,
        );
        let occupied: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pr_queue WHERE key=?1 AND key<>?2)",
            params![new_key, old_key],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            !occupied,
            "PR queue identity already belongs to another row"
        );
        let host = identity.host.to_ascii_lowercase();
        let project = identity.path.to_ascii_lowercase();
        tx.execute("UPDATE pr_queue SET key=?2,worktree=?3,branch=?4,base_branch=?5,forge=?6,pr_url=?7,forge_host=?8,project=?9,checkout_gen=checkout_gen+1,status='watching',blocker=NULL,detail=NULL,ci_rerun_head=NULL,admission_refusal=NULL,admission_refusal_head=NULL,updated_at=?10 WHERE key=?1",
            params![old_key,new_key,binding.worktree,binding.branch,binding.base_branch,binding.forge,binding.pr_url,host,project,util::now()])?;
        tx.commit()?;
        Ok(new_key)
    }

    fn update_pr_status(
        &self,
        key: &str,
        status: &str,
        blocker: Option<&str>,
        detail: Option<&str>,
        last_head_oid: Option<&str>,
    ) -> Result<()> {
        // COALESCE semantics: `None` leaves the column alone. A failed refresh
        // can record a note without clobbering the last known-good head, which
        // is what `foreign_push` compares against.
        //
        // An admission refusal describes one observed head, so a status write
        // that moves the head past it drops the refusal: the reason no longer
        // applies to what the branch now is. (All `SET` expressions read the
        // pre-update row, exactly like the `ci_rerun_head` clear below.)
        self.conn().execute(
            "UPDATE pr_queue SET
               status=?2,
               blocker=COALESCE(?3, blocker),
               detail=COALESCE(?4, detail),
               ci_rerun_head=CASE WHEN ?5 IS NOT NULL AND last_head_oid IS NOT ?5
                                  THEN NULL ELSE ci_rerun_head END,
               admission_refusal=CASE
                   WHEN ?5 IS NOT NULL AND admission_refusal_head IS NOT ?5
                   THEN NULL ELSE admission_refusal END,
               admission_refusal_head=CASE
                   WHEN ?5 IS NOT NULL AND admission_refusal_head IS NOT ?5
                   THEN NULL ELSE admission_refusal_head END,
               last_head_oid=COALESCE(?5, last_head_oid),
               updated_at=?6
             WHERE key=?1
               AND (agent_claim_owner IS NULL OR agent_claim_lease_until_ms IS NULL
                    OR agent_claim_lease_until_ms < ?7)",
            params![
                key,
                status,
                blocker,
                detail,
                last_head_oid,
                util::now(),
                util::now_ms()
            ],
        )?;
        Ok(())
    }

    fn update_pr_status_if_unsettled(
        &self,
        key: &str,
        status: &str,
        blocker: Option<&str>,
        detail: Option<&str>,
        last_head_oid: Option<&str>,
    ) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE pr_queue SET
               status=?2,
               blocker=COALESCE(?3, blocker),
               detail=COALESCE(?4, detail),
               ci_rerun_head=CASE WHEN ?5 IS NOT NULL AND last_head_oid IS NOT ?5
                                  THEN NULL ELSE ci_rerun_head END,
               admission_refusal=CASE
                   WHEN ?5 IS NOT NULL AND admission_refusal_head IS NOT ?5
                   THEN NULL ELSE admission_refusal END,
               admission_refusal_head=CASE
                   WHEN ?5 IS NOT NULL AND admission_refusal_head IS NOT ?5
                   THEN NULL ELSE admission_refusal_head END,
               last_head_oid=COALESCE(?5, last_head_oid),
               updated_at=?6
             WHERE key=?1 AND status NOT IN ('merged', 'closed', 'needs_human')
               AND (agent_claim_owner IS NULL OR agent_claim_lease_until_ms IS NULL
                    OR agent_claim_lease_until_ms < ?7)",
            params![
                key,
                status,
                blocker,
                detail,
                last_head_oid,
                util::now(),
                util::now_ms()
            ],
        )?;
        Ok(changed == 1)
    }

    fn record_pr_agent_refusal(
        &self,
        key: &str,
        row_head: Option<&str>,
        refusal_head: Option<&str>,
        refusal: &crate::pr_queue::AgentAdmissionRefusal,
    ) -> Result<bool> {
        // One statement, so the fence and the write cannot interleave. The
        // reason is stored as JSON: the typed enum is the durable form (a
        // pre-v117 row reads `NULL`, i.e. no refusal) and `detail` mirrors it
        // for readers that only render text.
        let Ok(encoded) = serde_json::to_string(refusal) else {
            anyhow::bail!("PR agent refusal for {key} is not serializable");
        };
        let changed = self.conn().execute(
            "UPDATE pr_queue SET
               admission_refusal=?2,
               admission_refusal_head=?3,
               detail=?4,
               updated_at=?5
             WHERE key=?1
               AND last_head_oid IS ?6
               AND (agent_claim_owner IS NULL OR agent_claim_lease_until_ms IS NULL
                    OR agent_claim_lease_until_ms < ?7)",
            params![
                key,
                encoded,
                refusal_head,
                refusal.to_string(),
                util::now(),
                row_head,
                util::now_ms()
            ],
        )?;
        Ok(changed > 0)
    }

    fn update_pr_detail(&self, key: &str, detail: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE pr_queue SET detail=?2, updated_at=?3 WHERE key=?1
             AND (agent_claim_owner IS NULL OR agent_claim_lease_until_ms IS NULL
                  OR agent_claim_lease_until_ms < ?4)",
            params![key, detail, util::now(), util::now_ms()],
        )?;
        Ok(())
    }

    fn set_pr_agent_attempts(&self, key: &str, attempts: u32) -> Result<()> {
        self.conn().execute(
            "UPDATE pr_queue SET agent_attempts=?2, updated_at=?3 WHERE key=?1
             AND (agent_claim_owner IS NULL OR agent_claim_lease_until_ms IS NULL
                  OR agent_claim_lease_until_ms < ?4)",
            params![key, attempts, util::now(), util::now_ms()],
        )?;
        Ok(())
    }

    fn pr_agent_lease_view(&self, key: &str) -> Result<Option<crate::pr_queue::PrAgentLeaseView>> {
        let view = self
            .conn()
            .query_row(
                "SELECT agent_claim_owner IS NOT NULL, agent_claim_generation,
                        agent_claim_lease_until_ms, agent_claim_owner_hint
                 FROM pr_queue WHERE key=?1",
                [key],
                |row| {
                    let has_owner: bool = row.get(0)?;
                    let generation: i64 = row.get(1)?;
                    let lease_until_ms: Option<i64> = row.get(2)?;
                    let owner_hint: Option<String> = row.get(3)?;
                    Ok((has_owner, generation, lease_until_ms, owner_hint))
                },
            )
            .optional()?
            .and_then(|(has_owner, generation, lease_until_ms, owner_hint)| {
                if has_owner {
                    lease_until_ms.map(|lease_until_ms| crate::pr_queue::PrAgentLeaseView {
                        generation,
                        lease_until_ms,
                        owner_hint,
                    })
                } else {
                    None
                }
            });
        Ok(view)
    }

    fn admit_pr_agent(
        &self,
        request: &crate::pr_queue::PrAgentAdmit<'_>,
    ) -> Result<crate::pr_queue::PrAgentAdmission> {
        use crate::pr_queue::{PrAgentAdmission, PrAgentLease, PrAgentRefusal, PrAgentRowSnapshot};

        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let now = util::now_ms();
        if request.lease_until_ms <= now
            || request.lease_until_ms.saturating_sub(now) > crate::pr_queue::PR_AGENT_MAX_LEASE_MS
        {
            return Ok(PrAgentAdmission::Refused(PrAgentRefusal::InvalidLease));
        }
        let row = tx
            .query_row(
                "SELECT status,agent_attempts,checkout_gen,agent_claim_owner IS NOT NULL,
                        agent_claim_generation,agent_claim_lease_until_ms
                 FROM pr_queue WHERE key=?1",
                [request.key],
                |row| {
                    Ok(PrAgentRowSnapshot {
                        status: row.get(0)?,
                        agent_attempts: u32::try_from(row.get::<_, i64>(1)?.max(0))
                            .unwrap_or(u32::MAX),
                        checkout_gen: row.get(2)?,
                        claim_owner_present: row.get(3)?,
                        claim_generation: row.get(4)?,
                        claim_lease_until_ms: row.get(5)?,
                    })
                },
            )
            .optional()?;
        let Some(row) = row else {
            return Ok(PrAgentAdmission::Refused(PrAgentRefusal::Missing));
        };
        if let Err(refusal) = crate::pr_queue::decide_pr_agent_admission(&row, request, now) {
            return Ok(PrAgentAdmission::Refused(refusal));
        }
        if let Some(candidate) = request.ci_candidate {
            let Some(attempt_key) = crate::db_ci::ci_autofix_attempt_key(candidate) else {
                return Ok(PrAgentAdmission::Refused(
                    PrAgentRefusal::DuplicateCandidate,
                ));
            };
            let inserted = tx.execute(
                crate::db_ci::CLAIM_CI_AUTOFIX_SQL,
                params![
                    candidate.worktree,
                    candidate.run_id,
                    candidate.job_id,
                    candidate.head_sha,
                    util::now(),
                    candidate.context,
                    attempt_key
                ],
            )?;
            if inserted == 0 {
                return Ok(PrAgentAdmission::Refused(
                    PrAgentRefusal::DuplicateCandidate,
                ));
            }
        }
        let token = mint_claim_token();
        let changed = tx.execute(
            "UPDATE pr_queue SET status='agent_running',blocker=?1,detail=?2,last_head_oid=?3,
               agent_attempts=agent_attempts+1,agent_claim_owner=?4,
               agent_claim_generation=agent_claim_generation+1,agent_claim_lease_until_ms=?5,
               agent_claim_owner_hint=?6,updated_at=?7,
               admission_refusal=NULL,admission_refusal_head=NULL
             WHERE key=?8 AND agent_claim_generation=?9",
            params![
                request.blocker,
                request.detail,
                request.head,
                token,
                request.lease_until_ms,
                request.owner_hint,
                util::now(),
                request.key,
                row.claim_generation
            ],
        )?;
        anyhow::ensure!(
            changed == 1,
            "PR-agent admission row changed during immediate transaction"
        );
        tx.commit()?;
        Ok(PrAgentAdmission::Admitted(PrAgentLease {
            key: request.key.to_owned(),
            generation: row.claim_generation + 1,
            attempt: row.agent_attempts + 1,
            lease_until_ms: request.lease_until_ms,
            owner_token: token,
        }))
    }

    fn renew_pr_agent(
        &self,
        lease: &crate::pr_queue::PrAgentLease,
        lease_until_ms: i64,
    ) -> Result<crate::pr_queue::PrAgentLease> {
        let now = util::now_ms();
        anyhow::ensure!(
            lease_until_ms > now
                && lease_until_ms.saturating_sub(now) <= crate::pr_queue::PR_AGENT_MAX_LEASE_MS,
            "invalid PR-agent lease"
        );
        let changed = self.conn().execute(
            "UPDATE pr_queue SET agent_claim_lease_until_ms=?1
             WHERE key=?2 AND agent_claim_owner=?3 AND agent_claim_generation=?4
               AND agent_claim_lease_until_ms>=?5
               AND agent_claim_lease_until_ms > CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
               AND ?1 > CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)",
            params![
                lease_until_ms,
                lease.key,
                lease.owner_token,
                lease.generation,
                now
            ],
        )?;
        anyhow::ensure!(changed == 1, "{}", crate::pr_queue::PR_AGENT_LEASE_LOST);
        let mut renewed = lease.clone();
        renewed.lease_until_ms = lease_until_ms;
        Ok(renewed)
    }

    fn renew_pr_agent_with_timeout(
        &self,
        lease: &crate::pr_queue::PrAgentLease,
        lease_until_ms: i64,
        busy_timeout: std::time::Duration,
    ) -> Result<crate::pr_queue::PrAgentLease> {
        self.conn().busy_timeout(busy_timeout)?;
        <Self as WorktreeAuxStore>::renew_pr_agent(self, lease, lease_until_ms)
    }

    fn release_pr_agent(
        &self,
        lease: &crate::pr_queue::PrAgentLease,
        finished: Option<(&str, &str)>,
    ) -> Result<bool> {
        let (status, detail) = finished.map_or((None, None), |(status, detail)| {
            (Some(status), Some(detail))
        });
        let changed = self.conn().execute(
            "UPDATE pr_queue SET agent_claim_owner=NULL,agent_claim_lease_until_ms=NULL,
               agent_claim_owner_hint=NULL,
               status=CASE WHEN ?3 IS NOT NULL AND status='agent_running' THEN ?3 ELSE status END,
               detail=CASE WHEN ?3 IS NOT NULL AND status='agent_running' THEN ?4 ELSE detail END,
               updated_at=?5
             WHERE key=?1 AND agent_claim_owner=?2 AND agent_claim_generation=?6",
            params![
                lease.key,
                lease.owner_token,
                status,
                detail,
                util::now(),
                lease.generation
            ],
        )?;
        Ok(changed == 1)
    }

    fn refund_pr_agent_attempt(
        &self,
        lease: &crate::pr_queue::PrAgentLease,
        status: &str,
        detail: &str,
    ) -> Result<bool> {
        anyhow::ensure!(
            crate::pr_queue::PrqStatus::parse(status).is_some(),
            "unknown PR-queue status {status:?}"
        );
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE pr_queue SET agent_attempts=agent_attempts-1,
               agent_claim_owner=NULL,agent_claim_lease_until_ms=NULL,agent_claim_owner_hint=NULL,
               status=CASE WHEN status='agent_running' THEN ?3 ELSE status END,
               detail=CASE WHEN status='agent_running' THEN ?4 ELSE detail END, updated_at=?5
             WHERE key=?1 AND agent_claim_owner=?2 AND agent_claim_generation=?6
               AND agent_claim_lease_until_ms>=?7 AND agent_attempts=?8 AND agent_attempts>0",
            params![
                lease.key,
                lease.owner_token,
                status,
                detail,
                util::now(),
                lease.generation,
                util::now_ms(),
                lease.attempt,
            ],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    fn record_pr_agent_head(
        &self,
        lease: &crate::pr_queue::PrAgentLease,
        admitted_head: &str,
        own_head: &str,
    ) -> Result<bool> {
        anyhow::ensure!(
            !admitted_head.is_empty() && !own_head.is_empty() && admitted_head != own_head,
            "invalid PR-agent head record"
        );
        let changed = self.conn().execute(
            "UPDATE pr_queue SET last_head_oid=?4, ci_rerun_head=NULL, updated_at=?5
             WHERE key=?1 AND agent_claim_owner=?2 AND agent_claim_generation=?3
               AND agent_claim_lease_until_ms>=?6 AND last_head_oid IS ?7",
            params![
                lease.key,
                lease.owner_token,
                lease.generation,
                own_head,
                util::now(),
                util::now_ms(),
                admitted_head
            ],
        )?;
        Ok(changed == 1)
    }

    fn reap_expired_pr_agent(&self, key: &str, generation: i64, detail: &str) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE pr_queue SET agent_claim_owner=NULL, agent_claim_lease_until_ms=NULL,
                    agent_claim_owner_hint=NULL,
                    status=CASE WHEN status='agent_running' THEN 'watching' ELSE status END,
                    detail=CASE WHEN status='agent_running' THEN ?3 ELSE detail END,
                    updated_at=?4
             WHERE key=?1 AND agent_claim_generation=?2 AND agent_claim_owner IS NOT NULL
               AND agent_claim_lease_until_ms IS NOT NULL AND agent_claim_lease_until_ms < ?5",
            params![key, generation, detail, util::now(), util::now_ms()],
        )?;
        Ok(changed == 1)
    }

    fn reserve_pr_ci_rerun(
        &self,
        key: &str,
        expected_head: Option<&str>,
        head: &str,
    ) -> Result<bool> {
        // Reserving a rerun for a head the row has not seen yet is another way
        // the observed head moves, so it drops an admission refusal the same way
        // [`Self::update_pr_status`] does: a reason recorded for one head does not
        // describe the next one.
        let changed = self.conn().execute(
            "UPDATE pr_queue SET ci_rerun_head=?3, last_head_oid=?3,
                    admission_refusal=CASE
                        WHEN admission_refusal_head IS NOT ?3 THEN NULL
                        ELSE admission_refusal END,
                    admission_refusal_head=CASE
                        WHEN admission_refusal_head IS NOT ?3 THEN NULL
                        ELSE admission_refusal_head END,
                    updated_at=?4
             WHERE key=?1 AND last_head_oid IS ?2
               AND status NOT IN ('merged', 'closed', 'needs_human')
               AND (ci_rerun_head IS NULL OR ci_rerun_head <> ?3)",
            params![key, expected_head, head, util::now()],
        )?;
        Ok(changed == 1)
    }

    fn remove_pr_entry(&self, key: &str) -> Result<crate::store::PrRemoval> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let now_ms = util::now_ms();
        let removed = tx.execute(
            "DELETE FROM pr_queue WHERE key=?1
             AND (agent_claim_owner IS NULL OR agent_claim_lease_until_ms IS NULL
                  OR agent_claim_lease_until_ms < ?2)",
            params![key, now_ms],
        )?;
        let outcome = if removed == 1 {
            crate::store::PrRemoval::Removed
        } else {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pr_queue WHERE key=?1)",
                [key],
                |row| row.get(0),
            )?;
            if exists {
                crate::store::PrRemoval::AgentRunning
            } else {
                crate::store::PrRemoval::Missing
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    fn clear_pr_queue(&self, repo_root: &str) -> Result<crate::store::PrClearOutcome> {
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let now_ms = util::now_ms();
        let kept_running = {
            let mut stmt = tx.prepare(
                "SELECT number FROM pr_queue WHERE repo_root=?1
                 AND agent_claim_owner IS NOT NULL
                 AND agent_claim_lease_until_ms IS NOT NULL
                 AND agent_claim_lease_until_ms >= ?2
                 ORDER BY number",
            )?;
            let numbers = stmt.query_map(params![repo_root, now_ms], |row| row.get::<_, i64>(0))?;
            numbers
                .map(|number| number.map(|number| number.max(0) as u64))
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let removed = tx.execute(
            "DELETE FROM pr_queue WHERE repo_root=?1
             AND (agent_claim_owner IS NULL OR agent_claim_lease_until_ms IS NULL
                  OR agent_claim_lease_until_ms < ?2)",
            params![repo_root, now_ms],
        )?;
        tx.commit()?;
        Ok(crate::store::PrClearOutcome {
            removed,
            kept_running,
        })
    }

    fn list_pr_queue(&self) -> Result<Vec<PrQueueRow>> {
        let mut stmt = self.conn().prepare(
            r#"SELECT key,repo_root,number,worktree,branch,base_branch,forge,status,
                      blocker,detail,agent_attempts,ci_rerun_head,last_head_oid,queued_at,updated_at,pr_url,
                      forge_host,project,checkout_gen,admission_refusal,admission_refusal_head
               FROM pr_queue ORDER BY queued_at"#,
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PrQueueRow {
                key: r.get(0)?,
                repo_root: r.get(1)?,
                number: r.get::<_, i64>(2)?.max(0) as u64,
                worktree: r.get(3)?,
                branch: r.get(4)?,
                base_branch: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                forge: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                status: r.get(7)?,
                blocker: r.get(8)?,
                detail: r.get(9)?,
                agent_attempts: r.get::<_, Option<u32>>(10)?.unwrap_or_default(),
                ci_rerun_head: r.get(11)?,
                last_head_oid: r.get(12)?,
                queued_at: r.get(13)?,
                updated_at: r.get(14)?,
                pr_url: r.get(15)?,
                forge_host: r.get(16)?,
                project: r.get(17)?,
                checkout_gen: r.get(18)?,
                admission_refusal: decode_pr_admission_refusal(r.get(19)?),
                admission_refusal_head: r.get(20)?,
            })
        })?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row?);
        }
        Ok(v)
    }

    // --- per-worktree disk usage cache (v20) -------------------------------
    /// `(size_bytes, target_bytes, fetched_at)` for one worktree, or `None`.
    fn get_worktree_disk(&self, worktree: &str) -> Result<Option<(i64, i64, i64)>> {
        self.conn()
            .query_row(
                "SELECT size_bytes, target_bytes, fetched_at FROM worktree_disk WHERE worktree=?1",
                params![worktree],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Always refreshes `fetched_at`, even when the sizes are unchanged: the
    /// disk lane re-stamps a quiet row from cache so its scheduler sees it fresh.
    fn put_worktree_disk(&self, worktree: &str, size_bytes: i64, target_bytes: i64) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO worktree_disk(worktree,size_bytes,target_bytes,fetched_at)
               VALUES(?1,?2,?3,?4)
               ON CONFLICT(worktree) DO UPDATE SET size_bytes=?2, target_bytes=?3, fetched_at=?4"#,
            params![worktree, size_bytes, target_bytes, util::now()],
        )?;
        Ok(())
    }

    /// All cached disk sizes keyed by worktree path → `(size_bytes, target_bytes)`.
    /// One bulk read for the sidebar/statusbar; never scans.
    fn all_worktree_disk(&self) -> Result<std::collections::HashMap<String, (i64, i64)>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT worktree, size_bytes, target_bytes FROM worktree_disk")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (r.get::<_, i64>(1)?, r.get::<_, i64>(2)?),
            ))
        })?;
        let mut map = std::collections::HashMap::new();
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        Ok(map)
    }

    fn all_worktree_disk_stamps(&self) -> Result<std::collections::HashMap<String, i64>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT worktree, COALESCE(fetched_at,0) FROM worktree_disk")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut map = std::collections::HashMap::new();
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        Ok(map)
    }

    /// Drop a worktree's cached size (e.g. right after a `clean`) so the badge
    /// clears without waiting for the next scan.
    fn delete_worktree_disk(&self, worktree: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM worktree_disk WHERE worktree=?1",
            params![worktree],
        )?;
        Ok(())
    }

    // --- worktree↔issue links (badge + palette surfacing) -------------------
    /// Associate `issue_id` (in `"<provider>:<key>"` form) with a worktree path.
    fn link_issue(&self, worktree_path: &str, issue_id: &str) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO issue_links(worktree_path,issue_id,linked_at)
               VALUES(?1,?2,?3)
               ON CONFLICT(worktree_path,issue_id) DO UPDATE SET
                 linked_at=?3"#,
            params![worktree_path, issue_id, util::now()],
        )?;
        Ok(())
    }

    fn link_issue_if_absent(&self, worktree_path: &str, issue_id: &str) -> Result<bool> {
        let changed = self.conn().execute(
            "INSERT INTO issue_links(worktree_path,issue_id,linked_at) VALUES(?1,?2,?3) ON CONFLICT(worktree_path,issue_id) DO NOTHING",
            params![worktree_path, issue_id, util::now()],
        )?;
        Ok(changed == 1)
    }

    /// Remove a worktree↔issue association.
    fn unlink_issue(&self, worktree_path: &str, issue_id: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM issue_links WHERE worktree_path=?1 AND issue_id=?2",
            params![worktree_path, issue_id],
        )?;
        Ok(())
    }

    /// All issue ids linked to a worktree, newest first.
    fn linked_issues(&self, worktree_path: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn().prepare(
            "SELECT issue_id FROM issue_links WHERE worktree_path=?1 ORDER BY linked_at DESC",
        )?;
        let rows = stmt.query_map(params![worktree_path], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Every issue/worktree association, newest links first.
    fn issue_link_worktrees(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT issue_id,worktree_path FROM issue_links ORDER BY linked_at DESC")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn link_issue_ref(
        &self,
        worktree_path: &str,
        issue_ref: &crate::issue::IssueRef,
    ) -> Result<()> {
        issue_ref
            .validate()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        self.conn().execute(
            r#"INSERT INTO issue_links(worktree_path,issue_id,linked_at,provider,account)
               VALUES(?1,?2,?3,?4,?5)
               ON CONFLICT(worktree_path,issue_id) DO UPDATE SET
                 linked_at=?3, provider=?4, account=?5"#,
            params![
                worktree_path,
                issue_ref.id,
                util::now(),
                issue_ref.provider,
                issue_ref.account
            ],
        )?;
        Ok(())
    }

    fn link_issue_ref_if_absent(
        &self,
        worktree_path: &str,
        issue_ref: &crate::issue::IssueRef,
    ) -> Result<bool> {
        issue_ref
            .validate()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let changed = self.conn().execute(
            "INSERT INTO issue_links(worktree_path,issue_id,linked_at,provider,account) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(worktree_path,issue_id) DO NOTHING",
            params![worktree_path, issue_ref.id, util::now(), issue_ref.provider, issue_ref.account],
        )?;
        Ok(changed == 1)
    }

    fn replace_issue_link_ref_if_matches(
        &self,
        worktree_path: &str,
        issue_id: &str,
        issue_ref: &crate::issue::IssueRef,
        expected: Option<&crate::issue::IssueRef>,
    ) -> Result<bool> {
        issue_ref
            .validate()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let changed = if let Some(expected) = expected {
            self.conn().execute(
                "UPDATE issue_links SET linked_at=?1,provider=?2,account=?3 WHERE worktree_path=?4 AND issue_id=?5 AND provider=?6 AND account=?7",
                params![util::now(), issue_ref.provider, issue_ref.account, worktree_path, issue_id, expected.provider, expected.account],
            )?
        } else {
            self.conn().execute(
                "UPDATE issue_links SET linked_at=?1,provider=?2,account=?3 WHERE worktree_path=?4 AND issue_id=?5 AND provider IS NULL AND account IS NULL",
                params![util::now(), issue_ref.provider, issue_ref.account, worktree_path, issue_id],
            )?
        };
        Ok(changed == 1)
    }

    fn replace_issue_link_legacy_if_matches(
        &self,
        worktree_path: &str,
        issue_id: &str,
        expected: Option<&crate::issue::IssueRef>,
    ) -> Result<bool> {
        let changed = if let Some(expected) = expected {
            self.conn().execute(
                "UPDATE issue_links SET linked_at=?1,provider=NULL,account=NULL WHERE worktree_path=?2 AND issue_id=?3 AND provider=?4 AND account=?5",
                params![util::now(), worktree_path, issue_id, expected.provider, expected.account],
            )?
        } else {
            self.conn().execute(
                "UPDATE issue_links SET linked_at=?1,provider=NULL,account=NULL WHERE worktree_path=?2 AND issue_id=?3 AND provider IS NULL AND account IS NULL",
                params![util::now(), worktree_path, issue_id],
            )?
        };
        Ok(changed == 1)
    }

    fn unlink_issue_ref_if_matches(
        &self,
        worktree_path: &str,
        issue_id: &str,
        expected: Option<&crate::issue::IssueRef>,
    ) -> Result<bool> {
        let changed = if let Some(expected) = expected {
            self.conn().execute(
                "DELETE FROM issue_links WHERE worktree_path=?1 AND issue_id=?2 AND provider=?3 AND account=?4",
                params![worktree_path, issue_id, expected.provider, expected.account],
            )?
        } else {
            self.conn().execute(
                "DELETE FROM issue_links WHERE worktree_path=?1 AND issue_id=?2 AND provider IS NULL AND account IS NULL",
                params![worktree_path, issue_id],
            )?
        };
        Ok(changed == 1)
    }

    fn linked_issue_refs(
        &self,
        worktree_path: &str,
    ) -> Result<Vec<(String, Option<crate::issue::IssueRef>)>> {
        let mut stmt = self.conn().prepare(
            "SELECT issue_id, provider, account FROM issue_links WHERE worktree_path=?1 ORDER BY linked_at DESC",
        )?;
        let rows = stmt.query_map(params![worktree_path], |row| {
            let id = row.get::<_, String>(0)?;
            let provider = row.get::<_, Option<String>>(1)?;
            let account = row.get::<_, Option<String>>(2)?;
            let issue_ref = match (provider, account) {
                (Some(provider), Some(account)) => Some(
                    crate::issue::IssueRef::new(provider, account, id.clone()).map_err(
                        |error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                1,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        },
                    )?,
                ),
                (None, None) => None,
                (None, Some(_)) => {
                    return Err(rusqlite::Error::InvalidColumnType(
                        1,
                        "provider".to_string(),
                        rusqlite::types::Type::Null,
                    ));
                }
                (Some(_), None) => {
                    return Err(rusqlite::Error::InvalidColumnType(
                        2,
                        "account".to_string(),
                        rusqlite::types::Type::Null,
                    ));
                }
            };
            Ok((id, issue_ref))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn issue_links_for_repo(
        &self,
        repo_root: &str,
        active_worktree: &str,
    ) -> Result<Vec<crate::store::RepoIssueLink>> {
        let mut stmt = self.conn().prepare(
            "SELECT l.worktree_path, l.issue_id, l.provider, l.account, l.linked_at
             FROM issue_links l
             LEFT JOIN worktrees w ON w.worktree=l.worktree_path
             WHERE w.repo_path=?1 OR l.worktree_path=?2 OR l.worktree_path=?3
             ORDER BY l.linked_at DESC",
        )?;
        let rows = stmt.query_map(params![repo_root, active_worktree, repo_root], |row| {
            let worktree = row.get::<_, String>(0)?;
            let id = row.get::<_, String>(1)?;
            let provider = row.get::<_, Option<String>>(2)?;
            let account = row.get::<_, Option<String>>(3)?;
            let linked_at = row.get::<_, i64>(4)?;
            let issue_ref = match (provider, account) {
                (Some(provider), Some(account)) => Some(
                    crate::issue::IssueRef::new(provider, account, id.clone()).map_err(
                        |error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                1,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        },
                    )?,
                ),
                (None, None) => None,
                (None, Some(_)) => {
                    return Err(rusqlite::Error::InvalidColumnType(
                        2,
                        "account".to_string(),
                        rusqlite::types::Type::Null,
                    ));
                }
                (Some(_), None) => {
                    return Err(rusqlite::Error::InvalidColumnType(
                        1,
                        "provider".to_string(),
                        rusqlite::types::Type::Null,
                    ));
                }
            };
            Ok((worktree, id, issue_ref, linked_at))
        })?;
        let mut links = Vec::new();
        for link in rows.flatten() {
            links.push(link);
        }
        Ok(links)
    }

    // --- reflog-undo bookkeeping (which resets are OURS, per worktree) ------
    /// Record a reset target we are about to create, pruning each worktree's
    /// mark set to the freshest 100 (the undo planner only reads ~100 reflog
    /// entries anyway). `ts` is whole seconds, so the insertion `rowid` breaks
    /// ties: `REPLACE` gives a refreshed mark a fresh, maximal rowid, and the
    /// mark just recorded always survives its own prune.
    fn add_undo_mark(&self, worktree: &str, sha: &str) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO undo_marks(worktree,sha,ts) VALUES(?1,?2,?3)",
            params![worktree, sha, util::now()],
        )?;
        self.conn().execute(
            r#"DELETE FROM undo_marks WHERE worktree=?1 AND sha NOT IN (
                 SELECT sha FROM undo_marks WHERE worktree=?1
                 ORDER BY ts DESC, rowid DESC LIMIT 100)"#,
            params![worktree],
        )?;
        Ok(())
    }

    /// All recorded undo-reset targets for a worktree (newest first).
    fn undo_marks(&self, worktree: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT sha FROM undo_marks WHERE worktree=?1 ORDER BY ts DESC, rowid DESC")?;
        let rows = stmt.query_map(params![worktree], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Record a sandbox event (exec, network, dns, orphan_gc) in the audit log.
    fn insert_container_event(
        &self,
        worktree: &str,
        ts: i64,
        kind: &str,
        detail: Option<&str>,
        exit_code: Option<i64>,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT INTO container_events (worktree, ts, kind, detail, exit_code)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![worktree, ts, kind, detail, exit_code],
        )?;
        Ok(())
    }

    /// Retrieve the most recent `limit` container events for a worktree,
    /// newest first.
    fn container_events(&self, worktree: &str, limit: usize) -> Result<Vec<ContainerEvent>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, worktree, ts, kind, detail, exit_code
             FROM container_events
             WHERE worktree = ?1
             ORDER BY ts DESC, id DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![worktree, limit as i64], |r| {
            Ok(ContainerEvent {
                id: r.get(0)?,
                worktree: r.get(1)?,
                ts: r.get(2)?,
                kind: r.get(3)?,
                detail: r.get(4)?,
                exit_code: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Delete container events older than `older_than_secs` seconds. Called on
    /// startup to keep the audit table from growing unbounded.
    fn prune_container_events(&self, older_than_secs: i64) -> Result<usize> {
        let cutoff = crate::util::now() - older_than_secs;
        let n = self.conn().execute(
            "DELETE FROM container_events WHERE ts < ?1",
            params![cutoff],
        )?;
        Ok(n)
    }
}

/// `(status, claim_owner, updated_at, candidate_oid, result_oid)` of one merge-queue row.
type MergeRowSnapshot = (String, Option<String>, i64, Option<String>, Option<String>);
