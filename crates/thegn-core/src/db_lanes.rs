//! Durable lane queue rows and their event log.

use crate::db::Db;
use crate::lanes::ReviewVerdict;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};

/// One durable lane attempt.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LaneRow {
    pub id: i64,
    pub queue: String,
    pub issue: String,
    pub model: Option<String>,
    pub reviewer: Option<String>,
    pub base: Option<String>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub state: String,
    pub dispatch_id: Option<i64>,
    pub pgid: Option<i64>,
    pub started_ms: Option<i64>,
    pub ended_ms: Option<i64>,
    pub attempt: u32,
    pub brief_path: Option<String>,
    pub priority: i64,
    pub created_ms: i64,
}

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LaneRow> {
    Ok(LaneRow {
        id: row.get(0)?,
        queue: row.get(1)?,
        issue: row.get(2)?,
        model: row.get(3)?,
        reviewer: row.get(4)?,
        base: row.get(5)?,
        worktree: row.get(6)?,
        branch: row.get(7)?,
        state: row.get(8)?,
        dispatch_id: row.get(9)?,
        pgid: row.get(10)?,
        started_ms: row.get(11)?,
        ended_ms: row.get(12)?,
        attempt: u32::try_from(row.get::<_, i64>(13)?.max(0)).unwrap_or(u32::MAX),
        brief_path: row.get(14)?,
        priority: row.get(15)?,
        created_ms: row.get(16)?,
    })
}

const LANE_COLUMNS: &str = "id, queue, issue, model, reviewer, base, worktree, branch,
    state, dispatch_id, pgid, started_ms, ended_ms, attempt, brief_path, priority, created_ms";

/// Fields for one queued lane attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLane<'a> {
    pub queue: &'a str,
    pub issue: &'a str,
    pub model: Option<&'a str>,
    pub reviewer: Option<&'a str>,
    pub base: Option<&'a str>,
    pub brief_path: Option<&'a str>,
    pub priority: i64,
}

/// Persisted review and verification state for one lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneVerification {
    pub lane_id: i64,
    pub head_sha: String,
    pub reviewed_head_sha: String,
    pub commits_ahead: u32,
    pub review_verdict: ReviewVerdict,
    pub state: String,
    pub verifier_owner: Option<String>,
    pub claim_generation: i64,
    pub lease_until_ms: Option<i64>,
    pub claimed_head_sha: Option<String>,
    pub result_exit_code: Option<i32>,
    pub diagnostic: Option<String>,
    pub completed_ms: Option<i64>,
}

/// Fencing identity returned to the verifier that claimed a lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationClaim {
    pub lane_id: i64,
    pub head_sha: String,
    pub verifier_owner: String,
    pub generation: i64,
    pub lease_until_ms: i64,
}

/// One verifier completion, bound to its claim and exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationResult {
    pub claim: VerificationClaim,
    pub exit_code: i32,
    pub diagnostic: Option<String>,
}

const VERIFICATION_COLUMNS: &str = "lane_id, head_sha, reviewed_head_sha, commits_ahead,
    review_verdict, state, verifier_owner, claim_generation, lease_until_ms,
    claimed_head_sha, result_exit_code, diagnostic, completed_ms";
const MAX_VERIFICATION_DIAGNOSTIC_BYTES: usize = 16 * 1024;

fn read_verification(row: &rusqlite::Row<'_>) -> rusqlite::Result<LaneVerification> {
    Ok(LaneVerification {
        lane_id: row.get(0)?,
        head_sha: row.get(1)?,
        reviewed_head_sha: row.get(2)?,
        commits_ahead: u32::try_from(row.get::<_, i64>(3)?.max(0)).unwrap_or(u32::MAX),
        review_verdict: ReviewVerdict::parse(&row.get::<_, String>(4)?).ok_or_else(|| {
            rusqlite::Error::InvalidColumnType(
                4,
                "review_verdict".to_owned(),
                rusqlite::types::Type::Text,
            )
        })?,
        state: row.get(5)?,
        verifier_owner: row.get(6)?,
        claim_generation: row.get(7)?,
        lease_until_ms: row.get(8)?,
        claimed_head_sha: row.get(9)?,
        result_exit_code: row.get(10)?,
        diagnostic: row.get(11)?,
        completed_ms: row.get(12)?,
    })
}

