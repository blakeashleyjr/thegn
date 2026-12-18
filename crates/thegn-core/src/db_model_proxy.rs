//! SQLite persistence for the model proxy's accounting tables (v54).
//!
//! Two fresh tables — `model_proxy_requests` (metadata-only audit rows) and
//! `model_proxy_budget_state` (per-scope rolling-window accumulators). The
//! orphaned pre-alpha `proxy_*` tables are never referenced or dropped here.

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use crate::db::Db;
use crate::store::{
    ModelProxyAttemptReceipt, ModelProxyBudgetStateRow, ModelProxyLedgerRequest,
    ModelProxyRequestRow, ModelProxyScopeAllocation, ModelProxyScopeBalance, ModelProxyStore,
    ModelProxySubmission,
};

/// Create the model-proxy accounting tables. Idempotent, so re-running (fresh DB
/// or upgrade) is a no-op. No column stores message content.
pub(crate) fn migrate_v54(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS model_proxy_requests (
            id                    INTEGER PRIMARY KEY AUTOINCREMENT,
            ts_ms                 INTEGER NOT NULL,
            protocol              TEXT NOT NULL DEFAULT '',
            route                 TEXT NOT NULL DEFAULT '',
            agent                 TEXT,
            worktree              TEXT,
            workspace             TEXT,
            client_model          TEXT NOT NULL DEFAULT '',
            backend               TEXT NOT NULL DEFAULT '',
            backend_model         TEXT NOT NULL DEFAULT '',
            input_tokens          INTEGER NOT NULL DEFAULT 0,
            output_tokens         INTEGER NOT NULL DEFAULT 0,
            cache_read_tokens     INTEGER NOT NULL DEFAULT 0,
            cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
            cost_usd              REAL NOT NULL DEFAULT 0,
            cost_source           TEXT NOT NULL DEFAULT '',
            outcome               TEXT NOT NULL DEFAULT '',
            error_code            TEXT,
            duration_ms           INTEGER NOT NULL DEFAULT 0,
            ttfb_ms               INTEGER
        );
        CREATE INDEX IF NOT EXISTS model_proxy_requests_ts
            ON model_proxy_requests(ts_ms);

        CREATE TABLE IF NOT EXISTS model_proxy_budget_state (
            scope           TEXT PRIMARY KEY,
            window_start_ms INTEGER NOT NULL DEFAULT 0,
            spent_tokens    INTEGER NOT NULL DEFAULT 0,
            spent_cost      REAL NOT NULL DEFAULT 0,
            killed          INTEGER NOT NULL DEFAULT 0
        );
        "#,
    )?;
    Ok(())
}

