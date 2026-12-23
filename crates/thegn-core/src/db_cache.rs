//! TTL'd read-through caches (the embedded-SQLite [`CacheStore`] impl): PR
//! status, CI runs, per-repo open-PRs-by-branch, issue-tracker payloads, the
//! unified "My Work" feed, and the per-worktree diff/commit/test/LOC snapshots
//! that feed the panel's instant paint.
//!
//! These are pure caches — best-effort, `git`/live-API is the source of truth.
//! Sibling `impl` block (via the `conn()` accessor) so the pinned `db.rs` only
//! carries the schema DDL, not these bodies. A server backend would implement
//! [`CacheStore`] against Postgres for shared, multi-user cache state.

use anyhow::Result;
use rusqlite::{OptionalExtension, params};

use crate::db::Db;
use crate::store::CacheStore;
use crate::util;

impl CacheStore for Db {
    fn get_pr_cache(&self, worktree: &str) -> Result<Option<(String, i64)>> {
        let r = self
            .conn()
            .query_row(
                "SELECT json, fetched_at FROM pr_cache WHERE worktree=?1",
                params![worktree],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .ok(); // best-effort: pure cache read (module doc): a failed read is a miss; the live source repopulates
        Ok(r)
    }

    fn list_pr_cache(&self) -> Result<Vec<(String, String, i64)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT worktree, json, fetched_at FROM pr_cache")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    fn put_pr_cache(&self, worktree: &str, branch: &str, json: &str) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO pr_cache(worktree,branch,json,fetched_at)
               VALUES(?1,?2,?3,?4)
               ON CONFLICT(worktree) DO UPDATE SET branch=?2, json=?3, fetched_at=?4
               WHERE pr_cache.branch IS NOT excluded.branch OR pr_cache.json IS NOT excluded.json"#,
            params![worktree, branch, json, util::now()],
        )?;
        Ok(())
    }

    fn put_pr_cache_if(
        &self,
        worktree: &str,
        branch: &str,
        json: &str,
        expected: Option<(&str, i64)>,
    ) -> Result<bool> {
        let changed = match expected {
            None => self.conn().execute(
                r#"INSERT INTO pr_cache(worktree,branch,json,fetched_at)
                   VALUES(?1,?2,?3,?4)
                   ON CONFLICT(worktree) DO UPDATE SET branch=excluded.branch,
                       json=excluded.json, fetched_at=excluded.fetched_at
                   WHERE typeof(pr_cache.json) <> 'text'
                      OR typeof(pr_cache.fetched_at) <> 'integer'"#,
                params![worktree, branch, json, util::now()],
            )?,
            Some((old_json, old_at)) => self.conn().execute(
                r#"UPDATE pr_cache SET branch=?1, json=?2, fetched_at=?3
                   WHERE worktree=?4 AND json=?5 AND fetched_at=?6
                     AND (branch IS NOT ?1 OR json IS NOT ?2)"#,
                params![branch, json, util::now(), worktree, old_json, old_at],
            )?,
        };
        Ok(changed == 1)
    }

    fn get_kaneo_token(&self, base_url: &str) -> Result<Option<(String, i64)>> {
        let r = self
            .conn()
            .query_row(
                "SELECT token, fetched_at FROM kaneo_auth WHERE base_url=?1",
                params![base_url],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .ok(); // best-effort: pure cache read (module doc): a failed read is a miss; the live source repopulates
        Ok(r)
    }

    fn put_kaneo_token(&self, base_url: &str, token: &str) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO kaneo_auth(base_url,token,fetched_at)
               VALUES(?1,?2,?3)
               ON CONFLICT(base_url) DO UPDATE SET token=?2, fetched_at=?3"#,
            params![base_url, token, util::now()],
        )?;
        Ok(())
    }

    fn delete_kaneo_token(&self, base_url: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM kaneo_auth WHERE base_url=?1",
            params![base_url],
        )?;
        Ok(())
    }

    fn get_ci_cache(&self, worktree: &str) -> Result<Option<(String, i64)>> {
        let r = self
            .conn()
            .query_row(
                "SELECT json, fetched_at FROM ci_runs_cache WHERE worktree=?1",
                params![worktree],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .ok(); // best-effort: pure cache read (module doc): a failed read is a miss; the live source repopulates
        Ok(r)
    }

    fn get_ci_cache_entry(&self, worktree: &str) -> Result<Option<(String, String, i64)>> {
        let r = self
            .conn()
            .query_row(
                "SELECT json, branch, fetched_at FROM ci_runs_cache WHERE worktree=?1",
                params![worktree],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .ok(); // best-effort: pure cache read (module doc): a failed read is a miss; the live source repopulates
        Ok(r)
    }

    fn put_ci_cache(&self, worktree: &str, branch: &str, json: &str) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO ci_runs_cache(worktree,branch,json,fetched_at)
               VALUES(?1,?2,?3,?4)
               ON CONFLICT(worktree) DO UPDATE SET branch=?2, json=?3, fetched_at=?4"#,
            params![worktree, branch, json, util::now()],
        )?;
        Ok(())
    }

    fn get_ci_log(
        &self,
        worktree: &str,
        run_id: &str,
        job_id: &str,
    ) -> Result<Option<crate::ci_log::CiLogEntry>> {
        self.get_ci_log_entry(worktree, run_id, job_id)
    }

    fn get_ci_log_for_attempt(
        &self,
        worktree: &str,
        run_id: &str,
        job_id: &str,
        attempt: Option<u64>,
    ) -> Result<Option<crate::ci_log::CiLogEntry>> {
        self.get_ci_log_entry_for_attempt(worktree, run_id, job_id, attempt)
    }

    fn list_ci_logs(&self, worktree: &str) -> Result<Vec<crate::ci_log::CiLogEntry>> {
        self.list_ci_log_entries(worktree)
    }

    fn put_ci_log(&self, entry: &crate::ci_log::CiLogEntry) -> Result<()> {
        self.put_ci_log_entry(entry)
    }

    fn retain_ci_logs(&self, worktree: &str, run_ids: &[String]) -> Result<usize> {
        self.retain_ci_log_runs(worktree, run_ids)
    }

    fn record_ci_run_failed_job(
        &self,
        worktree: &str,
        run_id: &str,
        job_id: &str,
        job_name: &str,
    ) -> Result<()> {
        Db::record_ci_run_failed_job(self, worktree, run_id, job_id, job_name)
    }

    fn list_ci_run_failed_jobs(&self, worktree: &str, run_id: &str) -> Result<Vec<String>> {
        Db::list_ci_run_failed_jobs(self, worktree, run_id)
    }

    fn claim_ci_autofix(&self, candidate: &crate::ci_log::CiLogCandidate) -> Result<bool> {
        Db::claim_ci_autofix(self, candidate)
    }

    fn get_pr_branch_cache(&self, repo_root: &str) -> Result<Option<(String, i64)>> {
        let r = self
            .conn()
            .query_row(
                "SELECT json, fetched_at FROM pr_branch_cache WHERE repo_root=?1",
                params![repo_root],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .ok(); // best-effort: pure cache read (module doc): a failed read is a miss; the live source repopulates
        Ok(r)
    }

    fn put_pr_branch_cache(&self, repo_root: &str, json: &str) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO pr_branch_cache(repo_root,json,fetched_at)
               VALUES(?1,?2,?3)
               ON CONFLICT(repo_root) DO UPDATE SET json=?2, fetched_at=?3"#,
            params![repo_root, json, util::now()],
        )?;
        Ok(())
    }

    fn get_open_pr_counts_by_branch(
        &self,
        repo_root: &str,
    ) -> Result<std::collections::BTreeMap<String, usize>> {
        let mut counts = std::collections::BTreeMap::new();
        let Some((json, _)) = self.get_pr_branch_cache(repo_root)? else {
            return Ok(counts);
        };
        for pr in crate::forge::model::parse_pr_headers(&json) {
            if pr.state.eq_ignore_ascii_case("open") {
                *counts.entry(pr.head_ref).or_insert(0) += 1;
            }
        }
        Ok(counts)
    }

    /// Each branch's open PR **number**, for branches with exactly one open
    /// PR (the sidebar's compact `⬡N` chip names a single PR; a multi-PR
    /// branch falls back to the count form via
    /// [`Self::get_open_pr_counts_by_branch`]).
    fn get_open_pr_numbers_by_branch(
        &self,
        repo_root: &str,
    ) -> Result<std::collections::BTreeMap<String, u64>> {
        let mut numbers: std::collections::BTreeMap<String, Option<u64>> = Default::default();
        let Some((json, _)) = self.get_pr_branch_cache(repo_root)? else {
            return Ok(Default::default());
        };
        for pr in crate::forge::model::parse_pr_headers(&json) {
            if pr.state.eq_ignore_ascii_case("open") {
                // Second open PR on the branch ⇒ ambiguous ⇒ None.
                numbers
                    .entry(pr.head_ref)
                    .and_modify(|n| *n = None)
                    .or_insert(Some(pr.number));
            }
        }
        Ok(numbers
            .into_iter()
            .filter_map(|(b, n)| n.map(|n| (b, n)))
            .collect())
    }

    fn get_issue_cache(
        &self,
        repo_root: &str,
        provider: &str,
        account: &str,
    ) -> Result<Option<(String, i64)>> {
        let r = self
            .conn()
            .query_row(
                "SELECT json, fetched_at FROM issue_cache \
                 WHERE repo_root=?1 AND provider=?2 AND account=?3",
                params![repo_root, provider, account],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .ok(); // best-effort: pure cache read (module doc): a failed read is a miss; the live source repopulates
        Ok(r)
    }

    fn get_all_issue_cache(&self, repo_root: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT provider, json FROM issue_cache WHERE repo_root=?1")?;
        let rows = stmt.query_map(params![repo_root], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    fn get_all_issue_cache_with_accounts(
        &self,
        repo_root: &str,
    ) -> Result<Vec<(String, String, String)>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT provider, account, json FROM issue_cache WHERE repo_root=?1")?;
        let rows = stmt.query_map(params![repo_root], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    fn put_issue_cache(
        &self,
        repo_root: &str,
        provider: &str,
        account: &str,
        json: &str,
    ) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO issue_cache(repo_root,provider,account,json,fetched_at)
               VALUES(?1,?2,?3,?4,?5)
               ON CONFLICT(repo_root,provider,account) DO UPDATE SET json=?4, fetched_at=?5
               WHERE issue_cache.json IS NOT excluded.json"#,
            params![repo_root, provider, account, json, util::now()],
        )?;
        Ok(())
    }

    fn get_my_work_cache(&self, scope: &str) -> Result<Option<(String, i64)>> {
        let r = self
            .conn()
            .query_row(
                "SELECT json, fetched_at FROM my_work_cache WHERE scope=?1",
                params![scope],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .ok(); // best-effort: pure cache read (module doc): a failed read is a miss; the live source repopulates
        Ok(r)
    }

    fn put_my_work_cache(&self, scope: &str, json: &str) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO my_work_cache(scope,json,fetched_at)
               VALUES(?1,?2,?3)
               ON CONFLICT(scope) DO UPDATE SET json=excluded.json, fetched_at=excluded.fetched_at
               WHERE my_work_cache.json IS NOT excluded.json"#,
            params![scope, json, util::now()],
        )?;
        Ok(())
    }

    fn get_diff_cache(&self, worktree: &str) -> Result<Option<(String, i64)>> {
        let r = self
            .conn()
            .query_row(
                "SELECT files, fetched_at FROM diff_cache WHERE worktree=?1",
                params![worktree],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .ok(); // best-effort: pure cache read (module doc): a failed read is a miss; the live source repopulates
        Ok(r)
    }

    fn put_diff_cache(&self, worktree: &str, files: &str) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO diff_cache(worktree,files,fetched_at)
               VALUES(?1,?2,?3)
               ON CONFLICT(worktree) DO UPDATE SET files=?2, fetched_at=?3
               WHERE diff_cache.files IS NOT excluded.files"#,
            params![worktree, files, util::now()],
        )?;
        Ok(())
    }

    fn get_commit_cache(&self, worktree: &str) -> Result<Option<(String, i64)>> {
        let r = self
            .conn()
            .query_row(
                "SELECT json, fetched_at FROM commit_cache WHERE worktree=?1",
                params![worktree],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .ok(); // best-effort: pure cache read (module doc): a failed read is a miss; the live source repopulates
        Ok(r)
    }

    fn put_commit_cache(&self, worktree: &str, json: &str) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO commit_cache(worktree,json,fetched_at)
               VALUES(?1,?2,?3)
               ON CONFLICT(worktree) DO UPDATE SET json=?2, fetched_at=?3
               WHERE commit_cache.json IS NOT excluded.json"#,
            params![worktree, json, util::now()],
        )?;
        Ok(())
    }

    fn get_test_cache(&self, worktree: &str) -> Result<Option<(String, i64)>> {
        let r = self
            .conn()
            .query_row(
                "SELECT json, fetched_at FROM test_cache WHERE worktree=?1",
                params![worktree],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .ok(); // best-effort: pure cache read (module doc): a failed read is a miss; the live source repopulates
        Ok(r)
    }

    fn put_test_cache(&self, worktree: &str, json: &str) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO test_cache(worktree,json,fetched_at)
               VALUES(?1,?2,?3)
               ON CONFLICT(worktree) DO UPDATE SET json=?2, fetched_at=?3
               WHERE test_cache.json IS NOT excluded.json"#,
            params![worktree, json, util::now()],
        )?;
        Ok(())
    }

    fn get_pr_review_cache(
        &self,
        worktree: &str,
    ) -> Result<Option<crate::review::PrReviewSnapshot>> {
        let row = self
            .conn()
            .query_row(
                "SELECT branch, pr_number, head_oid, json, fetched_at
                 FROM pr_review_cache WHERE worktree=?1",
                params![worktree],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                },
            )
            .ok(); // best-effort: a corrupt/missing cache row is a miss; the forge repopulates
        let Some((branch, pr_number, head_oid, json, fetched_at)) = row else {
            return Ok(None);
        };
        let Ok(mut snapshot) = serde_json::from_str::<crate::review::PrReviewSnapshot>(&json)
        else {
            return Ok(None);
        };
        snapshot.diff.clear_malformed_hunk_anchors();
        if snapshot.worktree_key != worktree
            || snapshot.branch != branch
            || u64::try_from(pr_number).ok() != Some(snapshot.pr_number)
            || snapshot.head_oid != head_oid
        {
            return Ok(None);
        }
        snapshot.fetched_at = fetched_at;
        Ok(Some(snapshot))
    }

    fn put_pr_review_cache(&self, snapshot: &crate::review::PrReviewSnapshot) -> Result<()> {
        let existing_json: Option<String> = self
            .conn()
            .query_row(
                "SELECT json FROM pr_review_cache WHERE worktree=?1",
                params![snapshot.worktree_key],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(existing_json) = existing_json
            && let Ok(mut existing) =
                serde_json::from_str::<crate::review::PrReviewSnapshot>(&existing_json)
        {
            let mut incoming = snapshot.clone();
            existing.fetched_at = 0;
            incoming.fetched_at = 0;
            if existing == incoming {
                return Ok(());
            }
        }
        let fetched_at = util::now();
        let mut cached = snapshot.clone();
        cached.fetched_at = fetched_at;
        let json = serde_json::to_string(&cached)?;
        self.conn().execute(
            r#"INSERT INTO pr_review_cache(worktree,branch,pr_number,head_oid,json,fetched_at)
               VALUES(?1,?2,?3,?4,?5,?6)
               ON CONFLICT(worktree) DO UPDATE SET
                 branch=?2, pr_number=?3, head_oid=?4, json=?5, fetched_at=?6
               WHERE pr_review_cache.branch IS NOT excluded.branch
                  OR pr_review_cache.pr_number IS NOT excluded.pr_number
                  OR pr_review_cache.head_oid IS NOT excluded.head_oid
                  OR pr_review_cache.json IS NOT excluded.json"#,
            params![
                cached.worktree_key,
                cached.branch,
                cached.pr_number as i64,
                cached.head_oid,
                json,
                fetched_at
            ],
        )?;
        Ok(())
    }

    fn get_loc_cache_entry(&self, worktree: &str) -> Result<Option<(String, i64)>> {
        let r = self
            .conn()
            .query_row(
                "SELECT report_json, fetched_at FROM loc_cache \
                 WHERE worktree=?1 AND report_json IS NOT NULL",
                params![worktree],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .ok(); // best-effort: pure cache read (module doc): a failed read is a miss; the live source repopulates
        Ok(r)
    }

    fn put_loc_cache(&self, worktree: &str, total: usize, report_json: &str) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO loc_cache(worktree,loc,report_json,fetched_at)
               VALUES(?1,?2,?3,?4)
               ON CONFLICT(worktree) DO UPDATE SET loc=?2, report_json=?3, fetched_at=?4
               WHERE loc_cache.loc IS NOT excluded.loc
                  OR loc_cache.report_json IS NOT excluded.report_json"#,
            params![worktree, total as i64, report_json, util::now()],
        )?;
        Ok(())
    }

    fn all_loc_cache_stamps(&self) -> Result<std::collections::HashMap<String, i64>> {
        let mut stmt = self
            .conn()
            .prepare("SELECT worktree, COALESCE(fetched_at,0) FROM loc_cache")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut map = std::collections::HashMap::new();
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        Ok(map)
    }

    fn delete_loc_cache(&self, worktree: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM loc_cache WHERE worktree=?1", params![worktree])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_ci_run_revalidation_advances_fetched_at() {
        use crate::store::CacheStore;

        let db = Db::open_memory().unwrap();
        let payload = "{\"runs\":[{\"id\":\"run-1\"}]}";
        db.put_ci_cache("/wt/ci", "main", payload).unwrap();
        let ttl_secs = 3600;
        let expired_at = util::now() - ttl_secs as i64;
        db.conn()
            .execute(
                "UPDATE ci_runs_cache SET fetched_at=?1 WHERE worktree=?2",
                params![expired_at, "/wt/ci"],
            )
            .unwrap();

        db.put_ci_cache("/wt/ci", "main", payload).unwrap();

        let (_, fetched_at) = db.get_ci_cache("/wt/ci").unwrap().unwrap();
        assert!(fetched_at > expired_at);
        assert!(crate::time_policy::is_fresh(
            util::now(),
            Some(fetched_at),
            ttl_secs
        ));
    }

    #[test]
    fn review_cache_round_trips_as_one_identity_bearing_snapshot() {
        let db = Db::open_memory().unwrap();
        let snapshot = crate::review::PrReviewSnapshot {
            worktree_key: "/wt/review".into(),
            branch: "feature".into(),
            pr_number: 27,
            head_oid: "abc".into(),
            ..Default::default()
        };
        db.put_pr_review_cache(&snapshot).unwrap();
        let got = db
            .get_pr_review_cache("/wt/review")
            .unwrap()
            .expect("cached snapshot");
        assert_eq!(got.worktree_key, snapshot.worktree_key);
        assert_eq!(got.branch, snapshot.branch);
        assert_eq!(got.pr_number, snapshot.pr_number);
        assert_eq!(got.head_oid, snapshot.head_oid);
        assert!(got.fetched_at > 0);
    }

    #[test]
    fn review_cache_clears_legacy_anchors_for_malformed_hunk_headers() {
        use crate::forge::model::{DiffFile, DiffHunk, DiffLine, DiffLineKind};

        let db = Db::open_memory().unwrap();
        let snapshot = crate::review::PrReviewSnapshot {
            worktree_key: "/wt/review".into(),
            branch: "feature".into(),
            pr_number: 27,
            head_oid: "abc".into(),
            diff: crate::forge::model::PrDiff {
                files: vec![DiffFile {
                    path: "src/lib.rs".into(),
                    old_path: None,
                    is_submodule: false,
                    hunks: vec![
                        DiffHunk {
                            header: "@@ -10,1 +10,1 @@".into(),
                            lines: vec![DiffLine {
                                kind: DiffLineKind::Add,
                                text: "valid".into(),
                                new_lineno: Some(10),
                                old_lineno: None,
                            }],
                        },
                        DiffHunk {
                            header: "@@ garbage @@".into(),
                            lines: vec![DiffLine {
                                kind: DiffLineKind::Add,
                                text: "legacy".into(),
                                new_lineno: Some(11),
                                old_lineno: Some(10),
                            }],
                        },
                    ],
                }],
            },
            ..Default::default()
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        db.conn()
            .execute(
                "INSERT INTO pr_review_cache(worktree,branch,pr_number,head_oid,json,fetched_at)
                 VALUES(?1,?2,?3,?4,?5,?6)",
                params!["/wt/review", "feature", 27_i64, "abc", json, 123_i64],
            )
            .unwrap();

        let loaded = db.get_pr_review_cache("/wt/review").unwrap().unwrap();
        let hunks = &loaded.diff.files[0].hunks;
        assert_eq!(hunks[0].lines[0].new_lineno, Some(10));
        assert_eq!(hunks[1].header, "@@ garbage @@");
        assert_eq!(hunks[1].lines[0].old_lineno, None);
        assert_eq!(hunks[1].lines[0].new_lineno, None);
        assert_eq!(hunks[1].lines[0].text, "legacy");
        assert_eq!(loaded.fetched_at, 123);
    }

    #[test]
    fn review_cache_clears_legacy_anchors_after_overflowing_hunks() {
        use crate::forge::model::{DiffFile, DiffHunk, DiffLine, DiffLineKind};

        let db = Db::open_memory().unwrap();
        let max = u64::MAX;
        let snapshot = crate::review::PrReviewSnapshot {
            worktree_key: "/wt/review".into(),
            branch: "feature".into(),
            pr_number: 27,
            head_oid: "abc".into(),
            diff: crate::forge::model::PrDiff {
                files: vec![DiffFile {
                    path: "src/lib.rs".into(),
                    old_path: None,
                    is_submodule: false,
                    hunks: vec![
                        DiffHunk {
                            header: format!("@@ -1 +{max} @@"),
                            lines: vec![
                                DiffLine {
                                    kind: DiffLineKind::Add,
                                    text: "one".into(),
                                    new_lineno: Some(max),
                                    old_lineno: None,
                                },
                                DiffLine {
                                    kind: DiffLineKind::Add,
                                    text: "two".into(),
                                    new_lineno: Some(0),
                                    old_lineno: None,
                                },
                                DiffLine {
                                    kind: DiffLineKind::Add,
                                    text: "three".into(),
                                    new_lineno: Some(1),
                                    old_lineno: None,
                                },
                            ],
                        },
                        DiffHunk {
                            header: "@@ -2 +2 @@".into(),
                            lines: vec![DiffLine {
                                kind: DiffLineKind::Add,
                                text: "later".into(),
                                new_lineno: Some(2),
                                old_lineno: None,
                            }],
                        },
                    ],
                }],
            },
            ..Default::default()
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        db.conn()
            .execute(
                "INSERT INTO pr_review_cache(worktree,branch,pr_number,head_oid,json,fetched_at)
                 VALUES(?1,?2,?3,?4,?5,?6)",
                params!["/wt/review", "feature", 27_i64, "abc", json, 123_i64],
            )
            .unwrap();

        let loaded = db.get_pr_review_cache("/wt/review").unwrap().unwrap();
        let hunks = &loaded.diff.files[0].hunks;
        assert_eq!(hunks[0].lines[0].new_lineno, Some(max));
        assert_eq!(hunks[0].lines[1].old_lineno, None);
        assert_eq!(hunks[0].lines[1].new_lineno, None);
        assert_eq!(hunks[0].lines[2].old_lineno, None);
        assert_eq!(hunks[0].lines[2].new_lineno, None);
        assert_eq!(hunks[0].lines[2].text, "three");
        assert_eq!(hunks[1].lines[0].old_lineno, None);
        assert_eq!(hunks[1].lines[0].new_lineno, Some(2));
        assert_eq!(hunks[1].lines[0].text, "later");
        assert_eq!(loaded.fetched_at, 123);
    }

    #[test]
    fn unchanged_review_snapshot_keeps_its_write_stamp() {
        let db = Db::open_memory().unwrap();
        let snapshot = crate::review::PrReviewSnapshot {
            worktree_key: "/wt/review".into(),
            branch: "feature".into(),
            pr_number: 27,
            head_oid: "abc".into(),
            ..Default::default()
        };
        db.put_pr_review_cache(&snapshot).unwrap();
        db.conn()
            .execute(
                "UPDATE pr_review_cache SET fetched_at=-123 WHERE worktree='/wt/review'",
                [],
            )
            .unwrap();

        db.put_pr_review_cache(&snapshot).unwrap();

        let stamp: i64 = db
            .conn()
            .query_row(
                "SELECT fetched_at FROM pr_review_cache WHERE worktree='/wt/review'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stamp, -123);
    }

    #[test]
    fn list_pr_cache_returns_every_row() {
        let db = Db::open_memory().unwrap();
        assert!(db.list_pr_cache().unwrap().is_empty());
        db.put_pr_cache("/wt/a", "br-a", "{\"n\":1}").unwrap();
        db.put_pr_cache("/wt/b", "br-b", "{\"n\":2}").unwrap();
        db.put_pr_cache("/wt/a", "br-a", "{\"n\":3}").unwrap(); // upsert, not duplicate
        let mut rows = db.list_pr_cache().unwrap();
        rows.sort();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "/wt/a");
        assert_eq!(rows[0].1, "{\"n\":3}");
        assert!(rows[0].2 > 0);
        assert_eq!(rows[1].0, "/wt/b");
    }

    /// Pin a row's `fetched_at` so CAS expectations do not depend on the
    /// wall-clock second the write landed in.
    fn pin_pr_cache_at(db: &Db, worktree: &str, at: i64) {
        db.conn()
            .execute(
                "UPDATE pr_cache SET fetched_at=?1 WHERE worktree=?2",
                params![at, worktree],
            )
            .unwrap();
    }

    #[test]
    fn put_pr_branch_cache_restamps_an_unchanged_payload() {
        // `fetched_at` is the feed's age: the TTL gate and the panel's
        // "(N ago)" tag both read it. A successful re-fetch that returned the
        // same open-PR list must count as fresh, not keep the first stamp.
        let db = Db::open_memory().unwrap();
        db.put_pr_branch_cache("/repo", "[]").unwrap();
        db.conn()
            .execute(
                "UPDATE pr_branch_cache SET fetched_at=100 WHERE repo_root='/repo'",
                [],
            )
            .unwrap();

        db.put_pr_branch_cache("/repo", "[]").unwrap();
        let (json, at) = db.get_pr_branch_cache("/repo").unwrap().unwrap();
        assert_eq!(json, "[]");
        assert!(at > 100, "an unchanged re-fetch must restamp fetched_at");
    }

    #[test]
    fn put_pr_cache_if_inserts_only_when_absent() {
        let db = Db::open_memory().unwrap();
        assert!(
            db.put_pr_cache_if("/wt/a", "br", "{\"n\":1}", None)
                .unwrap()
        );
        assert_eq!(db.get_pr_cache("/wt/a").unwrap().unwrap().0, "{\"n\":1}");
        // A second insert-if-absent loses and leaves the winner's row.
        assert!(
            !db.put_pr_cache_if("/wt/a", "br", "{\"n\":2}", None)
                .unwrap()
        );
        assert_eq!(db.get_pr_cache("/wt/a").unwrap().unwrap().0, "{\"n\":1}");
    }

    #[test]
    fn put_pr_cache_if_none_repairs_an_unreadable_row() {
        let db = Db::open_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO pr_cache(worktree,branch,json,fetched_at) VALUES('/wt/a','br',NULL,NULL)",
                [],
            )
            .unwrap();
        assert!(db.get_pr_cache("/wt/a").unwrap().is_none());
        assert!(
            db.put_pr_cache_if("/wt/a", "br", "{\"n\":1}", None)
                .unwrap()
        );
        assert_eq!(db.get_pr_cache("/wt/a").unwrap().unwrap().0, "{\"n\":1}");
        // The row is readable now, so a second insert-if-absent loses.
        assert!(
            !db.put_pr_cache_if("/wt/a", "br", "{\"n\":2}", None)
                .unwrap()
        );
        assert_eq!(db.get_pr_cache("/wt/a").unwrap().unwrap().0, "{\"n\":1}");
    }

    #[test]
    fn put_pr_cache_if_updates_when_row_unchanged() {
        let db = Db::open_memory().unwrap();
        db.put_pr_cache("/wt/a", "br", "{\"n\":1}").unwrap();
        pin_pr_cache_at(&db, "/wt/a", 100);
        assert!(
            db.put_pr_cache_if("/wt/a", "br2", "{\"n\":2}", Some(("{\"n\":1}", 100)))
                .unwrap()
        );
        let (json, at) = db.get_pr_cache("/wt/a").unwrap().unwrap();
        assert_eq!(json, "{\"n\":2}");
        assert!(at > 100, "the winning write restamps fetched_at");
    }

    #[test]
    fn put_pr_cache_if_skips_an_unchanged_payload() {
        let db = Db::open_memory().unwrap();
        db.put_pr_cache("/wt/a", "br", "{\"n\":1}").unwrap();
        pin_pr_cache_at(&db, "/wt/a", 100);

        assert!(
            !db.put_pr_cache_if("/wt/a", "br", "{\"n\":1}", Some(("{\"n\":1}", 100)))
                .unwrap()
        );
        assert_eq!(db.get_pr_cache("/wt/a").unwrap().unwrap().1, 100);
    }

    #[test]
    fn put_pr_cache_if_loses_on_changed_json() {
        let db = Db::open_memory().unwrap();
        db.put_pr_cache("/wt/a", "br", "{\"n\":1}").unwrap();
        pin_pr_cache_at(&db, "/wt/a", 100);
        // Another producer moved the row (same stamp, new payload).
        db.conn()
            .execute(
                "UPDATE pr_cache SET json='{\"n\":9}' WHERE worktree='/wt/a'",
                [],
            )
            .unwrap();
        assert!(
            !db.put_pr_cache_if("/wt/a", "br", "{\"n\":2}", Some(("{\"n\":1}", 100)))
                .unwrap()
        );
        assert_eq!(db.get_pr_cache("/wt/a").unwrap().unwrap().0, "{\"n\":9}");
    }

    #[test]
    fn put_pr_cache_if_loses_on_changed_fetched_at() {
        let db = Db::open_memory().unwrap();
        db.put_pr_cache("/wt/a", "br", "{\"n\":1}").unwrap();
        pin_pr_cache_at(&db, "/wt/a", 101);
        assert!(
            !db.put_pr_cache_if("/wt/a", "br", "{\"n\":2}", Some(("{\"n\":1}", 100)))
                .unwrap()
        );
        let (json, at) = db.get_pr_cache("/wt/a").unwrap().unwrap();
        assert_eq!((json.as_str(), at), ("{\"n\":1}", 101));
    }

    #[test]
    fn put_pr_cache_if_expected_row_missing_loses() {
        let db = Db::open_memory().unwrap();
        assert!(
            !db.put_pr_cache_if("/wt/a", "br", "{\"n\":2}", Some(("{\"n\":1}", 100)))
                .unwrap()
        );
        assert!(db.get_pr_cache("/wt/a").unwrap().is_none());
    }

    #[test]
    fn two_passes_over_one_old_row_exactly_one_wins() {
        let db = Db::open_memory().unwrap();
        db.put_pr_cache("/wt/a", "br", "{\"state\":\"OPEN\"}")
            .unwrap();
        pin_pr_cache_at(&db, "/wt/a", 100);
        let old = db.get_pr_cache("/wt/a").unwrap().unwrap();
        let expected = Some((old.0.as_str(), old.1));
        let ui = db
            .put_pr_cache_if("/wt/a", "br", "{\"state\":\"MERGED\"}", expected)
            .unwrap();
        let daemon = db
            .put_pr_cache_if("/wt/a", "br", "{\"state\":\"MERGED\"}", expected)
            .unwrap();
        assert!(
            ui ^ daemon,
            "exactly one pass wins: ui={ui} daemon={daemon}"
        );
    }

    #[test]
    fn ci_log_cache_round_trips_redacts_and_dedupes() {
        use crate::ci_log::{CiLogCandidate, CiLogEntry};
        use crate::store::CacheStore;

        let db = Db::open_memory().unwrap();
        let mut entry = CiLogEntry::new(
            "/wt/a",
            "run-1",
            "job-1",
            "tests",
            "token=secret\nordinary\n",
            20,
            1024,
            123,
        );
        entry.text = "token=secret\nordinary\n".into();
        entry.redacted = false;
        entry.head_sha = "abc".into();
        db.put_ci_log(&entry).unwrap();
        let got = db.get_ci_log("/wt/a", "run-1", "job-1").unwrap().unwrap();
        assert!(got.redacted);
        assert!(!got.text.contains("secret"));
        assert!(got.text.contains("ordinary"));
        assert_eq!(db.list_ci_logs("/wt/a").unwrap().len(), 1);
        assert!(
            db.claim_ci_autofix(&CiLogCandidate {
                worktree: "/wt/a".into(),
                run_id: "run-1".into(),
                job_id: "job-1".into(),
                head_sha: "abc".into(),
                context: String::new(),
                attempt: None,
            })
            .unwrap()
        );
        assert!(!db.claim_ci_autofix(&entry.candidate()).unwrap());
    }

    #[test]
    fn ci_runs_cache_entry_returns_the_stored_branch() {
        let db = Db::open_memory().unwrap();
        db.put_ci_cache("/wt/a", "feature", "{\"runs\":[]}")
            .unwrap();
        let (json, branch, fetched_at) = db
            .get_ci_cache_entry("/wt/a")
            .unwrap()
            .expect("cached CI run entry");
        assert_eq!(json, "{\"runs\":[]}");
        assert_eq!(branch, "feature");
        assert!(fetched_at > 0);

        db.put_ci_cache("/wt/a", "main", "{\"runs\":[1]}").unwrap();
        let (json, branch, _) = db
            .get_ci_cache_entry("/wt/a")
            .unwrap()
            .expect("replaced CI run entry");
        assert_eq!(json, "{\"runs\":[1]}");
        assert_eq!(branch, "main");
    }

    #[test]
    fn ci_runs_cache_entry_missing_row_is_none() {
        let db = Db::open_memory().unwrap();
        assert!(db.get_ci_cache_entry("/wt/missing").unwrap().is_none());
    }

    #[test]
    fn unchanged_periodic_cache_values_keep_their_write_stamps() {
        let db = Db::open_memory().unwrap();
        let cases: &[(&str, &str, &str)] = &[
            ("pr_cache", "worktree", "/wt/pr"),
            // ci_runs_cache is excluded: THE-3095 advances its stamp on an
            // identical revalidation (identical_ci_run_revalidation_advances_fetched_at).
            // pr_branch_cache is excluded for the same reason: its stamp is the
            // feed's TTL and displayed age
            // (put_pr_branch_cache_restamps_an_unchanged_payload).
            ("issue_cache", "repo_root", "/repo/issues"),
            ("my_work_cache", "scope", "scope-a"),
            ("diff_cache", "worktree", "/wt/diff"),
            ("commit_cache", "worktree", "/wt/commits"),
            ("test_cache", "worktree", "/wt/tests"),
            ("loc_cache", "worktree", "/wt/loc"),
        ];

        db.put_pr_cache("/wt/pr", "main", "[]").unwrap();
        db.put_ci_cache("/wt/ci", "main", "[]").unwrap();
        db.put_issue_cache("/repo/issues", "linear", "default", "{}")
            .unwrap();
        db.put_my_work_cache("scope-a", "{}").unwrap();
        db.put_diff_cache("/wt/diff", "[]").unwrap();
        db.put_commit_cache("/wt/commits", "[]").unwrap();
        db.put_test_cache("/wt/tests", "{}").unwrap();
        db.put_loc_cache("/wt/loc", 1, "{}").unwrap();

        for (table, key_column, key) in cases {
            db.conn()
                .execute(
                    &format!("UPDATE {table} SET fetched_at=-123 WHERE {key_column}=?1"),
                    [key],
                )
                .unwrap();
        }

        db.put_pr_cache("/wt/pr", "main", "[]").unwrap();
        db.put_ci_cache("/wt/ci", "main", "[]").unwrap();
        db.put_issue_cache("/repo/issues", "linear", "default", "{}")
            .unwrap();
        db.put_my_work_cache("scope-a", "{}").unwrap();
        db.put_diff_cache("/wt/diff", "[]").unwrap();
        db.put_commit_cache("/wt/commits", "[]").unwrap();
        db.put_test_cache("/wt/tests", "{}").unwrap();
        db.put_loc_cache("/wt/loc", 1, "{}").unwrap();

        for (table, key_column, key) in cases {
            let stamp: i64 = db
                .conn()
                .query_row(
                    &format!("SELECT fetched_at FROM {table} WHERE {key_column}=?1"),
                    [key],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stamp, -123, "{table} rewrote an unchanged cache row");
        }
    }
}