/// Keep only compiler diagnostics, strip terminal controls, redact credentials,
/// and cap output lines.
pub fn filter_verification_diagnostic(input: &str, max_lines: usize) -> Option<String> {
    if max_lines == 0 {
        return None;
    }
    // Redact a bounded prefix of the whole input before selecting or truncating
    // lines: a credential cut at the byte ceiling would otherwise slip past the
    // token patterns, and a multi-line PEM block must stay redacted as a block.
    // The prefix leaves headroom beyond the processing ceiling so a token
    // straddling that ceiling is still seen whole.
    let redaction_window = MAX_VERIFICATION_DIAGNOSTIC_BYTES.saturating_mul(4);
    let redaction_end = char_boundary_at_or_before(input, redaction_window);
    let redacted = crate::ci_log::redact(&input[..redaction_end]);
    let input = redacted.as_str();
    let mut kept = Vec::new();
    let mut kept_bytes: usize = 0;
    let mut processed_bytes = 0_usize;
    for line in input.split('\n') {
        if kept.len() >= max_lines || processed_bytes >= MAX_VERIFICATION_DIAGNOSTIC_BYTES {
            break;
        }
        let remaining_input = MAX_VERIFICATION_DIAGNOSTIC_BYTES - processed_bytes;
        let bounded_line = &line[..char_boundary_at_or_before(line, remaining_input)];
        processed_bytes = processed_bytes.saturating_add(bounded_line.len() + 1);
        let mut stripper = crate::history::AnsiStripper::default();
        let mut stripped =
            Vec::with_capacity(bounded_line.len().min(MAX_VERIFICATION_DIAGNOSTIC_BYTES));
        for byte in bounded_line.bytes() {
            stripper.strip_into(&[byte], &mut stripped);
            if stripped.len() >= MAX_VERIFICATION_DIAGNOSTIC_BYTES {
                break;
            }
        }
        let utf8 = String::from_utf8_lossy(&stripped);
        let Ok(clean) = crate::pipeline_report::report_text(&utf8) else {
            continue;
        };
        let trimmed = clean.trim_start();
        if !(trimmed.starts_with("error")
            || trimmed.starts_with("warning")
            || trimmed.starts_with("-->"))
        {
            continue;
        }
        let separator_bytes = if kept.is_empty() { 0 } else { 1 };
        let remaining = MAX_VERIFICATION_DIAGNOSTIC_BYTES
            .saturating_sub(kept_bytes.saturating_add(separator_bytes));
        if remaining == 0 {
            break;
        }
        let end = char_boundary_at_or_before(trimmed, remaining);
        if !kept.is_empty() {
            kept_bytes += 1;
        }
        kept_bytes += end;
        kept.push(trimmed[..end].to_owned());
        if end < trimmed.len() {
            break;
        }
    }
    (!kept.is_empty()).then(|| kept.join("\n"))
}

fn char_boundary_at_or_before(value: &str, byte_limit: usize) -> usize {
    value
        .char_indices()
        .map(|(index, character)| index + character.len_utf8())
        .take_while(|end| *end <= byte_limit)
        .last()
        .unwrap_or(0)
}