/// v138: normalized model-proxy request, attempt, receipt, hold and scope ledger.
/// Legacy v55 rows are retained and imported with their original floating cost
/// and source; a legacy zero is never promoted to a known zero actual charge.
pub(crate) fn migrate_v138(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS model_proxy_ledger_requests (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            idempotency_key TEXT NOT NULL UNIQUE,
            body_sha256 TEXT,
            created_at_ms INTEGER NOT NULL,
            tenant_scope TEXT NOT NULL,
            worktree TEXT,
            protocol TEXT NOT NULL,
            route TEXT NOT NULL,
            client_model TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS model_proxy_attempts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            request_id INTEGER NOT NULL REFERENCES model_proxy_ledger_requests(id),
            attempt_no INTEGER NOT NULL,
            backend TEXT NOT NULL,
            backend_model TEXT NOT NULL,
            outcome TEXT NOT NULL,
            started_at_ms INTEGER NOT NULL,
            finished_at_ms INTEGER NOT NULL,
            usage_counters_json TEXT NOT NULL,
            input_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            cache_read_tokens INTEGER NOT NULL,
            cache_creation_tokens INTEGER NOT NULL,
            UNIQUE(request_id, attempt_no)
        );
        CREATE TABLE IF NOT EXISTS model_proxy_receipts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            attempt_id INTEGER NOT NULL UNIQUE REFERENCES model_proxy_attempts(id),
            tariff_revision TEXT NOT NULL,
            tariff_effective_at_ms INTEGER NOT NULL,
            tariff_source TEXT NOT NULL,
            cost_source TEXT NOT NULL,
            list_micro_usd TEXT,
            provider_actual_micro_usd TEXT,
            estimate_micro_usd TEXT,
            local_billed_micro_usd TEXT,
            legacy_cost_usd REAL,
            legacy_cost_source TEXT
        );
        CREATE TABLE IF NOT EXISTS model_proxy_holds (
            request_id INTEGER PRIMARY KEY REFERENCES model_proxy_ledger_requests(id),
            state TEXT NOT NULL,
            amount_micro_usd TEXT,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS model_proxy_scope_allocations (
            receipt_id INTEGER NOT NULL REFERENCES model_proxy_receipts(id),
            scope_kind TEXT NOT NULL,
            scope_key TEXT NOT NULL,
            billed_micro_usd TEXT,
            PRIMARY KEY(receipt_id, scope_kind, scope_key)
        );
        CREATE TABLE IF NOT EXISTS model_proxy_scope_balances (
            scope_kind TEXT NOT NULL,
            scope_key TEXT NOT NULL,
            known_billed_micro_usd TEXT NOT NULL,
            unknown_receipts INTEGER NOT NULL,
            PRIMARY KEY(scope_kind, scope_key)
        );
        CREATE INDEX IF NOT EXISTS model_proxy_attempts_request
            ON model_proxy_attempts(request_id, attempt_no);
        CREATE INDEX IF NOT EXISTS model_proxy_allocations_scope
            ON model_proxy_scope_allocations(scope_kind, scope_key);

        INSERT OR IGNORE INTO model_proxy_ledger_requests
            (idempotency_key, body_sha256, created_at_ms, tenant_scope, worktree,
             protocol, route, client_model)
        SELECT 'legacy-v55:' || id, NULL, ts_ms,
               COALESCE(worktree, workspace, agent, 'unknown'), worktree,
               protocol, route, client_model
          FROM model_proxy_requests;
        INSERT OR IGNORE INTO model_proxy_attempts
            (request_id, attempt_no, backend, backend_model, outcome,
             started_at_ms, finished_at_ms, input_tokens, output_tokens,
             cache_read_tokens, cache_creation_tokens, usage_counters_json)
        SELECT lr.id, 0, r.backend, r.backend_model, r.outcome,
               r.ts_ms - r.duration_ms, r.ts_ms, r.input_tokens, r.output_tokens,
               r.cache_read_tokens, r.cache_creation_tokens, '{}'
          FROM model_proxy_requests r
          JOIN model_proxy_ledger_requests lr ON lr.idempotency_key = 'legacy-v55:' || r.id;
        INSERT OR IGNORE INTO model_proxy_receipts
            (attempt_id, tariff_revision, tariff_effective_at_ms, tariff_source,
             cost_source, list_micro_usd, provider_actual_micro_usd, estimate_micro_usd,
             local_billed_micro_usd, legacy_cost_usd, legacy_cost_source)
        SELECT a.id, 'legacy-v55', r.ts_ms, 'legacy-v55', r.cost_source, NULL, NULL, NULL,
               CASE WHEN r.cost_source = 'subscription' THEN '0' ELSE NULL END,
               r.cost_usd, r.cost_source
          FROM model_proxy_requests r
          JOIN model_proxy_ledger_requests lr ON lr.idempotency_key = 'legacy-v55:' || r.id
          JOIN model_proxy_attempts a ON a.request_id = lr.id AND a.attempt_no = 0;
        "#,
    )?;
    Ok(())
}

pub(crate) fn verify_v138_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT idempotency_key, body_sha256, tenant_scope FROM model_proxy_ledger_requests LIMIT 0",
    )?;
    conn.prepare(
        "SELECT request_id, attempt_no, outcome FROM model_proxy_attempts LIMIT 0",
    )?;
    conn.prepare(
        "SELECT attempt_id, tariff_effective_at_ms, cost_source, list_micro_usd, \
                estimate_micro_usd, provider_actual_micro_usd, local_billed_micro_usd, \
                legacy_cost_usd \
         FROM model_proxy_receipts LIMIT 0",
    )?;
    conn.prepare(
        "SELECT request_id, state FROM model_proxy_holds LIMIT 0",
    )?;
    conn.prepare(
        "SELECT receipt_id, scope_kind, scope_key, billed_micro_usd \
         FROM model_proxy_scope_allocations LIMIT 0",
    )?;
    conn.prepare(
        "SELECT scope_kind, scope_key, known_billed_micro_usd, unknown_receipts \
         FROM model_proxy_scope_balances LIMIT 0",
    )?;
    Ok(())
}

fn budget_row(r: &rusqlite::Row) -> rusqlite::Result<ModelProxyBudgetStateRow> {
    Ok(ModelProxyBudgetStateRow {
        scope: r.get(0)?,
        window_start_ms: r.get(1)?,
        spent_tokens: r.get(2)?,
        spent_cost: r.get(3)?,
        killed: r.get::<_, i64>(4)? != 0,
    })
}

