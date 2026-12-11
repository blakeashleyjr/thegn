//! Durable lane queue rows and their event log.

use crate::db::Db;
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
        attempt: row.get::<_, i64>(13)?.max(0) as u32,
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
    pub review_verdict: String,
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
    pub completed_ms: i64,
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
        commits_ahead: row.get::<_, i64>(3)?.max(0) as u32,
        review_verdict: row.get(4)?,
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

/// Keep only compiler diagnostics, strip terminal controls, and cap output lines.
pub fn filter_verification_diagnostic(input: &str, max_lines: usize) -> Option<String> {
    let mut stripped = Vec::with_capacity(input.len());
    crate::history::AnsiStripper::default().strip_into(input.as_bytes(), &mut stripped);
    let utf8 = String::from_utf8_lossy(&stripped);
    let clean = crate::terminal_text::log_text(&utf8);
    let mut kept = Vec::new();
    let mut kept_bytes = 0;
    for line in clean.lines() {
        let trimmed = line.trim_start();
        if !(trimmed.starts_with("error")
            || trimmed.starts_with("warning")
            || trimmed.starts_with("-->"))
            || kept.len() >= max_lines
        {
            continue;
        }
        let separator_bytes = if kept.is_empty() { 0 } else { 1 };
        let remaining = MAX_VERIFICATION_DIAGNOSTIC_BYTES
            .saturating_sub(kept_bytes.saturating_add(separator_bytes));
        if remaining == 0 {
            break;
        }
        let end = trimmed
            .char_indices()
            .map(|(index, character)| index + character.len_utf8())
            .take_while(|end| *end <= remaining)
            .last()
            .unwrap_or(0);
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

impl Db {
    /// Insert a queued lane attempt or return the existing (queue, issue, attempt) row.
    /// The boolean is true only when this call created the row.
    pub fn add_lane(&self, input: NewLane<'_>) -> Result<(LaneRow, bool)> {
        let issue = normalized_issue(input.issue)?;
        self.transaction_immediate(|db| db.add_lane_inner(&input, &issue))
    }

    fn add_lane_inner(&self, input: &NewLane<'_>, issue: &str) -> Result<(LaneRow, bool)> {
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
            let lane_id: i64 = self.conn().query_row(
                "SELECT id FROM lanes WHERE queue=?1 AND issue=?2 AND attempt=0",
                params![input.queue, issue],
                |row| row.get(0),
            )?;
            self.conn().execute(
                "INSERT INTO lane_events (lane_id, at_ms, kind) VALUES (?1, ?2, 'queued')",
                params![lane_id, now],
            )?;
        }
        let sql =
            format!("SELECT {LANE_COLUMNS} FROM lanes WHERE queue=?1 AND issue=?2 AND attempt=0");
        let lane = self
            .conn()
            .query_row(&sql, params![input.queue, issue], read_row)?;
        Ok((lane, inserted))
    }

    /// Look up the first attempt for one normalized issue in a queue.
    pub fn lane_for_issue(&self, queue: &str, issue: &str) -> Result<Option<LaneRow>> {
        let issue = normalized_issue(issue)?;
        let sql =
            format!("SELECT {LANE_COLUMNS} FROM lanes WHERE queue=?1 AND issue=?2 AND attempt=0");
        Ok(self
            .conn()
            .query_row(&sql, params![queue, issue], read_row)
            .optional()?)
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
        verdict: &str,
    ) -> Result<()> {
        anyhow::ensure!(
            valid_sha(head_sha) && valid_sha(reviewed_head_sha),
            "invalid lane head SHA"
        );
        anyhow::ensure!(
            !verdict.is_empty()
                && verdict.len() <= 64
                && verdict
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
            "invalid lane review verdict"
        );
        self.transaction_immediate(|db| {
            let changed = db.conn().execute(
                "INSERT INTO lane_verifications
                   (lane_id, head_sha, reviewed_head_sha, commits_ahead, review_verdict, state,
                    verifier_owner, lease_until_ms, claimed_head_sha, result_exit_code, diagnostic,
                    completed_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'reviewed', NULL, NULL, NULL, NULL, NULL, NULL)
                 ON CONFLICT(lane_id) DO UPDATE SET
                   head_sha=excluded.head_sha, reviewed_head_sha=excluded.reviewed_head_sha,
                   commits_ahead=excluded.commits_ahead, review_verdict=excluded.review_verdict,
                   state='reviewed', verifier_owner=NULL, lease_until_ms=NULL,
                   claimed_head_sha=NULL, result_exit_code=NULL, diagnostic=NULL, completed_ms=NULL
                 WHERE EXISTS(SELECT 1 FROM lanes WHERE id=?1)",
                params![
                    lane_id,
                    head_sha,
                    reviewed_head_sha,
                    i64::from(commits_ahead),
                    verdict
                ],
            )?;
            anyhow::ensure!(changed == 1, "lane does not exist");
            Ok(())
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
                       AND v.review_verdict='approve' AND v.head_sha=v.reviewed_head_sha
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
                   AND review_verdict='approve' AND head_sha=reviewed_head_sha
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
        let diagnostic = result
            .diagnostic
            .as_deref()
            .and_then(|text| filter_verification_diagnostic(text, 60));
        self.transaction_immediate(|db| {
            let changed = db.conn().execute(
                "UPDATE lane_verifications SET state=?1, result_exit_code=?2, diagnostic=?3,
                   completed_ms=?4, verifier_owner=NULL, lease_until_ms=NULL
                 WHERE lane_id=?5 AND state='verifying' AND verifier_owner=?6
                   AND claim_generation=?7 AND lease_until_ms>?4
                   AND claimed_head_sha=?8 AND head_sha=?8 AND reviewed_head_sha=?8",
                params![
                    if result.exit_code == 0 { "verified" } else { "verify-failed" },
                    result.exit_code,
                    diagnostic,
                    result.completed_ms,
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
    (value.len() == 40 || value.len() == 64)
        && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn normalized_issue(issue: &str) -> Result<String> {
    let canonical = crate::pipeline_identity::canonical_issue_id(issue)?;
    let (provider, key) = crate::pipeline_identity::split_issue_id(&canonical);
    let key = key.to_uppercase();
    Ok(match provider {
        Some(provider) => format!("{provider}:{key}"),
        None => key,
    })
}

#[cfg(test)]
mod tests {
    use crate::db::{Db, NewLane};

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

    fn reviewed_lane(db: &Db, issue: &str, verdict: &str, commits: u32, head: &str) -> i64 {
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
        reviewed_lane(&db, "THE-2963", "approve", 1, &"a".repeat(40));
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
        let id = reviewed_lane(&db, "THE-1", "approve", 2, &"b".repeat(40));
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
        assert!(!db
            .complete_lane_verification(&VerificationResult {
                claim: first,
                exit_code: 0,
                diagnostic: None,
                completed_ms: 1_101,
            })
            .unwrap());
        assert_eq!(db.lane_verification(id).unwrap().unwrap().state, "verifying");
    }

    #[test]
    fn stale_completion_after_head_movement_is_refused() {
        let db = Db::open_memory().unwrap();
        let id = reviewed_lane(&db, "THE-2", "approve", 1, &"c".repeat(40));
        let claim = db
            .claim_lane_verification("example-host", 10, 100)
            .unwrap()
            .unwrap();
        db.conn()
            .execute(
                "UPDATE lane_verifications SET head_sha=?1 WHERE lane_id=?2",
                params!["d".repeat(40), id],
            )
            .unwrap();
        assert!(!db
            .complete_lane_verification(&VerificationResult {
                claim,
                exit_code: 0,
                diagnostic: None,
                completed_ms: 20,
            })
            .unwrap());
        assert_eq!(db.lane_verification(id).unwrap().unwrap().state, "verifying");
    }

    #[test]
    fn rejected_and_zero_commit_reviews_are_not_claimed() {
        let db = Db::open_memory().unwrap();
        reviewed_lane(&db, "THE-3", "request_changes", 3, &"e".repeat(40));
        reviewed_lane(&db, "THE-4", "approve", 0, &"f".repeat(40));
        assert!(db
            .claim_lane_verification("example-host", 10, 100)
            .unwrap()
            .is_none());
    }

    #[test]
    fn verifier_claims_choose_the_newest_eligible_lane_first() {
        let db = Db::open_memory().unwrap();
        let older = reviewed_lane(&db, "THE-5", "approve", 1, &"1".repeat(40));
        let newer = reviewed_lane(&db, "THE-6", "approve", 1, &"2".repeat(40));
        let claim = db
            .claim_lane_verification("example-host", 10, 100)
            .unwrap()
            .unwrap();
        assert_eq!(claim.lane_id, newer);
        assert_ne!(claim.lane_id, older);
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
        assert_eq!(super::filter_verification_diagnostic("plain output", 60), None);
    }

    #[test]
    fn verifier_completion_persists_exit_status_and_filtered_diagnostic() {
        let db = Db::open_memory().unwrap();
        let id = reviewed_lane(&db, "THE-7", "approve", 1, &"7".repeat(40));
        let claim = db
            .claim_lane_verification("example-host", 10, 100)
            .unwrap()
            .unwrap();
        assert!(db
            .complete_lane_verification(&VerificationResult {
                claim,
                exit_code: 101,
                diagnostic: Some("compile failed\nerror: broken\n  --> src/lib.rs:1:1".into()),
                completed_ms: 20,
            })
            .unwrap());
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