impl Db {
    /// Read lane rows for one exact worktree path without loading fleet history.
    pub fn lanes_for_worktree(&self, worktree: &str) -> Result<Vec<LaneRow>> {
        let sql = format!("SELECT {LANE_COLUMNS} FROM lanes WHERE worktree=?1 ORDER BY id");
        let mut statement = self.conn().prepare(&sql)?;
        let rows = statement.query_map([worktree], read_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Insert a queued lane attempt or return the existing (queue, issue, attempt) row.
    /// The boolean is true only when this call created the row.
    pub fn add_lane(&self, input: NewLane<'_>) -> Result<(LaneRow, bool)> {
        let issue = normalized_issue(input.issue)?;
        if let Some(existing) = self.first_attempt(input.queue, &issue)? {
            return Ok((existing, false));
        }
        self.transaction_immediate(|db| db.add_lane_inner(&input, &issue))
    }

    fn add_lane_inner(&self, input: &NewLane<'_>, issue: &str) -> Result<(LaneRow, bool)> {
        if let Some(existing) = self.first_attempt(input.queue, issue)? {
            return Ok((existing, false));
        }
        let now = crate::util::now_ms();
        let inserted = self.conn().execute(
            "INSERT INTO lanes (queue, issue, model, reviewer, base, state, attempt,
                               brief_path, priority, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, 'queued', 0, ?6, ?7, ?8)
             ON CONFLICT(queue, issue, attempt) DO NOTHING",
            params![
                input.queue,
                issue,
                input.model,
                input.reviewer,
                input.base,
                input.brief_path,
                input.priority,
                now
            ],
        )? == 1;
        if inserted {
            let lane_id = self.conn().last_insert_rowid();
            self.conn().execute(
                "INSERT INTO lane_events (lane_id, at_ms, kind) VALUES (?1, ?2, 'queued')",
                params![lane_id, now],
            )?;
            let lane = self
                .lane(lane_id)?
                .ok_or_else(|| anyhow::anyhow!("lane row for {issue:?} vanished after insert"))?;
            return Ok((lane, true));
        }
        let lane = self
            .first_attempt(input.queue, issue)?
            .ok_or_else(|| anyhow::anyhow!("lane row for {issue:?} vanished after insert"))?;
        Ok((lane, false))
    }

    /// The first attempt for a canonical issue id. Issue keys compare
    /// using Unicode lowercase conversion, so `ÉQUIPE-1` and `équipe-1` share
    /// one lane while the stored spelling stays the canonical id every other
    /// roster table persists.
    fn first_attempt(&self, queue: &str, issue: &str) -> Result<Option<LaneRow>> {
        // Case-insensitive lookup for legacy or differently-cased spellings:
        // read only the identity columns in id order so the oldest
        // Unicode-equivalent row wins, then materialize only that row.
        let wanted = issue.to_lowercase();
        let matched_id = {
            let mut statement = self.conn().prepare(
                "SELECT id, issue FROM lanes
                 WHERE queue=?1 AND attempt=0
                 ORDER BY id",
            )?;
            let rows = statement.query_map([queue], |row| -> rusqlite::Result<(i64, String)> {
                Ok((row.get(0)?, row.get(1)?))
            })?;
            let mut matched_id = None;
            for row in rows {
                let (id, candidate) = row?;
                if candidate.to_lowercase() == wanted {
                    matched_id = Some(id);
                    break;
                }
            }
            matched_id
        };
        match matched_id {
            Some(id) => self.lane(id),
            None => Ok(None),
        }
    }

    /// Look up the first attempt for one normalized issue in a queue.
    pub fn lane_for_issue(&self, queue: &str, issue: &str) -> Result<Option<LaneRow>> {
        let issue = normalized_issue(issue)?;
        self.first_attempt(queue, &issue)
    }

    /// List every lane attempt, optionally restricted to one queue.
    pub fn lanes(&self, queue: Option<&str>) -> Result<Vec<LaneRow>> {
        let sql = if queue.is_some() {
            format!("SELECT {LANE_COLUMNS} FROM lanes WHERE queue=?1 ORDER BY id")
        } else {
            format!("SELECT {LANE_COLUMNS} FROM lanes ORDER BY id")
        };
        let mut statement = self.conn().prepare(&sql)?;
        let rows = if let Some(queue) = queue {
            statement.query_map([queue], read_row)?
        } else {
            statement.query_map([], read_row)?
        };
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Look up one lane attempt by its durable id.
    pub fn lane(&self, id: i64) -> Result<Option<LaneRow>> {
        let sql = format!("SELECT {LANE_COLUMNS} FROM lanes WHERE id=?1");
        Ok(self.conn().query_row(&sql, [id], read_row).optional()?)
    }

    /// Record the reviewed tip and the commit count above the lane's base.
    pub fn record_lane_review(
        &self,
        lane_id: i64,
        head_sha: &str,
        reviewed_head_sha: &str,
        commits_ahead: u32,
        verdict: ReviewVerdict,
    ) -> Result<()> {
        anyhow::ensure!(
            valid_sha(head_sha) && valid_sha(reviewed_head_sha),
            "invalid lane head SHA"
        );
        self.transaction_immediate(|db| {
            let existing: Option<(String, String, i64, String)> = db.conn().query_row(
                "SELECT head_sha, reviewed_head_sha, commits_ahead, review_verdict
                 FROM lane_verifications WHERE lane_id=?1",
                [lane_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            ).optional()?;
            if let Some((current_head, old_reviewed_head, old_commits, old_verdict)) = existing {
                anyhow::ensure!(current_head == head_sha, "lane head changed since review");
                if old_reviewed_head == reviewed_head_sha
                    && old_commits == i64::from(commits_ahead)
                    && ReviewVerdict::parse(&old_verdict) == Some(verdict)
                {
                    return Ok(());
                }
                db.conn().execute(
                    "UPDATE lane_verifications SET reviewed_head_sha=?1, commits_ahead=?2,
                       review_verdict=?3, state='reviewed', verifier_owner=NULL, lease_until_ms=NULL,
                       claimed_head_sha=NULL, result_exit_code=NULL, diagnostic=NULL, completed_ms=NULL
                     WHERE lane_id=?4",
                    params![reviewed_head_sha, i64::from(commits_ahead), verdict.as_str(), lane_id],
                )?;
            } else {
                let inserted = db.conn().execute(
                    "INSERT INTO lane_verifications
                       (lane_id, head_sha, reviewed_head_sha, commits_ahead, review_verdict, state)
                     SELECT ?1, ?2, ?3, ?4, ?5, 'reviewed' WHERE EXISTS(SELECT 1 FROM lanes WHERE id=?1)",
                    params![lane_id, head_sha, reviewed_head_sha, i64::from(commits_ahead), verdict.as_str()],
                )?;
                anyhow::ensure!(inserted == 1, "lane does not exist");
            }
            Ok(())
        })
    }

    /// Record an observed lane head and invalidate a claim or result when it moves.
    pub fn observe_lane_head(&self, lane_id: i64, head_sha: &str) -> Result<bool> {
        anyhow::ensure!(valid_sha(head_sha), "invalid lane head SHA");
        self.transaction_immediate(|db| {
            let changed = db.conn().execute(
                "UPDATE lane_verifications SET head_sha=?1, state='reviewed',
                   verifier_owner=NULL, lease_until_ms=NULL, claimed_head_sha=NULL,
                   result_exit_code=NULL, diagnostic=NULL, completed_ms=NULL
                 WHERE lane_id=?2 AND head_sha<>?1",
                params![head_sha, lane_id],
            )?;
            if changed == 1 {
                return Ok(true);
            }
            let exists: bool = db.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM lane_verifications WHERE lane_id=?1)",
                [lane_id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(exists, "lane review does not exist");
            Ok(false)
        })
    }

    /// Read the saved review and verification state for one lane.
    pub fn lane_verification(&self, lane_id: i64) -> Result<Option<LaneVerification>> {
        let sql = format!("SELECT {VERIFICATION_COLUMNS} FROM lane_verifications WHERE lane_id=?1");
        Ok(self
            .conn()
            .query_row(&sql, [lane_id], read_verification)
            .optional()?)
    }

    /// Atomically claim the newest eligible reviewed lane, recovering expired leases first.
    pub fn claim_lane_verification(
        &self,
        verifier_owner: &str,
        now_ms: i64,
        lease_until_ms: i64,
    ) -> Result<Option<VerificationClaim>> {
        anyhow::ensure!(
            !verifier_owner.is_empty()
                && verifier_owner.len() <= 256
                && !verifier_owner.chars().any(char::is_control),
            "invalid verifier owner"
        );
        if lease_until_ms <= now_ms {
            return Ok(None);
        }
        self.transaction_immediate(|db| {
            db.conn().execute(
                "UPDATE lane_verifications SET state='reviewed', verifier_owner=NULL,
                   lease_until_ms=NULL, claimed_head_sha=NULL
                 WHERE state='verifying' AND lease_until_ms<=?1",
                [now_ms],
            )?;
            let lane_id: Option<i64> = db
                .conn()
                .query_row(
                    "SELECT v.lane_id FROM lane_verifications v
                     JOIN lanes l ON l.id=v.lane_id
                     WHERE v.state='reviewed' AND v.commits_ahead>0
                       AND v.review_verdict IN ('ok', 'fixed') AND v.head_sha=v.reviewed_head_sha
                       AND v.claim_generation<9223372036854775807
                     ORDER BY l.created_ms DESC, v.lane_id DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(lane_id) = lane_id else {
                return Ok(None);
            };
            let changed = db.conn().execute(
                "UPDATE lane_verifications SET state='verifying', verifier_owner=?1,
                   claim_generation=claim_generation+1, lease_until_ms=?2, claimed_head_sha=head_sha,
                   result_exit_code=NULL, diagnostic=NULL, completed_ms=NULL
                 WHERE lane_id=?3 AND state='reviewed' AND commits_ahead>0
                   AND review_verdict IN ('ok', 'fixed') AND head_sha=reviewed_head_sha
                   AND claim_generation<9223372036854775807",
                params![verifier_owner, lease_until_ms, lane_id],
            )?;
            if changed != 1 {
                return Ok(None);
            }
            let claim = db.conn().query_row(
                "SELECT lane_id, claimed_head_sha, verifier_owner, claim_generation, lease_until_ms
                 FROM lane_verifications WHERE lane_id=?1",
                [lane_id],
                |row| {
                    Ok(VerificationClaim {
                        lane_id: row.get(0)?,
                        head_sha: row.get(1)?,
                        verifier_owner: row.get(2)?,
                        generation: row.get(3)?,
                        lease_until_ms: row.get(4)?,
                    })
                },
            )?;
            Ok(Some(claim))
        })
    }

    /// Complete a verifier claim only while its owner, generation, lease, and exact head remain current.
    pub fn complete_lane_verification(&self, result: &VerificationResult) -> Result<bool> {
        self.complete_lane_verification_with_clock(result, crate::util::now_ms)
    }

    fn complete_lane_verification_with_clock(
        &self,
        result: &VerificationResult,
        clock: impl FnOnce() -> i64,
    ) -> Result<bool> {
        let diagnostic = result
            .diagnostic
            .as_deref()
            .and_then(|text| filter_verification_diagnostic(text, 60));
        self.transaction_immediate(|db| {
            let now_ms = clock();
            let changed = db.conn().execute(
                "UPDATE lane_verifications SET state=?1, result_exit_code=?2, diagnostic=?3,
                   completed_ms=?4, verifier_owner=NULL, lease_until_ms=NULL
                 WHERE lane_id=?5 AND state='verifying' AND verifier_owner=?6
                   AND claim_generation=?7 AND lease_until_ms>?4
                   AND claimed_head_sha=?8 AND head_sha=?8 AND reviewed_head_sha=?8",
                params![
                    if result.exit_code == 0 {
                        "verified"
                    } else {
                        "verify-failed"
                    },
                    result.exit_code,
                    diagnostic,
                    now_ms,
                    result.claim.lane_id,
                    result.claim.verifier_owner,
                    result.claim.generation,
                    result.claim.head_sha,
                ],
            )?;
            Ok(changed == 1)
        })
    }
}

fn valid_sha(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The stored spelling is exactly `canonical_issue_id`, matching every other
/// roster table so exact-match joins against dispatch/pipeline rows hit.
fn normalized_issue(issue: &str) -> Result<String> {
    Ok(crate::pipeline_identity::canonical_issue_id(issue)?)
}

#[cfg(test)]
mod tests {
    use crate::db::{Db, NewLane, VerificationResult};
    use crate::lanes::ReviewVerdict;
    use rusqlite::params;

    #[test]
    fn adding_same_queue_issue_attempt_returns_existing_row_once() {
        let db = Db::open_memory().unwrap();
        let (first, inserted) = db
            .add_lane(NewLane {
                queue: "default",
                issue: "THE-2963",
                model: Some("coder"),
                reviewer: None,
                base: None,
                brief_path: None,
                priority: 5,
            })
            .unwrap();
        assert!(inserted);
        let (again, inserted) = db
            .add_lane(NewLane {
                queue: "default",
                issue: "THE-2963",
                model: Some("different"),
                reviewer: None,
                base: None,
                brief_path: None,
                priority: 9,
            })
            .unwrap();
        assert!(!inserted);
        assert_eq!(again.id, first.id);
        assert_eq!(again.model.as_deref(), Some("coder"));
        assert_eq!(db.lane(first.id).unwrap(), Some(first.clone()));
        assert_eq!(db.lanes(Some("default")).unwrap(), vec![first]);
        assert!(db.lane(i64::MAX).unwrap().is_none());
        let event_count: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM lane_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(event_count, 1);
    }

    #[test]
    fn equivalent_issue_spellings_share_one_attempt_and_event() {
        let db = Db::open_memory().unwrap();
        let (first, inserted) = db
            .add_lane(NewLane {
                queue: "default",
                issue: "THE-2963",
                model: None,
                reviewer: None,
                base: None,
                brief_path: None,
                priority: 0,
            })
            .unwrap();
        assert!(inserted);
        for alias in ["the-2963", "THE-2963 "] {
            let (row, inserted) = db
                .add_lane(NewLane {
                    queue: "default",
                    issue: alias,
                    model: None,
                    reviewer: None,
                    base: None,
                    brief_path: None,
                    priority: 0,
                })
                .unwrap();
            assert!(!inserted);
            assert_eq!(row.id, first.id);
        }
        assert_eq!(db.lanes(Some("default")).unwrap().len(), 1);
        let events: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM lane_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(events, 1);
    }

    fn lane(issue: &str) -> NewLane<'_> {
        NewLane {
            queue: "default",
            issue,
            model: None,
            reviewer: None,
            base: None,
            brief_path: None,
            priority: 0,
        }
    }

    #[test]
    fn stored_issue_is_the_canonical_issue_id() {
        let db = Db::open_memory().unwrap();
        for raw in [
            "plugin:acme:K-1",
            "linear:THE-1|account=work",
            " LINEAR:the-7 ",
        ] {
            let (row, inserted) = db.add_lane(lane(raw)).unwrap();
            assert!(inserted, "{raw}");
            assert_eq!(
                row.issue,
                crate::pipeline_identity::canonical_issue_id(raw).unwrap(),
                "{raw}"
            );
        }
        assert_eq!(
            db.lane_for_issue("default", "plugin:ACME:k-1")
                .unwrap()
                .map(|row| row.issue),
            Some("plugin:acme:K-1".to_string())
        );
    }

    #[test]
    fn issue_keys_dedup_case_insensitively_against_canonical_rows() {
        let db = Db::open_memory().unwrap();
        let (first, inserted) = db.add_lane(lane("linear:the-5|account=work")).unwrap();
        assert!(inserted);
        assert_eq!(first.issue, "linear:the-5|account=work");
        let (again, inserted) = db.add_lane(lane("LINEAR:THE-5|ACCOUNT=WORK")).unwrap();
        assert!(!inserted);
        assert_eq!(again.id, first.id);
        let (other_account, inserted) = db.add_lane(lane("linear:THE-5|account=home")).unwrap();
        assert!(inserted);
        assert_ne!(other_account.id, first.id);
        assert_eq!(db.lanes(Some("default")).unwrap().len(), 2);
    }

    #[test]
    fn unicode_case_variants_share_one_fresh_lane() {
        let db = Db::open_memory().unwrap();
        db.add_lane(lane("other-1")).unwrap();
        let (first, inserted) = db.add_lane(lane("équipe-7")).unwrap();
        assert!(inserted);
        assert_eq!(first.issue, "équipe-7");

        let (again, inserted) = db.add_lane(lane("ÉQUIPE-7")).unwrap();
        assert!(!inserted);
        assert_eq!(again.id, first.id);
        assert_eq!(db.lanes(Some("default")).unwrap().len(), 2);
        let event_count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM lane_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(event_count, 2);
    }

    #[test]
    fn unicode_case_lookup_reuses_legacy_uppercase_lane() {
        let db = Db::open_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO lanes (queue, issue, state, attempt, created_ms)
                 VALUES ('default', 'ÉQUIPE-7', 'queued', 0, 1)",
                [],
            )
            .unwrap();
        let legacy_id = db.conn().last_insert_rowid();
        db.conn()
            .execute(
                "INSERT INTO lane_events (lane_id, at_ms, kind)
                 VALUES (?1, 1, 'queued')",
                [legacy_id],
            )
            .unwrap();

        let (row, inserted) = db.add_lane(lane("équipe-7")).unwrap();
        assert!(!inserted);
        assert_eq!(row.id, legacy_id);
        // The legacy spelling cannot be recovered, so preserve it on the row.
        assert_eq!(row.issue, "ÉQUIPE-7");
        assert_eq!(db.lanes(Some("default")).unwrap().len(), 1);
        let event_count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM lane_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(event_count, 1);
    }

    #[test]
    fn unicode_equivalent_legacy_rows_resolve_to_oldest_lane() {
        let db = Db::open_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO lanes (queue, issue, state, attempt, created_ms)
                 VALUES ('default', 'ÉQUIPE-7', 'queued', 0, 1)",
                [],
            )
            .unwrap();
        let oldest_id = db.conn().last_insert_rowid();
        db.conn()
            .execute(
                "INSERT INTO lanes (queue, issue, state, attempt, created_ms)
                 VALUES ('default', 'équipe-7', 'queued', 0, 2)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO lane_events (lane_id, at_ms, kind)
                 VALUES (?1, 1, 'queued')",
                [oldest_id],
            )
            .unwrap();
        let events_before: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM lane_events", [], |row| row.get(0))
            .unwrap();

        for spelling in ["ÉQUIPE-7", "équipe-7"] {
            let row = db
                .lane_for_issue("default", spelling)
                .unwrap()
                .expect("legacy lane");
            assert_eq!(row.id, oldest_id, "{spelling}");
            let (row, inserted) = db.add_lane(lane(spelling)).unwrap();
            assert!(!inserted, "{spelling}");
            assert_eq!(row.id, oldest_id, "{spelling}");
            assert_eq!(row.issue, "ÉQUIPE-7", "{spelling}");
        }
        let events_after: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM lane_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(events_after, events_before);
        assert_eq!(db.lanes(Some("default")).unwrap().len(), 2);
    }

    #[test]
    fn exact_issue_lookup_does_not_read_unrelated_rows() {
        let db = Db::open_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO lanes (queue, issue, state, attempt, priority, created_ms)
                 VALUES ('default', 'BROKEN-1', 'queued', 0, X'FF', 1)",
                [],
            )
            .unwrap();
        let (first, _) = db.add_lane(lane("THE-1")).unwrap();
        assert_eq!(db.lane_for_issue("default", "THE-1").unwrap(), Some(first));
    }

    #[test]
    fn duplicate_add_lane_does_not_need_the_write_lock() {
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lanes-lock.db");
        let mut db = Db::open_at(&path).unwrap();
        let (first, inserted) = db.add_lane(lane("THE-1")).unwrap();
        assert!(inserted);
        let events_before: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM lane_events", [], |row| row.get(0))
            .unwrap();
        db.conn_mut().busy_timeout(Duration::ZERO).unwrap();

        let peer = rusqlite::Connection::open(&path).unwrap();
        peer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (again, inserted) = db.add_lane(lane("THE-1")).unwrap();
        assert!(!inserted);
        assert_eq!(again.id, first.id);
        let events_after: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM lane_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(events_after, events_before);
        peer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn persisted_lane_rows_survive_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lanes.db");
        let db = Db::open_at(&path).unwrap();
        let (row, inserted) = db
            .add_lane(NewLane {
                queue: "default",
                issue: "THE-2963",
                model: Some("coder"),
                reviewer: None,
                base: None,
                brief_path: None,
                priority: 1,
            })
            .unwrap();
        assert!(inserted);
        drop(db);
        let reopened = Db::open_at(&path).unwrap();
        assert_eq!(reopened.lane(row.id).unwrap(), Some(row));
    }

    fn reviewed_lane(
        db: &Db,
        issue: &str,
        verdict: ReviewVerdict,
        commits: u32,
        head: &str,
    ) -> i64 {
        let (lane, _) = db
            .add_lane(NewLane {
                queue: "default",
                issue,
                model: None,
                reviewer: None,
                base: None,
                brief_path: None,
                priority: 0,
            })
            .unwrap();
        db.record_lane_review(lane.id, head, head, commits, verdict)
            .unwrap();
        lane.id
    }

    #[test]
    fn concurrent_verifier_claims_select_one_lane_once() {
        use std::sync::{Arc, Barrier};

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("claims.db");
        let db = Db::open_at(&path).unwrap();
        reviewed_lane(&db, "THE-2963", ReviewVerdict::Ok, 1, &"a".repeat(40));
        drop(db);
        let barrier = Arc::new(Barrier::new(2));
        let handles = (0..2)
            .map(|index| {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let db = Db::open_at(&path).unwrap();
                    barrier.wait();
                    db.claim_lane_verification(&format!("verifier-{index}"), 10, 100)
                        .unwrap()
                })
            })
            .collect::<Vec<_>>();
        let claims = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(claims.iter().filter(|claim| claim.is_some()).count(), 1);
    }

    #[test]
    fn expired_claim_is_recovered_with_a_new_fencing_generation() {
        let db = Db::open_memory().unwrap();
        let id = reviewed_lane(&db, "THE-1", ReviewVerdict::Ok, 2, &"b".repeat(40));
        let first = db
            .claim_lane_verification("build-host-1", 1_000, 1_100)
            .unwrap()
            .unwrap();
        let second = db
            .claim_lane_verification("build-host-2", 1_100, 1_200)
            .unwrap()
            .unwrap();
        assert_eq!(second.lane_id, id);
        assert_eq!(second.verifier_owner, "build-host-2");
        assert!(second.generation > first.generation);
        assert!(
            !db.complete_lane_verification(&VerificationResult {
                claim: first,
                exit_code: 0,
                diagnostic: None,
            })
            .unwrap()
        );
        assert_eq!(
            db.lane_verification(id).unwrap().unwrap().state,
            "verifying"
        );
    }

    #[test]
    fn completion_at_lease_deadline_is_rejected_without_changing_owner_or_generation() {
        let db = Db::open_memory().unwrap();
        let id = reviewed_lane(&db, "THE-11", ReviewVerdict::Ok, 1, &"b".repeat(40));
        let claim = db
            .claim_lane_verification("build-host-1", 1_000, 1_100)
            .unwrap()
            .unwrap();
        assert!(
            !db.complete_lane_verification_with_clock(
                &VerificationResult {
                    claim: claim.clone(),
                    exit_code: 0,
                    diagnostic: None,
                },
                || 1_100,
            )
            .unwrap()
        );
        let saved = db.lane_verification(id).unwrap().unwrap();
        assert_eq!(saved.verifier_owner.as_deref(), Some("build-host-1"));
        assert_eq!(saved.claim_generation, claim.generation);
        assert_eq!(saved.lease_until_ms, Some(1_100));
        assert_eq!(saved.state, "verifying");
    }

    #[test]
    fn stale_completion_after_head_movement_is_refused() {
        let db = Db::open_memory().unwrap();
        let id = reviewed_lane(&db, "THE-2", ReviewVerdict::Ok, 1, &"c".repeat(40));
        let claim = db
            .claim_lane_verification("example-host", 10, 100)
            .unwrap()
            .unwrap();
        assert!(db.observe_lane_head(id, &"d".repeat(40)).unwrap());
        assert!(
            !db.complete_lane_verification(&VerificationResult {
                claim,
                exit_code: 0,
                diagnostic: None,
            })
            .unwrap()
        );
        let saved = db.lane_verification(id).unwrap().unwrap();
        assert_eq!(saved.state, "reviewed");
        assert!(saved.verifier_owner.is_none());
        assert!(
            db.claim_lane_verification("example-host", 30, 100)
                .unwrap()
                .is_none()
        );
        assert!(
            db.record_lane_review(id, &"c".repeat(40), &"c".repeat(40), 1, ReviewVerdict::Ok)
                .is_err()
        );
    }

    #[test]
    fn read_clamps_out_of_range_attempt_and_commits_ahead() {
        let db = Db::open_memory().unwrap();
        let (lane, inserted) = db.add_lane(lane("THE-10")).unwrap();
        assert!(inserted);
        db.conn()
            .execute(
                "UPDATE lanes SET attempt=?1 WHERE id=?2",
                params![i64::from(u32::MAX) + 1, lane.id],
            )
            .unwrap();
        assert_eq!(
            db.lane(lane.id).unwrap().unwrap().attempt,
            u32::MAX,
            "an out-of-range attempt must not wrap to zero"
        );

        let id = reviewed_lane(&db, "THE-11", ReviewVerdict::Ok, 1, &"5".repeat(40));
        db.conn()
            .execute(
                "UPDATE lane_verifications SET commits_ahead=?1 WHERE lane_id=?2",
                params![i64::from(u32::MAX) + 1, id],
            )
            .unwrap();
        assert_eq!(
            db.lane_verification(id).unwrap().unwrap().commits_ahead,
            u32::MAX,
            "an out-of-range commit count must not wrap to zero"
        );
    }

    #[test]
    fn claim_skips_a_generation_exhausted_lane_instead_of_blocking_others() {
        let db = Db::open_memory().unwrap();
        let exhausted = reviewed_lane(&db, "THE-8", ReviewVerdict::Ok, 1, &"3".repeat(40));
        let eligible = reviewed_lane(&db, "THE-9", ReviewVerdict::Ok, 1, &"4".repeat(40));
        db.conn()
            .execute(
                "UPDATE lane_verifications SET claim_generation=?1 WHERE lane_id=?2",
                params![i64::MAX, exhausted],
            )
            .unwrap();
        // Make the exhausted row the newest eligible lane so it is selected first.
        db.conn()
            .execute(
                "UPDATE lanes SET created_ms=CASE id WHEN ?1 THEN 200 WHEN ?2 THEN 100 END
                 WHERE id IN (?1, ?2)",
                params![exhausted, eligible],
            )
            .unwrap();
        let claim = db
            .claim_lane_verification("example-host", 10, 100)
            .unwrap()
            .unwrap();
        assert_eq!(claim.lane_id, eligible);
        assert_eq!(
            db.lane_verification(exhausted)
                .unwrap()
                .unwrap()
                .claim_generation,
            i64::MAX
        );
    }

    #[test]
    fn rejected_and_zero_commit_reviews_are_not_claimed() {
        let db = Db::open_memory().unwrap();
        reviewed_lane(&db, "THE-3", ReviewVerdict::Rejected, 3, &"e".repeat(40));
        reviewed_lane(&db, "THE-4", ReviewVerdict::Ok, 0, &"f".repeat(40));
        db.add_lane(NewLane {
            queue: "default",
            issue: "THE-12",
            model: None,
            reviewer: None,
            base: None,
            brief_path: None,
            priority: 0,
        })
        .unwrap();
        assert!(
            db.claim_lane_verification("example-host", 10, 100)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn verifier_claims_choose_the_newest_eligible_lane_first() {
        let db = Db::open_memory().unwrap();
        let older = reviewed_lane(&db, "THE-5", ReviewVerdict::Ok, 1, &"1".repeat(40));
        let newer = reviewed_lane(&db, "THE-6", ReviewVerdict::Fixed, 1, &"2".repeat(40));
        db.conn()
            .execute(
                "UPDATE lanes SET created_ms=CASE id WHEN ?1 THEN 200 WHEN ?2 THEN 100 END
                 WHERE id IN (?1, ?2)",
                params![older, newer],
            )
            .unwrap();
        let claim = db
            .claim_lane_verification("example-host", 10, 100)
            .unwrap()
            .unwrap();
        assert_eq!(claim.lane_id, older);
        assert_ne!(claim.lane_id, newer);
    }

    #[test]
    fn verification_diagnostic_filters_controls_and_caps_matching_lines() {
        assert_eq!(
            super::filter_verification_diagnostic(
                "noise\n\u{1b}[31merror[E0425]: missing name\u{1b}[0m\n --> src/main.rs:2:1\nwarning: unused\nhelp: ignored",
                2
            ),
            Some("error[E0425]: missing name\n--> src/main.rs:2:1".into())
        );
        assert_eq!(
            super::filter_verification_diagnostic("plain output", 60),
            None
        );
    }

    #[test]
    fn verification_diagnostic_redacts_credentials() {
        let token = format!("ghp_{}", "A1b2C3d4".repeat(5));
        let output = format!(
            "error: assertion failed for {token}\nerror: -----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----\n--> src/lib.rs:1:1"
        );
        let diagnostic = super::filter_verification_diagnostic(&output, 60).unwrap();
        assert!(diagnostic.contains("assertion failed"), "{diagnostic}");
        assert!(
            diagnostic.contains(crate::ci_log::REDACTION_MARKER),
            "{diagnostic}"
        );
        assert!(
            !diagnostic.contains(&token),
            "token stored verbatim: {diagnostic}"
        );
        assert!(
            !diagnostic.contains("ghp_"),
            "token prefix survived: {diagnostic}"
        );
        assert!(
            !diagnostic.contains("b3BlbnNzaC1rZXktdjEAAAAA"),
            "PEM body survived: {diagnostic}"
        );
        assert!(diagnostic.ends_with("--> src/lib.rs:1:1"), "{diagnostic}");
    }

    #[test]
    fn verification_diagnostic_bounds_ansi_heavy_input_and_normalizes_controls() {
        let ansi_heavy = format!("{}error: hidden", "\u{1b}[256C".repeat(20_000));
        assert_eq!(super::filter_verification_diagnostic(&ansi_heavy, 60), None);
        assert_eq!(
            super::filter_verification_diagnostic("error:\tbad\u{7} value\u{202e}", 60),
            Some("error: bad value\u{fffd}".into())
        );
        let utf8 = format!("error: {}", "é".repeat(9_000));
        let diagnostic = super::filter_verification_diagnostic(&utf8, 60).unwrap();
        assert!(diagnostic.len() <= super::MAX_VERIFICATION_DIAGNOSTIC_BYTES);
        assert!(diagnostic.ends_with('é'));
    }

    #[test]
    fn repeated_identical_review_preserves_live_claim_and_completed_result() {
        let db = Db::open_memory().unwrap();
        let head = "8".repeat(40);
        let id = reviewed_lane(&db, "THE-13", ReviewVerdict::Fixed, 1, &head);
        let claim = db
            .claim_lane_verification("example-host", 10, 100)
            .unwrap()
            .unwrap();
        db.record_lane_review(id, &head, &head, 1, ReviewVerdict::Fixed)
            .unwrap();
        assert_eq!(
            db.lane_verification(id)
                .unwrap()
                .unwrap()
                .verifier_owner
                .as_deref(),
            Some("example-host")
        );
        assert!(
            db.complete_lane_verification_with_clock(
                &VerificationResult {
                    claim,
                    exit_code: 0,
                    diagnostic: None,
                },
                || 20,
            )
            .unwrap()
        );
        let completed = db.lane_verification(id).unwrap().unwrap();
        db.record_lane_review(id, &head, &head, 1, ReviewVerdict::Fixed)
            .unwrap();
        assert_eq!(db.lane_verification(id).unwrap().unwrap(), completed);
        assert!(
            db.claim_lane_verification("example-host", 30, 100)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn verifier_completion_persists_exit_status_and_filtered_diagnostic() {
        let db = Db::open_memory().unwrap();
        let id = reviewed_lane(&db, "THE-7", ReviewVerdict::Ok, 1, &"7".repeat(40));
        let claim = db
            .claim_lane_verification("example-host", 10, 100)
            .unwrap()
            .unwrap();
        assert!(
            db.complete_lane_verification_with_clock(
                &VerificationResult {
                    claim,
                    exit_code: 101,
                    diagnostic: Some("compile failed\nerror: broken\n  --> src/lib.rs:1:1".into()),
                },
                || 20,
            )
            .unwrap()
        );
        let result = db.lane_verification(id).unwrap().unwrap();
        assert_eq!(result.state, "verify-failed");
        assert_eq!(result.result_exit_code, Some(101));
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("error: broken\n--> src/lib.rs:1:1")
        );
        assert_eq!(result.completed_ms, Some(20));
    }
}