impl ModelProxyStore for Db {
    fn submit_model_proxy_request(
        &self,
        request: &ModelProxyLedgerRequest,
    ) -> Result<ModelProxySubmission> {
        let conn = self.conn();
        conn.execute(
            r#"INSERT INTO model_proxy_ledger_requests
               (idempotency_key, body_sha256, created_at_ms, tenant_scope, worktree,
                protocol, route, client_model)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
               ON CONFLICT(idempotency_key) DO NOTHING"#,
            params![
                request.idempotency_key,
                request.body_sha256,
                request.created_at_ms,
                request.tenant_scope,
                request.worktree,
                request.protocol,
                request.route,
                request.client_model,
            ],
        )?;
        let inserted = conn.changes() == 1;
        let (id, digest): (i64, Option<String>) = conn.query_row(
            "SELECT id, body_sha256 FROM model_proxy_ledger_requests WHERE idempotency_key = ?1",
            params![request.idempotency_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if digest.as_deref() != Some(request.body_sha256.as_str()) {
            anyhow::bail!("model-proxy idempotency key was reused with a different request body");
        }
        Ok(if inserted {
            ModelProxySubmission::Inserted(id)
        } else {
            ModelProxySubmission::Replayed(id)
        })
    }

    fn settle_model_proxy_attempt(&self, receipt: &ModelProxyAttemptReceipt) -> Result<bool> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<bool> {
            conn.execute(
                r#"INSERT INTO model_proxy_attempts
                   (request_id, attempt_no, backend, backend_model, outcome,
                    started_at_ms, finished_at_ms, input_tokens, output_tokens,
                    cache_read_tokens, cache_creation_tokens, usage_counters_json)
                   VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                   ON CONFLICT(request_id, attempt_no) DO NOTHING"#,
                params![
                    receipt.request_id,
                    receipt.attempt_no,
                    receipt.backend,
                    receipt.backend_model,
                    receipt.outcome,
                    receipt.started_at_ms,
                    receipt.finished_at_ms,
                    receipt.input_tokens,
                    receipt.output_tokens,
                    receipt.cache_read_tokens,
                    receipt.cache_creation_tokens,
                    receipt.usage_counters_json,
                ],
            )?;
            if conn.changes() == 0 {
                return Ok(false);
            }
            let attempt_id: i64 = conn.query_row(
                "SELECT id FROM model_proxy_attempts WHERE request_id = ?1 AND attempt_no = ?2",
                params![receipt.request_id, receipt.attempt_no],
                |row| row.get(0),
            )?;
            conn.execute(
                r#"INSERT INTO model_proxy_receipts
                   (attempt_id, tariff_revision, tariff_effective_at_ms, tariff_source,
                    cost_source, list_micro_usd, provider_actual_micro_usd,
                    estimate_micro_usd, local_billed_micro_usd)
                   VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)"#,
                params![
                    attempt_id,
                    receipt.tariff_revision,
                    receipt.tariff_effective_at_ms,
                    receipt.tariff_source,
                    receipt.cost_source,
                    receipt.list_micro_usd,
                    receipt.provider_actual_micro_usd,
                    receipt.estimate_micro_usd,
                    receipt.local_billed_micro_usd,
                ],
            )?;
            Ok(true)
        })();
        match result {
            Ok(inserted) => {
                conn.execute_batch("COMMIT")?;
                Ok(inserted)
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    fn allocate_model_proxy_receipt(&self, allocation: &ModelProxyScopeAllocation) -> Result<()> {
        let changed = self.conn().execute(
            r#"INSERT INTO model_proxy_scope_allocations
               (receipt_id, scope_kind, scope_key, billed_micro_usd)
               SELECT r.id, ?3, ?4, ?5
                 FROM model_proxy_receipts r
                 JOIN model_proxy_attempts a ON a.id = r.attempt_id
                WHERE a.request_id = ?1 AND a.attempt_no = ?2
               ON CONFLICT(receipt_id, scope_kind, scope_key)
               DO UPDATE SET billed_micro_usd = excluded.billed_micro_usd"#,
            params![
                allocation.request_id,
                allocation.attempt_no,
                allocation.scope_kind,
                allocation.scope_key,
                allocation.billed_micro_usd,
            ],
        )?;
        if changed != 1 {
            anyhow::bail!("model-proxy receipt does not exist for scope allocation");
        }
        Ok(())
    }

    fn rebuild_model_proxy_scope_balances(&self) -> Result<Vec<ModelProxyScopeBalance>> {
        let conn = self.conn();
        let allocations = {
            let mut stmt = conn.prepare(
                "SELECT scope_kind, scope_key, billed_micro_usd \
                 FROM model_proxy_scope_allocations \
                 ORDER BY scope_kind, scope_key, receipt_id",
            )?;
            stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut totals = std::collections::BTreeMap::<(String, String), (u128, i64)>::new();
        for (kind, key, billed) in allocations {
            let (known, unknown) = totals.entry((kind, key)).or_default();
            if let Some(billed) = billed {
                let amount = billed
                    .parse::<u128>()
                    .with_context(|| format!("invalid billed micro-USD amount {billed:?}"))?;
                *known = known
                    .checked_add(amount)
                    .context("scope billed micro-USD total overflow")?;
            } else {
                *unknown = unknown
                    .checked_add(1)
                    .context("scope unknown receipt count overflow")?;
            }
        }
        let balances = totals
            .into_iter()
            .map(|((scope_kind, scope_key), (known, unknown_receipts))| {
                ModelProxyScopeBalance {
                    scope_kind,
                    scope_key,
                    known_billed_micro_usd: known.to_string(),
                    unknown_receipts,
                }
            })
            .collect::<Vec<_>>();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            conn.execute("DELETE FROM model_proxy_scope_balances", [])?;
            for balance in &balances {
                conn.execute(
                    "INSERT INTO model_proxy_scope_balances \
                     (scope_kind, scope_key, known_billed_micro_usd, unknown_receipts) \
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        balance.scope_kind,
                        balance.scope_key,
                        balance.known_billed_micro_usd,
                        balance.unknown_receipts,
                    ],
                )?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => conn.execute_batch("COMMIT")?,
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(error);
            }
        }
        Ok(balances)
    }

    fn put_model_proxy_request(&self, row: &ModelProxyRequestRow) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO model_proxy_requests
               (ts_ms, protocol, route, agent, worktree, workspace, client_model,
                backend, backend_model, input_tokens, output_tokens,
                cache_read_tokens, cache_creation_tokens, cost_usd, cost_source,
                outcome, error_code, duration_ms, ttfb_ms)
               VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)"#,
            params![
                row.ts_ms,
                row.protocol,
                row.route,
                row.agent,
                row.worktree,
                row.workspace,
                row.client_model,
                row.backend,
                row.backend_model,
                row.input_tokens,
                row.output_tokens,
                row.cache_read_tokens,
                row.cache_creation_tokens,
                row.cost_usd,
                row.cost_source,
                row.outcome,
                row.error_code,
                row.duration_ms,
                row.ttfb_ms,
            ],
        )?;
        Ok(())
    }

    fn model_proxy_requests_since(
        &self,
        since_ms: i64,
        limit: i64,
    ) -> Result<Vec<ModelProxyRequestRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            r#"SELECT id, ts_ms, protocol, route, agent, worktree, workspace, client_model,
                      backend, backend_model, input_tokens, output_tokens,
                      cache_read_tokens, cache_creation_tokens, cost_usd, cost_source,
                      outcome, error_code, duration_ms, ttfb_ms
               FROM model_proxy_requests
               WHERE ts_ms >= ?1
               ORDER BY ts_ms DESC
               LIMIT ?2"#,
        )?;
        let rows = stmt
            .query_map(params![since_ms, limit.max(0)], |r| {
                Ok(ModelProxyRequestRow {
                    id: Some(r.get(0)?),
                    ts_ms: r.get(1)?,
                    protocol: r.get(2)?,
                    route: r.get(3)?,
                    agent: r.get(4)?,
                    worktree: r.get(5)?,
                    workspace: r.get(6)?,
                    client_model: r.get(7)?,
                    backend: r.get(8)?,
                    backend_model: r.get(9)?,
                    input_tokens: r.get(10)?,
                    output_tokens: r.get(11)?,
                    cache_read_tokens: r.get(12)?,
                    cache_creation_tokens: r.get(13)?,
                    cost_usd: r.get(14)?,
                    cost_source: r.get(15)?,
                    outcome: r.get(16)?,
                    error_code: r.get(17)?,
                    duration_ms: r.get(18)?,
                    ttfb_ms: r.get(19)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn model_proxy_budget_state(&self, scope: &str) -> Result<Option<ModelProxyBudgetStateRow>> {
        let row = self
            .conn()
            .query_row(
                "SELECT scope, window_start_ms, spent_tokens, spent_cost, killed
                 FROM model_proxy_budget_state WHERE scope = ?1",
                params![scope],
                budget_row,
            )
            .optional()?;
        Ok(row)
    }

    fn model_proxy_budget_states(&self) -> Result<Vec<ModelProxyBudgetStateRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT scope, window_start_ms, spent_tokens, spent_cost, killed
             FROM model_proxy_budget_state ORDER BY scope",
        )?;
        let rows = stmt
            .query_map([], budget_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn add_model_proxy_spend(
        &self,
        scope: &str,
        tokens: i64,
        cost: f64,
        now_ms: i64,
        window_len_ms: i64,
    ) -> Result<ModelProxyBudgetStateRow> {
        // One upsert statement, so the window test and the accumulation see the
        // row as it is when the write lands. A separate read followed by a write
        // lost spend from concurrent writers and wrote back a stale `killed`,
        // silently clearing a kill-switch set between the two statements. The
        // lapse test mirrors `budget_alert::window_lapsed`: a positive window
        // whose half-open span `[anchor, anchor + len)` no longer holds `now`.
        let row = self.conn().query_one(
            r#"INSERT INTO model_proxy_budget_state
               (scope, window_start_ms, spent_tokens, spent_cost, killed)
               VALUES (?1, ?2, ?3, ?4, 0)
               ON CONFLICT(scope) DO UPDATE SET
                 spent_tokens = CASE WHEN ?5 > 0 AND excluded.window_start_ms - window_start_ms >= ?5
                                     THEN excluded.spent_tokens
                                     WHEN excluded.spent_tokens > 0
                                          AND spent_tokens > 9223372036854775807 - excluded.spent_tokens
                                     THEN 9223372036854775807
                                     WHEN excluded.spent_tokens < 0
                                          AND spent_tokens < (-9223372036854775807 - 1) - excluded.spent_tokens
                                     THEN (-9223372036854775807 - 1)
                                     ELSE spent_tokens + excluded.spent_tokens END,
                 spent_cost   = CASE WHEN ?5 > 0 AND excluded.window_start_ms - window_start_ms >= ?5
                                     THEN excluded.spent_cost
                                     ELSE spent_cost + excluded.spent_cost END,
                 window_start_ms = CASE WHEN ?5 > 0 AND excluded.window_start_ms - window_start_ms >= ?5
                                     THEN excluded.window_start_ms
                                     ELSE window_start_ms END
               RETURNING scope, window_start_ms, spent_tokens, spent_cost, killed"#,
            params![scope, now_ms, tokens, cost, window_len_ms],
            budget_row,
        )?;
        Ok(row)
    }

    fn set_model_proxy_kill_switch(&self, scope: &str, killed: bool) -> Result<()> {
        self.conn().execute(
            r#"INSERT INTO model_proxy_budget_state (scope, killed)
               VALUES (?1, ?2)
               ON CONFLICT(scope) DO UPDATE SET killed = excluded.killed"#,
            params![scope, killed as i64],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(ts: i64, backend: &str, outcome: &str) -> ModelProxyRequestRow {
        ModelProxyRequestRow {
            ts_ms: ts,
            protocol: "openai".into(),
            route: "standard".into(),
            backend: backend.into(),
            backend_model: "m".into(),
            client_model: "model-proxy/standard".into(),
            input_tokens: 10,
            output_tokens: 20,
            cache_read_tokens: 3,
            cache_creation_tokens: 1,
            cost_usd: 0.02,
            cost_source: "estimate".into(),
            outcome: outcome.into(),
            duration_ms: 500,
            ttfb_ms: Some(100),
            ..Default::default()
        }
    }

    fn ledger_request(key: &str, digest: &str) -> ModelProxyLedgerRequest {
        ModelProxyLedgerRequest {
            idempotency_key: key.into(),
            body_sha256: digest.into(),
            created_at_ms: 100,
            tenant_scope: "tenant-a".into(),
            worktree: Some("/repo/wt".into()),
            protocol: "openai".into(),
            route: "standard".into(),
            client_model: "model-proxy/standard".into(),
        }
    }

    fn ledger_receipt(request_id: i64) -> ModelProxyAttemptReceipt {
        ModelProxyAttemptReceipt {
            request_id,
            attempt_no: 0,
            backend: "provider-a".into(),
            backend_model: "model-a".into(),
            outcome: "failed_after_dispatch".into(),
            started_at_ms: 110,
            finished_at_ms: 120,
            usage_counters_json: "{\"input\":4}".into(),
            input_tokens: 4,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            tariff_revision: "rev-1".into(),
            tariff_effective_at_ms: 100,
            tariff_source: "fixture".into(),
            cost_source: "unknown".into(),
            list_micro_usd: Some("7".into()),
            estimate_micro_usd: Some("7".into()),
            provider_actual_micro_usd: None,
            local_billed_micro_usd: Some("0".into()),
        }
    }

    #[test]
    fn request_and_attempt_replay_survive_database_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.sqlite");
        let request_id = {
            let db = Db::open_at(&path).unwrap();
            let submitted = db
                .submit_model_proxy_request(&ledger_request("key-1", "sha256:body-a"))
                .unwrap();
            let ModelProxySubmission::Inserted(request_id) = submitted else {
                panic!("first submission must insert");
            };
            assert!(db
                .settle_model_proxy_attempt(&ledger_receipt(request_id))
                .unwrap());
            request_id
        };

        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.submit_model_proxy_request(&ledger_request("key-1", "sha256:body-a"))
                .unwrap(),
            ModelProxySubmission::Replayed(request_id)
        );
        assert!(!db
            .settle_model_proxy_attempt(&ledger_receipt(request_id))
            .unwrap());
        let conflict = db.submit_model_proxy_request(&ledger_request("key-1", "sha256:body-b"));
        assert!(conflict.is_err(), "changed request body must conflict");
        let (attempts, receipts): (i64, i64) = db
            .conn()
            .query_row(
                "SELECT (SELECT COUNT(*) FROM model_proxy_attempts), \
                        (SELECT COUNT(*) FROM model_proxy_receipts)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((attempts, receipts), (1, 1));
    }

    #[test]
    fn legacy_cost_migration_preserves_value_and_unknown_actual() {
        let db = Db::open_memory().unwrap();
        db.put_model_proxy_request(&req(1000, "provider-a", "ok"))
            .unwrap();
        migrate_v138(db.conn()).unwrap();
        let (actual, local, legacy_cost, source): (
            Option<String>,
            Option<String>,
            Option<f64>,
            Option<String>,
        ) = db
            .conn()
            .query_row(
                "SELECT provider_actual_micro_usd, local_billed_micro_usd, \
                        legacy_cost_usd, legacy_cost_source \
                 FROM model_proxy_receipts WHERE tariff_revision = 'legacy-v55'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(actual, None, "a legacy estimate is not provider actual");
        assert_eq!(local, None, "a legacy non-subscription cost is uncertain");
        assert_eq!(legacy_cost, Some(0.02));
        assert_eq!(source.as_deref(), Some("estimate"));
    }

    #[test]
    fn scope_rebuild_is_repeatable_and_keeps_known_zero_distinct_from_unknown() {
        let db = Db::open_memory().unwrap();
        let ModelProxySubmission::Inserted(request_id) = db
            .submit_model_proxy_request(&ledger_request("key-zero", "sha256:body"))
            .unwrap()
        else {
            panic!("first submission must insert");
        };
        db.settle_model_proxy_attempt(&ledger_receipt(request_id))
            .unwrap();
        for (scope_kind, scope_key, billed) in [
            ("worktree", "/repo/wt", Some("0")),
            ("tenant", "tenant-a", None),
        ] {
            db.allocate_model_proxy_receipt(&ModelProxyScopeAllocation {
                request_id,
                attempt_no: 0,
                scope_kind: scope_kind.into(),
                scope_key: scope_key.into(),
                billed_micro_usd: billed.map(str::to_string),
            })
            .unwrap();
        }
        let first = db.rebuild_model_proxy_scope_balances().unwrap();
        let second = db.rebuild_model_proxy_scope_balances().unwrap();
        assert_eq!(first, second);
        let worktree = first
            .iter()
            .find(|row| row.scope_kind == "worktree")
            .unwrap();
        assert_eq!(worktree.known_billed_micro_usd, "0");
        assert_eq!(worktree.unknown_receipts, 0);
        let tenant = first.iter().find(|row| row.scope_kind == "tenant").unwrap();
        assert_eq!(tenant.known_billed_micro_usd, "0");
        assert_eq!(tenant.unknown_receipts, 1);
    }

    #[test]
    fn request_round_trip_and_window() {
        let db = Db::open_memory().unwrap();
        db.put_model_proxy_request(&req(1000, "openrouter", "ok"))
            .unwrap();
        db.put_model_proxy_request(&req(2000, "codex", "ok_stream"))
            .unwrap();
        db.put_model_proxy_request(&req(500, "old", "ok")).unwrap();
        // since=1000 excludes the ts=500 row; newest first.
        let rows = db.model_proxy_requests_since(1000, 10).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].ts_ms, 2000);
        assert_eq!(rows[0].backend, "codex");
        assert_eq!(rows[0].id, Some(2));
        assert_eq!(rows[0].cache_read_tokens, 3);
        assert_eq!(rows[1].ts_ms, 1000);
        assert_eq!(rows[1].id, Some(1));
        // limit caps.
        assert_eq!(db.model_proxy_requests_since(0, 1).unwrap().len(), 1);
    }

    #[test]
    fn request_schema_contains_only_metadata_columns() {
        let db = Db::open_memory().unwrap();
        let mut stmt = db
            .conn()
            .prepare("PRAGMA table_info(model_proxy_requests)")
            .unwrap();
        let columns = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let column_names = columns.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(
            column_names,
            vec![
                "id",
                "ts_ms",
                "protocol",
                "route",
                "agent",
                "worktree",
                "workspace",
                "client_model",
                "backend",
                "backend_model",
                "input_tokens",
                "output_tokens",
                "cache_read_tokens",
                "cache_creation_tokens",
                "cost_usd",
                "cost_source",
                "outcome",
                "error_code",
                "duration_ms",
                "ttfb_ms",
            ],
            "accounting schema must remain metadata-only"
        );
    }

    #[test]
    fn budget_accumulates_and_rolls_over() {
        let db = Db::open_memory().unwrap();
        // No window (window_len 0) → pure accumulation.
        let r = db
            .add_model_proxy_spend("agent:x", 100, 0.5, 1000, 0)
            .unwrap();
        assert_eq!(r.spent_tokens, 100);
        assert_eq!(r.window_start_ms, 1000);
        let r = db
            .add_model_proxy_spend("agent:x", 50, 0.25, 1500, 0)
            .unwrap();
        assert_eq!(r.spent_tokens, 150);
        assert!((r.spent_cost - 0.75).abs() < 1e-9);
        assert_eq!(r.window_start_ms, 1000, "no window → anchor stays");

        // With a 1000ms window: a spend past the window resets the anchor.
        let r = db
            .add_model_proxy_spend("agent:y", 10, 0.0, 0, 1000)
            .unwrap();
        assert_eq!(r.spent_tokens, 10);
        let r = db
            .add_model_proxy_spend("agent:y", 5, 0.0, 500, 1000)
            .unwrap();
        assert_eq!(r.spent_tokens, 15, "still inside window");
        let r = db
            .add_model_proxy_spend("agent:y", 7, 0.0, 1000, 1000)
            .unwrap();
        assert_eq!(r.spent_tokens, 7, "window lapsed → reset");
        assert_eq!(r.window_start_ms, 1000);
    }

    /// A writer that lands between reading the accumulator and writing it back
    /// (another process flipping the kill-switch and recording spend) must
    /// keep its kill-switch and its spend. The TEMP trigger plays that writer:
    /// it fires after any read the spend path does and before its write lands.
    #[test]
    fn concurrent_kill_switch_and_spend_survive_a_spend_write() {
        let db = Db::open_memory().unwrap();
        db.add_model_proxy_spend("global", 100, 1.0, 1000, 60_000)
            .unwrap();
        db.conn()
            .execute_batch(
                "CREATE TEMP TRIGGER concurrent_writer
                 BEFORE INSERT ON main.model_proxy_budget_state
                 BEGIN
                   UPDATE model_proxy_budget_state
                      SET killed = 1, spent_tokens = spent_tokens + 1000
                    WHERE scope = NEW.scope;
                 END;",
            )
            .unwrap();
        let returned = db
            .add_model_proxy_spend("global", 50, 0.5, 2000, 60_000)
            .unwrap();
        db.conn()
            .execute_batch("DROP TRIGGER temp.concurrent_writer")
            .unwrap();
        let stored = db.model_proxy_budget_state("global").unwrap().unwrap();
        assert!(
            stored.killed,
            "a concurrent kill-switch must not be cleared"
        );
        assert_eq!(
            stored.spent_tokens, 1150,
            "concurrent spend must not be lost"
        );
        assert_eq!(stored.window_start_ms, 1000);
        assert_eq!(returned, stored, "the returned row is the stored row");
    }

    #[test]
    fn token_spend_saturates_at_sqlite_integer_limit_and_keeps_kill_switch_readable() {
        let db = Db::open_memory().unwrap();
        db.add_model_proxy_spend("global", i64::MAX, 0.0, 1000, 0)
            .unwrap();
        db.set_model_proxy_kill_switch("global", true).unwrap();

        let returned = db.add_model_proxy_spend("global", 1, 0.0, 1001, 0).unwrap();
        let stored = db.model_proxy_budget_state("global").unwrap().unwrap();

        assert_eq!(stored.spent_tokens, i64::MAX);
        assert!(stored.killed);
        assert_eq!(returned, stored);
    }

    #[test]
    fn spend_returns_implicit_commit_failure_and_does_not_change_stored_spend() {
        use rusqlite::Connection;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("budget.sqlite");
        let mut db = Db::open_at(&path).unwrap();
        db.conn()
            .execute_batch("PRAGMA journal_mode = DELETE;")
            .unwrap();
        db.add_model_proxy_spend("global", 10, 0.0, 1000, 0)
            .unwrap();
        db.conn_mut().busy_timeout(Duration::ZERO).unwrap();

        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN;").unwrap();
        let _: i64 = reader
            .query_row(
                "SELECT spent_tokens FROM model_proxy_budget_state WHERE scope = 'global'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        let result = db.add_model_proxy_spend("global", 5, 0.0, 1001, 0);
        assert!(
            result.is_err(),
            "the blocked implicit commit must be reported"
        );

        reader.execute_batch("COMMIT;").unwrap();
        let stored = db.model_proxy_budget_state("global").unwrap().unwrap();
        assert_eq!(stored.spent_tokens, 10);
    }

    #[test]
    fn budget_state_getters() {
        let db = Db::open_memory().unwrap();
        assert!(db.model_proxy_budget_state("nope").unwrap().is_none());
        db.add_model_proxy_spend("global", 1, 0.1, 0, 0).unwrap();
        db.add_model_proxy_spend("agent:a", 2, 0.2, 0, 0).unwrap();
        assert!(db.model_proxy_budget_state("global").unwrap().is_some());
        assert_eq!(db.model_proxy_budget_states().unwrap().len(), 2);
    }

    #[test]
    fn kill_switch_toggles_without_clobbering_spend() {
        let db = Db::open_memory().unwrap();
        db.add_model_proxy_spend("global", 42, 1.0, 0, 0).unwrap();
        db.set_model_proxy_kill_switch("global", true).unwrap();
        let r = db.model_proxy_budget_state("global").unwrap().unwrap();
        assert!(r.killed);
        assert_eq!(r.spent_tokens, 42, "kill-switch must not reset spend");
        db.set_model_proxy_kill_switch("global", false).unwrap();
        assert!(
            !db.model_proxy_budget_state("global")
                .unwrap()
                .unwrap()
                .killed
        );
        // Kill-switch on a fresh scope creates the row.
        db.set_model_proxy_kill_switch("agent:new", true).unwrap();
        assert!(
            db.model_proxy_budget_state("agent:new")
                .unwrap()
                .unwrap()
                .killed
        );
    }

    #[test]
    fn pre_v54_db_gains_tables_and_preserves_data() {
        use rusqlite::Connection;
        let dir = std::env::temp_dir().join(format!("tg-mp-mig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 53;
                 CREATE TABLE repos (path TEXT PRIMARY KEY, name TEXT);
                 INSERT INTO repos(path,name) VALUES ('/keep','keep');
                 -- Orphaned pre-alpha proxy tables that MUST stay untouched.
                 CREATE TABLE proxy_requests (id TEXT PRIMARY KEY);
                 INSERT INTO proxy_requests(id) VALUES ('legacy');
                 CREATE TABLE proxy_budgets (scope TEXT PRIMARY KEY);
                 INSERT INTO proxy_budgets(scope) VALUES ('global');",
            )
            .unwrap();
        }
        let db = Db::open_at(&path).unwrap();
        // Existing user data survives.
        let kept: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM repos WHERE path='/keep'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(kept, 1);
        // Version advanced.
        let ver: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, crate::db::SCHEMA_VERSION);
        // New tables are writable.
        db.put_model_proxy_request(&req(1, "b", "ok")).unwrap();
        assert_eq!(db.model_proxy_requests_since(0, 10).unwrap().len(), 1);
        // Orphaned legacy tables are neither dropped nor touched.
        let legacy: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM proxy_requests WHERE id='legacy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(legacy, 1, "orphaned proxy_requests must stay intact");
        let budgets: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM proxy_budgets", [], |r| r.get(0))
            .unwrap();
        assert_eq!(budgets, 1);
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }
}
