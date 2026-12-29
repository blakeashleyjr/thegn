//! SQLite persistence for the model proxy's accounting tables (v54).
//!
//! Two fresh tables — `model_proxy_requests` (metadata-only audit rows) and
//! `model_proxy_budget_state` (per-scope rolling-window accumulators). The
//! orphaned pre-alpha `proxy_*` tables are never referenced or dropped here.

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};

use crate::db::Db;
use crate::store::{
    ModelProxyAttemptHold, ModelProxyAttemptReceipt, ModelProxyBudgetStateRow,
    ModelProxyLedgerRequest, ModelProxyReceiptAdjustment, ModelProxyRequestRow,
    ModelProxyScopeAllocation, ModelProxyScopeBalance, ModelProxyStore, ModelProxySubmission,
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

/// v142: normalized model-proxy request, attempt, receipt, hold and scope ledger.
/// Legacy v55 rows are retained and imported with their original floating cost
/// and source; a legacy zero is never promoted to a known zero actual charge.
pub(crate) fn migrate_v142(conn: &Connection) -> Result<()> {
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
               'unknown', worktree,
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

/// v143 adds tenant-scoped identity and projections while preserving the legacy v138
/// tables for compatibility readers. Membership rows contain no caller amount;
/// all numeric projections are derived from canonical receipts and adjustments.
pub(crate) fn migrate_v143(conn: &Connection) -> Result<()> {
    let request_namespace_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('model_proxy_ledger_requests') WHERE name = 'idempotency_namespace')",
        [], |row| row.get(0),
    )?;
    if !request_namespace_exists {
        conn.execute_batch("ALTER TABLE model_proxy_ledger_requests ADD COLUMN idempotency_namespace TEXT NOT NULL DEFAULT 'legacy-v138'")?;
    }
    let allocation_tenant_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('model_proxy_scope_allocations') WHERE name = 'tenant_scope')",
        [], |row| row.get(0),
    )?;
    if !allocation_tenant_exists {
        conn.execute_batch("ALTER TABLE model_proxy_scope_allocations ADD COLUMN tenant_scope TEXT NOT NULL DEFAULT 'unknown'")?;
    }
    conn.execute_batch(
        r#"
        UPDATE model_proxy_ledger_requests
           SET idempotency_namespace = 'legacy-v55'
         WHERE idempotency_key LIKE 'legacy-v55:%';
        UPDATE model_proxy_ledger_requests
           SET tenant_scope = 'unknown'
         WHERE idempotency_key LIKE 'legacy-v55:%';
        CREATE TABLE IF NOT EXISTS model_proxy_scope_memberships (
            receipt_id INTEGER NOT NULL REFERENCES model_proxy_receipts(id),
            tenant_scope TEXT NOT NULL,
            scope_kind TEXT NOT NULL,
            scope_key TEXT NOT NULL,
            PRIMARY KEY(receipt_id, tenant_scope, scope_kind, scope_key)
        );
        CREATE TABLE IF NOT EXISTS model_proxy_scope_balances_v139 (
            tenant_scope TEXT NOT NULL,
            scope_kind TEXT NOT NULL,
            scope_key TEXT NOT NULL,
            known_local_billed_micro_usd TEXT NOT NULL,
            known_actual_micro_usd TEXT NOT NULL,
            unknown_actual_receipts INTEGER NOT NULL,
            unknown_local_billed_receipts INTEGER NOT NULL,
            legacy_cost_usd REAL NOT NULL,
            PRIMARY KEY(tenant_scope, scope_kind, scope_key)
        );
        CREATE TABLE IF NOT EXISTS model_proxy_attempt_holds_v139 (
            request_id INTEGER NOT NULL REFERENCES model_proxy_ledger_requests(id),
            attempt_no INTEGER NOT NULL,
            state TEXT NOT NULL,
            amount_micro_usd TEXT,
            updated_at_ms INTEGER NOT NULL,
            PRIMARY KEY(request_id, attempt_no)
        );
        INSERT OR IGNORE INTO model_proxy_attempt_holds_v139
            (request_id, attempt_no, state, amount_micro_usd, updated_at_ms)
        SELECT request_id, 0, state, amount_micro_usd, updated_at_ms
          FROM model_proxy_holds;
        CREATE TABLE IF NOT EXISTS model_proxy_receipt_adjustments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            receipt_id INTEGER NOT NULL REFERENCES model_proxy_receipts(id),
            adjustment_key TEXT NOT NULL,
            signed_actual_micro_usd TEXT,
            signed_local_billed_micro_usd TEXT,
            reason TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL,
            UNIQUE(receipt_id, adjustment_key)
        );
        CREATE TABLE IF NOT EXISTS model_proxy_compat_links (
            legacy_request_id INTEGER NOT NULL UNIQUE REFERENCES model_proxy_requests(id),
            request_id INTEGER NOT NULL REFERENCES model_proxy_ledger_requests(id),
            attempt_no INTEGER NOT NULL,
            UNIQUE(request_id, attempt_no)
        );
        INSERT OR IGNORE INTO model_proxy_scope_memberships
            (receipt_id, tenant_scope, scope_kind, scope_key)
        SELECT a.receipt_id, lr.tenant_scope, a.scope_kind, a.scope_key
          FROM model_proxy_scope_allocations a
          JOIN model_proxy_receipts r ON r.id = a.receipt_id
          JOIN model_proxy_attempts at ON at.id = r.attempt_id
          JOIN model_proxy_ledger_requests lr ON lr.id = at.request_id;
        INSERT OR IGNORE INTO model_proxy_scope_memberships
            (receipt_id, tenant_scope, scope_kind, scope_key)
        SELECT r.id, 'unknown', 'worktree', old.worktree
          FROM model_proxy_requests old
          JOIN model_proxy_ledger_requests lr ON lr.idempotency_key = 'legacy-v55:' || old.id
          JOIN model_proxy_attempts at ON at.request_id = lr.id AND at.attempt_no = 0
          JOIN model_proxy_receipts r ON r.attempt_id = at.id
         WHERE old.worktree IS NOT NULL AND old.worktree <> '';
        INSERT OR IGNORE INTO model_proxy_scope_memberships
            (receipt_id, tenant_scope, scope_kind, scope_key)
        SELECT r.id, 'unknown', 'workspace', old.workspace
          FROM model_proxy_requests old
          JOIN model_proxy_ledger_requests lr ON lr.idempotency_key = 'legacy-v55:' || old.id
          JOIN model_proxy_attempts at ON at.request_id = lr.id AND at.attempt_no = 0
          JOIN model_proxy_receipts r ON r.attempt_id = at.id
         WHERE old.workspace IS NOT NULL AND old.workspace <> '';
        INSERT OR IGNORE INTO model_proxy_scope_memberships
            (receipt_id, tenant_scope, scope_kind, scope_key)
        SELECT r.id, 'unknown', 'agent', old.agent
          FROM model_proxy_requests old
          JOIN model_proxy_ledger_requests lr ON lr.idempotency_key = 'legacy-v55:' || old.id
          JOIN model_proxy_attempts at ON at.request_id = lr.id AND at.attempt_no = 0
          JOIN model_proxy_receipts r ON r.attempt_id = at.id
         WHERE old.agent IS NOT NULL AND old.agent <> '';
        INSERT OR IGNORE INTO model_proxy_compat_links
            (legacy_request_id, request_id, attempt_no)
        SELECT old.id, lr.id, 0
          FROM model_proxy_requests old
          JOIN model_proxy_ledger_requests lr ON lr.idempotency_key = 'legacy-v55:' || old.id;
        "#,
    )?;
    Ok(())
}

/// Whether every table [`migrate_v142`] and [`migrate_v143`] create is present.
///
/// The ladder cannot trust `user_version` for these two: a native-client dev
/// build numbered its own allow-topics / idempotency migrations 142 and 143,
/// so a database it stamped v143 has none of the model-proxy ledger. Both
/// migrations are idempotent (`IF NOT EXISTS`, `INSERT OR IGNORE`, guarded
/// `ALTER`s), so the open runs them whenever any of these is missing.
pub(crate) fn ledger_tables_present(conn: &Connection) -> Result<bool> {
    const TABLES: &[&str] = &[
        "model_proxy_ledger_requests",
        "model_proxy_attempts",
        "model_proxy_receipts",
        "model_proxy_holds",
        "model_proxy_scope_allocations",
        "model_proxy_scope_balances",
        "model_proxy_scope_memberships",
        "model_proxy_scope_balances_v139",
        "model_proxy_attempt_holds_v139",
        "model_proxy_receipt_adjustments",
        "model_proxy_compat_links",
    ];
    for table in TABLES {
        let present: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get(0),
        )?;
        if !present {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn verify_v142_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT idempotency_key, body_sha256, tenant_scope FROM model_proxy_ledger_requests LIMIT 0",
    )?;
    conn.prepare("SELECT request_id, attempt_no, outcome FROM model_proxy_attempts LIMIT 0")?;
    conn.prepare(
        "SELECT attempt_id, tariff_effective_at_ms, cost_source, list_micro_usd, \
                estimate_micro_usd, provider_actual_micro_usd, local_billed_micro_usd, \
                legacy_cost_usd \
         FROM model_proxy_receipts LIMIT 0",
    )?;
    conn.prepare("SELECT request_id, state FROM model_proxy_holds LIMIT 0")?;
    conn.prepare(
        "SELECT receipt_id, scope_kind, scope_key, billed_micro_usd \
         FROM model_proxy_scope_allocations LIMIT 0",
    )?;
    conn.prepare(
        "SELECT scope_kind, scope_key, known_billed_micro_usd, unknown_receipts \
         FROM model_proxy_scope_balances LIMIT 0",
    )?;
    let unique_key = has_unique_index(conn, "model_proxy_ledger_requests", &["idempotency_key"])?;
    let unique_attempt =
        has_unique_index(conn, "model_proxy_attempts", &["request_id", "attempt_no"])?;
    let unique_receipt = has_unique_index(conn, "model_proxy_receipts", &["attempt_id"])?;
    anyhow::ensure!(
        unique_key && unique_attempt && unique_receipt,
        "model-proxy ledger uniqueness constraints are missing"
    );
    Ok(())
}

pub(crate) fn verify_v143_schema(conn: &Connection) -> Result<()> {
    conn.prepare("SELECT idempotency_namespace FROM model_proxy_ledger_requests LIMIT 0")?;
    conn.prepare(
        "SELECT receipt_id, tenant_scope, scope_kind, scope_key \
         FROM model_proxy_scope_memberships LIMIT 0",
    )?;
    conn.prepare(
        "SELECT request_id, attempt_no, state, amount_micro_usd \
         FROM model_proxy_attempt_holds_v139 LIMIT 0",
    )?;
    conn.prepare(
        "SELECT receipt_id, adjustment_key, signed_actual_micro_usd, \
         signed_local_billed_micro_usd FROM model_proxy_receipt_adjustments LIMIT 0",
    )?;
    conn.prepare(
        "SELECT tenant_scope, scope_kind, scope_key, known_local_billed_micro_usd, \
         known_actual_micro_usd, unknown_actual_receipts, unknown_local_billed_receipts, legacy_cost_usd \
         FROM model_proxy_scope_balances_v139 LIMIT 0",
    )?;
    let membership_unique = has_unique_index(
        conn,
        "model_proxy_scope_memberships",
        &["receipt_id", "tenant_scope", "scope_kind", "scope_key"],
    )?;
    let adjustment_unique = has_unique_index(
        conn,
        "model_proxy_receipt_adjustments",
        &["receipt_id", "adjustment_key"],
    )?;
    let hold_unique = has_unique_index(
        conn,
        "model_proxy_attempt_holds_v139",
        &["request_id", "attempt_no"],
    )?;
    let compatibility_link_unique = has_unique_index(
        conn,
        "model_proxy_compat_links",
        &["request_id", "attempt_no"],
    )?;
    anyhow::ensure!(
        membership_unique && adjustment_unique && hold_unique && compatibility_link_unique,
        "model-proxy v143 uniqueness constraints are missing"
    );
    Ok(())
}

fn stored_idempotency_key(namespace: &str, key: &str) -> String {
    format!("{}:{namespace}{key}", namespace.len())
}

/// Ledger and attempt columns read back to check a receipt against its legacy row.
type CompatibilityRow = (
    i64,
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    i64,
    i64,
    i64,
    i64,
    i64,
);

fn validate_micro_amount(amount: Option<&String>, label: &str) -> Result<()> {
    if let Some(amount) = amount {
        amount
            .parse::<u128>()
            .with_context(|| format!("invalid {label} micro-USD amount {amount:?}"))?;
    }
    Ok(())
}

fn has_unique_index(conn: &Connection, table: &str, columns: &[&str]) -> Result<bool> {
    let mut indexes =
        conn.prepare("SELECT name FROM pragma_index_list(?1) WHERE \"unique\" = 1")?;
    let index_names = indexes
        .query_map(params![table], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for index_name in index_names {
        let mut info = conn.prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")?;
        let indexed_columns = info
            .query_map(params![index_name], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if indexed_columns
            .iter()
            .map(String::as_str)
            .eq(columns.iter().copied())
        {
            return Ok(true);
        }
    }
    Ok(false)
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

/// Column list shared by the audit-row reads; `request_from_row` maps it.
const REQUEST_SELECT: &str = "SELECT id, ts_ms, protocol, route, agent, worktree, workspace, \
     client_model, backend, backend_model, input_tokens, output_tokens, cache_read_tokens, \
     cache_creation_tokens, cost_usd, cost_source, outcome, error_code, duration_ms, ttfb_ms \
     FROM model_proxy_requests";

fn request_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ModelProxyRequestRow> {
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
}

impl ModelProxyStore for Db {
    fn submit_model_proxy_request(
        &self,
        request: &ModelProxyLedgerRequest,
    ) -> Result<ModelProxySubmission> {
        let conn = self.conn();
        let storage_key =
            stored_idempotency_key(&request.idempotency_namespace, &request.idempotency_key);
        conn.execute(
            r#"INSERT INTO model_proxy_ledger_requests
               (idempotency_key, idempotency_namespace, body_sha256, created_at_ms, tenant_scope, worktree,
                protocol, route, client_model)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
               ON CONFLICT(idempotency_key) DO NOTHING"#,
            params![
                storage_key,
                request.idempotency_namespace,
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
        let (id, digest, tenant_scope): (i64, Option<String>, String) = conn.query_row(
            "SELECT id, body_sha256, tenant_scope FROM model_proxy_ledger_requests WHERE idempotency_key = ?1",
            params![storage_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if tenant_scope != request.tenant_scope {
            anyhow::bail!("model-proxy idempotency key was reused across tenants");
        }
        if digest.as_deref() != Some(request.body_sha256.as_str()) {
            anyhow::bail!("model-proxy idempotency key was reused with a different request body");
        }
        Ok(if inserted {
            ModelProxySubmission::Inserted(id)
        } else {
            ModelProxySubmission::Replayed(id)
        })
    }

    fn record_model_proxy_attempt(&self, attempt: &ModelProxyAttemptReceipt) -> Result<bool> {
        let conn = self.conn();
        conn.execute(
            r#"INSERT INTO model_proxy_attempts
               (request_id, attempt_no, backend, backend_model, outcome,
                started_at_ms, finished_at_ms, usage_counters_json, input_tokens,
                output_tokens, cache_read_tokens, cache_creation_tokens)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
               ON CONFLICT(request_id, attempt_no) DO NOTHING"#,
            params![
                attempt.request_id,
                attempt.attempt_no,
                attempt.backend,
                attempt.backend_model,
                attempt.outcome,
                attempt.started_at_ms,
                attempt.finished_at_ms,
                attempt.usage_counters_json,
                attempt.input_tokens,
                attempt.output_tokens,
                attempt.cache_read_tokens,
                attempt.cache_creation_tokens
            ],
        )?;
        let inserted = conn.changes() == 1;
        let persisted: (String, String, String, i64, i64, String, i64, i64, i64, i64) = conn
            .query_row(
                r#"SELECT backend, backend_model, outcome, started_at_ms, finished_at_ms,
                      usage_counters_json, input_tokens, output_tokens,
                      cache_read_tokens, cache_creation_tokens
               FROM model_proxy_attempts WHERE request_id = ?1 AND attempt_no = ?2"#,
                params![attempt.request_id, attempt.attempt_no],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                    ))
                },
            )?;
        anyhow::ensure!(
            persisted
                == (
                    attempt.backend.clone(),
                    attempt.backend_model.clone(),
                    attempt.outcome.clone(),
                    attempt.started_at_ms,
                    attempt.finished_at_ms,
                    attempt.usage_counters_json.clone(),
                    attempt.input_tokens,
                    attempt.output_tokens,
                    attempt.cache_read_tokens,
                    attempt.cache_creation_tokens
                ),
            "model-proxy attempt identity was replayed with changed attempt data"
        );
        let settled: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM model_proxy_receipts r \
             JOIN model_proxy_attempts a ON a.id = r.attempt_id \
             WHERE a.request_id = ?1 AND a.attempt_no = ?2)",
            params![attempt.request_id, attempt.attempt_no],
            |row| row.get(0),
        )?;
        Ok(inserted && !settled)
    }

    fn settle_model_proxy_attempt(&self, receipt: &ModelProxyAttemptReceipt) -> Result<bool> {
        validate_micro_amount(receipt.list_micro_usd.as_ref(), "list")?;
        validate_micro_amount(
            receipt.provider_actual_micro_usd.as_ref(),
            "provider actual",
        )?;
        validate_micro_amount(receipt.estimate_micro_usd.as_ref(), "estimate")?;
        validate_micro_amount(receipt.local_billed_micro_usd.as_ref(), "local billed")?;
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
            let inserted_attempt = conn.changes() == 1;
            let attempt_id: i64 = conn.query_row(
                "SELECT id FROM model_proxy_attempts WHERE request_id = ?1 AND attempt_no = ?2",
                params![receipt.request_id, receipt.attempt_no],
                |row| row.get(0),
            )?;
            let persisted_attempt: (String, String, String, i64, i64, i64, i64, String, i64, i64) =
                conn.query_row(
                    r#"SELECT backend, backend_model, outcome, started_at_ms, finished_at_ms,
                          input_tokens, output_tokens, usage_counters_json,
                          cache_read_tokens, cache_creation_tokens
                   FROM model_proxy_attempts WHERE id = ?1"#,
                    params![attempt_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                            row.get(7)?,
                            row.get(8)?,
                            row.get(9)?,
                        ))
                    },
                )?;
            anyhow::ensure!(
                persisted_attempt
                    == (
                        receipt.backend.clone(),
                        receipt.backend_model.clone(),
                        receipt.outcome.clone(),
                        receipt.started_at_ms,
                        receipt.finished_at_ms,
                        receipt.input_tokens,
                        receipt.output_tokens,
                        receipt.usage_counters_json.clone(),
                        receipt.cache_read_tokens,
                        receipt.cache_creation_tokens
                    ),
                "model-proxy attempt identity was replayed with changed attempt data"
            );
            let already_settled: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM model_proxy_receipts WHERE attempt_id = ?1)",
                params![attempt_id],
                |row| row.get(0),
            )?;
            if already_settled {
                return Ok(false);
            }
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
            let compatibility: CompatibilityRow = conn.query_row(
                r#"SELECT lr.created_at_ms, lr.protocol, lr.route, lr.worktree,
                          lr.client_model, a.backend, a.backend_model,
                          a.input_tokens, a.output_tokens, a.cache_read_tokens,
                          a.cache_creation_tokens, a.finished_at_ms, a.started_at_ms
                   FROM model_proxy_ledger_requests lr
                   JOIN model_proxy_attempts a ON a.request_id = lr.id
                   WHERE lr.id = ?1 AND a.attempt_no = ?2"#,
                params![receipt.request_id, receipt.attempt_no],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                        row.get(11)?,
                        row.get(12)?,
                    ))
                },
            )?;
            let compatibility_cost = receipt
                .local_billed_micro_usd
                .as_deref()
                .or(receipt.estimate_micro_usd.as_deref())
                .or(receipt.provider_actual_micro_usd.as_deref())
                .and_then(|amount| amount.parse::<u128>().ok())
                .map(|amount| amount as f64 / 1_000_000.0)
                .unwrap_or(0.0);
            conn.execute(
                r#"INSERT INTO model_proxy_requests
                   (ts_ms, protocol, route, worktree, client_model, backend, backend_model,
                    input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                    cost_usd, cost_source, outcome, duration_ms)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)"#,
                params![
                    compatibility.11,
                    compatibility.1,
                    compatibility.2,
                    compatibility.3,
                    compatibility.4,
                    compatibility.5,
                    compatibility.6,
                    compatibility.7,
                    compatibility.8,
                    compatibility.9,
                    compatibility.10,
                    compatibility_cost,
                    receipt.cost_source,
                    receipt.outcome,
                    compatibility.11.saturating_sub(compatibility.12)
                ],
            )?;
            let legacy_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO model_proxy_compat_links (legacy_request_id, request_id, attempt_no) \
                 VALUES (?1, ?2, ?3)",
                params![legacy_id, receipt.request_id, receipt.attempt_no],
            )?;
            let (tenant_scope, worktree): (String, Option<String>) = conn.query_row(
                "SELECT tenant_scope, worktree FROM model_proxy_ledger_requests WHERE id = ?1",
                params![receipt.request_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let receipt_id: i64 = conn.query_row(
                "SELECT id FROM model_proxy_receipts WHERE attempt_id = ?1",
                params![attempt_id],
                |row| row.get(0),
            )?;
            conn.execute(
                r#"INSERT OR IGNORE INTO model_proxy_scope_memberships
                   (receipt_id, tenant_scope, scope_kind, scope_key)
                   VALUES (?1, ?2, 'tenant', ?2)"#,
                params![receipt_id, tenant_scope],
            )?;
            if let Some(worktree) = worktree.filter(|value| !value.is_empty()) {
                conn.execute(
                    r#"INSERT OR IGNORE INTO model_proxy_scope_memberships
                       (receipt_id, tenant_scope, scope_kind, scope_key)
                       VALUES (?1, ?2, 'worktree', ?3)"#,
                    params![receipt_id, tenant_scope, worktree],
                )?;
            }
            Ok(inserted_attempt || !already_settled)
        })();
        match result {
            Ok(inserted) => match conn.execute_batch("COMMIT") {
                Ok(()) => Ok(inserted),
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error.into())
                }
            },
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    fn allocate_model_proxy_receipt(&self, allocation: &ModelProxyScopeAllocation) -> Result<()> {
        let conn = self.conn();
        let changed = conn.execute(
            r#"INSERT INTO model_proxy_scope_memberships
               (receipt_id, tenant_scope, scope_kind, scope_key)
               SELECT r.id, lr.tenant_scope, ?4, ?5
                 FROM model_proxy_receipts r
                 JOIN model_proxy_attempts a ON a.id = r.attempt_id
                 JOIN model_proxy_ledger_requests lr ON lr.id = a.request_id
                WHERE a.request_id = ?1 AND a.attempt_no = ?2
                  AND lr.tenant_scope = ?3
                  AND (?4 <> 'tenant' OR ?5 = lr.tenant_scope)
               ON CONFLICT(receipt_id, tenant_scope, scope_kind, scope_key) DO NOTHING"#,
            params![
                allocation.request_id,
                allocation.attempt_no,
                allocation.tenant_scope,
                allocation.scope_kind,
                allocation.scope_key,
            ],
        )?;
        if changed == 0 {
            let exists: bool = conn.query_row(
                r#"SELECT EXISTS(
                     SELECT 1 FROM model_proxy_scope_memberships m
                     JOIN model_proxy_receipts r ON r.id = m.receipt_id
                     JOIN model_proxy_attempts a ON a.id = r.attempt_id
                     WHERE a.request_id = ?1 AND a.attempt_no = ?2
                       AND m.tenant_scope = ?3 AND m.scope_kind = ?4 AND m.scope_key = ?5)"#,
                params![
                    allocation.request_id,
                    allocation.attempt_no,
                    allocation.tenant_scope,
                    allocation.scope_kind,
                    allocation.scope_key
                ],
                |row| row.get(0),
            )?;
            if exists {
                return Ok(());
            }
            anyhow::bail!("model-proxy receipt does not exist for scope allocation");
        }
        Ok(())
    }

    fn put_model_proxy_attempt_hold(&self, hold: &ModelProxyAttemptHold) -> Result<()> {
        validate_micro_amount(hold.amount_micro_usd.as_ref(), "hold")?;
        self.conn().execute(
            r#"INSERT INTO model_proxy_attempt_holds_v139
               (request_id, attempt_no, state, amount_micro_usd, updated_at_ms)
               VALUES (?1, ?2, ?3, ?4, ?5)
               ON CONFLICT(request_id, attempt_no) DO UPDATE SET
                 state = excluded.state, amount_micro_usd = excluded.amount_micro_usd,
                 updated_at_ms = excluded.updated_at_ms"#,
            params![
                hold.request_id,
                hold.attempt_no,
                hold.state,
                hold.amount_micro_usd,
                hold.updated_at_ms
            ],
        )?;
        Ok(())
    }

    fn model_proxy_attempt_holds(&self, request_id: i64) -> Result<Vec<ModelProxyAttemptHold>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT request_id, attempt_no, state, amount_micro_usd, updated_at_ms \
             FROM model_proxy_attempt_holds_v139 WHERE request_id = ?1 ORDER BY attempt_no",
        )?;
        Ok(stmt
            .query_map(params![request_id], |row| {
                Ok(ModelProxyAttemptHold {
                    request_id: row.get(0)?,
                    attempt_no: row.get(1)?,
                    state: row.get(2)?,
                    amount_micro_usd: row.get(3)?,
                    updated_at_ms: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn append_model_proxy_receipt_adjustment(
        &self,
        adjustment: &ModelProxyReceiptAdjustment,
    ) -> Result<bool> {
        for (value, label) in [
            (&adjustment.signed_actual_micro_usd, "adjusted actual"),
            (
                &adjustment.signed_local_billed_micro_usd,
                "adjusted local billed",
            ),
        ] {
            if let Some(value) = value {
                value.parse::<i64>().with_context(|| {
                    format!("invalid signed {label} micro-USD amount {value:?}")
                })?;
            }
        }
        let changed = self.conn().execute(
            r#"INSERT INTO model_proxy_receipt_adjustments
               (receipt_id, adjustment_key, signed_actual_micro_usd,
                signed_local_billed_micro_usd, reason, created_at_ms)
               SELECT r.id, ?3, ?4, ?5, ?6, ?7
                 FROM model_proxy_receipts r JOIN model_proxy_attempts a ON a.id = r.attempt_id
                WHERE a.request_id = ?1 AND a.attempt_no = ?2
               ON CONFLICT(receipt_id, adjustment_key) DO NOTHING"#,
            params![
                adjustment.request_id,
                adjustment.attempt_no,
                adjustment.adjustment_key,
                adjustment.signed_actual_micro_usd,
                adjustment.signed_local_billed_micro_usd,
                adjustment.reason,
                adjustment.created_at_ms
            ],
        )?;
        if changed == 0 {
            let receipt_exists: bool = self.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM model_proxy_attempts a \
                 JOIN model_proxy_receipts r ON r.attempt_id = a.id \
                 WHERE a.request_id = ?1 AND a.attempt_no = ?2)",
                params![adjustment.request_id, adjustment.attempt_no],
                |row| row.get(0),
            )?;
            anyhow::ensure!(
                receipt_exists,
                "model-proxy receipt does not exist for adjustment"
            );
        }
        Ok(changed == 1)
    }

    fn model_proxy_receipt_adjustments(
        &self,
        request_id: i64,
        attempt_no: i64,
    ) -> Result<Vec<ModelProxyReceiptAdjustment>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            r#"SELECT a.request_id, a.attempt_no, x.adjustment_key,
                      x.signed_actual_micro_usd, x.signed_local_billed_micro_usd,
                      x.reason, x.created_at_ms
               FROM model_proxy_receipt_adjustments x
               JOIN model_proxy_receipts r ON r.id = x.receipt_id
               JOIN model_proxy_attempts a ON a.id = r.attempt_id
               WHERE a.request_id = ?1 AND a.attempt_no = ?2
               ORDER BY x.id"#,
        )?;
        Ok(stmt
            .query_map(params![request_id, attempt_no], |row| {
                Ok(ModelProxyReceiptAdjustment {
                    request_id: row.get(0)?,
                    attempt_no: row.get(1)?,
                    adjustment_key: row.get(2)?,
                    signed_actual_micro_usd: row.get(3)?,
                    signed_local_billed_micro_usd: row.get(4)?,
                    reason: row.get(5)?,
                    created_at_ms: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn rebuild_model_proxy_scope_balances(&self) -> Result<Vec<ModelProxyScopeBalance>> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<Vec<ModelProxyScopeBalance>> {
            let adjustments = {
                let mut stmt = conn.prepare(
                    "SELECT receipt_id, signed_actual_micro_usd, signed_local_billed_micro_usd \
                     FROM model_proxy_receipt_adjustments ORDER BY id",
                )?;
                let mut totals = std::collections::BTreeMap::<i64, (i128, i128)>::new();
                let rows = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })?;
                for row in rows {
                    let (receipt_id, actual, local) = row?;
                    let total = totals.entry(receipt_id).or_default();
                    if let Some(value) = actual {
                        let parsed = value.parse::<i64>().with_context(|| {
                            format!("invalid signed adjusted actual micro-USD amount {value:?}")
                        })?;
                        total.0 = total
                            .0
                            .checked_add(i128::from(parsed))
                            .context("signed actual adjustment total overflow")?;
                    }
                    if let Some(value) = local {
                        let parsed = value.parse::<i64>().with_context(|| {
                            format!(
                                "invalid signed adjusted local billed micro-USD amount {value:?}"
                            )
                        })?;
                        total.1 = total
                            .1
                            .checked_add(i128::from(parsed))
                            .context("signed local billed adjustment total overflow")?;
                    }
                }
                totals
            };
            let rows = {
                let mut stmt = conn.prepare(
                    r#"SELECT m.tenant_scope, m.scope_kind, m.scope_key,
                              r.id, r.local_billed_micro_usd, r.provider_actual_micro_usd,
                              r.legacy_cost_usd
                       FROM model_proxy_scope_memberships m
                       JOIN model_proxy_receipts r ON r.id = m.receipt_id
                       ORDER BY m.tenant_scope, m.scope_kind, m.scope_key, r.id"#,
                )?;
                stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<f64>>(6)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let mut totals = std::collections::BTreeMap::<
                (String, String, String),
                (u128, u128, i64, i64, f64),
            >::new();
            for (tenant, kind, key, receipt_id, local, actual, legacy) in rows {
                let (actual_adj, local_adj) =
                    adjustments.get(&receipt_id).copied().unwrap_or((0, 0));
                let total = totals.entry((tenant, kind, key)).or_default();
                if let Some(value) = local {
                    let base = value.parse::<u128>().with_context(|| {
                        format!("invalid local billed micro-USD amount {value:?}")
                    })?;
                    total.0 = total
                        .0
                        .checked_add(base)
                        .context("scope local billing overflow")?;
                    if local_adj >= 0 {
                        let delta =
                            u128::try_from(local_adj).context("scope local adjustment overflow")?;
                        total.0 = total
                            .0
                            .checked_add(delta)
                            .context("scope local adjustment overflow")?;
                    } else {
                        total.0 = total
                            .0
                            .checked_sub(local_adj.unsigned_abs())
                            .context("local adjustment exceeds billed total")?;
                    }
                } else {
                    total.3 = total
                        .3
                        .checked_add(1)
                        .context("scope unknown local billing count overflow")?;
                }
                if let Some(value) = actual {
                    let base = value.parse::<u128>().with_context(|| {
                        format!("invalid provider actual micro-USD amount {value:?}")
                    })?;
                    total.1 = total
                        .1
                        .checked_add(base)
                        .context("scope actual billing overflow")?;
                    if actual_adj >= 0 {
                        let delta = u128::try_from(actual_adj)
                            .context("scope actual adjustment overflow")?;
                        total.1 = total
                            .1
                            .checked_add(delta)
                            .context("scope actual adjustment overflow")?;
                    } else {
                        total.1 = total
                            .1
                            .checked_sub(actual_adj.unsigned_abs())
                            .context("actual adjustment exceeds receipt total")?;
                    }
                } else {
                    total.2 = total
                        .2
                        .checked_add(1)
                        .context("scope unknown actual count overflow")?;
                }
                if let Some(value) = legacy {
                    total.4 += value;
                }
            }
            let balances = totals
                .into_iter()
                .map(
                    |(
                        (tenant_scope, scope_kind, scope_key),
                        (local, actual, unknown_actual, unknown_local, legacy_cost),
                    )| ModelProxyScopeBalance {
                        tenant_scope,
                        scope_kind,
                        scope_key,
                        known_local_billed_micro_usd: local.to_string(),
                        known_actual_micro_usd: actual.to_string(),
                        unknown_actual_receipts: unknown_actual,
                        unknown_local_billed_receipts: unknown_local,
                        legacy_cost_usd: legacy_cost,
                    },
                )
                .collect::<Vec<_>>();
            conn.execute("DELETE FROM model_proxy_scope_balances_v139", [])?;
            for balance in &balances {
                conn.execute(
                    "INSERT INTO model_proxy_scope_balances_v139 \
                     (tenant_scope, scope_kind, scope_key, known_local_billed_micro_usd, \
                      known_actual_micro_usd, unknown_actual_receipts, \
                      unknown_local_billed_receipts, legacy_cost_usd) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        balance.tenant_scope,
                        balance.scope_kind,
                        balance.scope_key,
                        balance.known_local_billed_micro_usd,
                        balance.known_actual_micro_usd,
                        balance.unknown_actual_receipts,
                        balance.unknown_local_billed_receipts,
                        balance.legacy_cost_usd,
                    ],
                )?;
            }
            Ok(balances)
        })();
        match result {
            Ok(balances) => match conn.execute_batch("COMMIT") {
                Ok(()) => Ok(balances),
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error.into())
                }
            },
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    fn put_model_proxy_request(&self, row: &ModelProxyRequestRow) -> Result<()> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            conn.execute(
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
            let legacy_id = conn.last_insert_rowid();
            let idem = stored_idempotency_key("compat-v1", &format!("legacy-row-{legacy_id}"));
            conn.execute(
                r#"INSERT INTO model_proxy_ledger_requests
               (idempotency_key, idempotency_namespace, body_sha256, created_at_ms,
                tenant_scope, worktree, protocol, route, client_model)
               VALUES (?1, 'compat-v1', NULL, ?2, 'unknown', ?3, ?4, ?5, ?6)"#,
                params![
                    idem,
                    row.ts_ms,
                    row.worktree,
                    row.protocol,
                    row.route,
                    row.client_model
                ],
            )?;
            let request_id = conn.last_insert_rowid();
            conn.execute(
                r#"INSERT INTO model_proxy_attempts
               (request_id, attempt_no, backend, backend_model, outcome, started_at_ms,
                finished_at_ms, usage_counters_json, input_tokens, output_tokens,
                cache_read_tokens, cache_creation_tokens)
               VALUES (?1, 0, ?2, ?3, ?4, ?5, ?6, '{}', ?7, ?8, ?9, ?10)"#,
                params![
                    request_id,
                    row.backend,
                    row.backend_model,
                    row.outcome,
                    row.ts_ms.saturating_sub(row.duration_ms),
                    row.ts_ms,
                    row.input_tokens,
                    row.output_tokens,
                    row.cache_read_tokens,
                    row.cache_creation_tokens
                ],
            )?;
            let attempt_id = conn.last_insert_rowid();
            let local = (row.cost_source == "subscription").then_some("0");
            conn.execute(
                r#"INSERT INTO model_proxy_receipts
               (attempt_id, tariff_revision, tariff_effective_at_ms, tariff_source,
                cost_source, legacy_cost_usd, legacy_cost_source, local_billed_micro_usd)
               VALUES (?1, 'compat-v1', ?2, 'compat-v1', ?3, ?4, ?3, ?5)"#,
                params![attempt_id, row.ts_ms, row.cost_source, row.cost_usd, local],
            )?;
            let receipt_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO model_proxy_compat_links (legacy_request_id, request_id, attempt_no) \
             VALUES (?1, ?2, 0)",
                params![legacy_id, request_id],
            )?;
            let mut membership = conn.prepare(
                "INSERT INTO model_proxy_scope_memberships \
                 (receipt_id, tenant_scope, scope_kind, scope_key) VALUES (?1, 'unknown', ?2, ?3)",
            )?;
            for (kind, key) in [
                ("tenant", "unknown"),
                ("worktree", row.worktree.as_deref().unwrap_or("")),
                ("workspace", row.workspace.as_deref().unwrap_or("")),
                ("agent", row.agent.as_deref().unwrap_or("")),
            ] {
                if !key.is_empty() {
                    membership.execute(params![receipt_id, kind, key])?;
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => match conn.execute_batch("COMMIT") {
                Ok(()) => Ok(()),
                Err(error) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    Err(error.into())
                }
            },
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    fn model_proxy_requests_since(
        &self,
        since_ms: i64,
        limit: i64,
    ) -> Result<Vec<ModelProxyRequestRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "{REQUEST_SELECT} WHERE ts_ms >= ?1 ORDER BY ts_ms DESC LIMIT ?2"
        ))?;
        let rows = stmt
            .query_map(params![since_ms, limit.max(0)], request_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn for_each_model_proxy_request_since(
        &self,
        since_ms: i64,
        visit: &mut dyn FnMut(&ModelProxyRequestRow),
    ) -> Result<()> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!("{REQUEST_SELECT} WHERE ts_ms >= ?1"))?;
        let mut rows = stmt.query(params![since_ms])?;
        while let Some(r) = rows.next()? {
            visit(&request_from_row(r)?);
        }
        Ok(())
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
        // One upsert statement, so the window test and accumulation see the row
        // as it is when the write lands. A separate read followed by a write can
        // lose concurrent spend and overwrite a kill-switch set in between.
        // The lapse test mirrors `budget_alert::window_lapsed`: a positive window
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
            idempotency_namespace: "principal:tenant-a:operation:model-proxy".into(),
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
            assert!(
                db.settle_model_proxy_attempt(&ledger_receipt(request_id))
                    .unwrap()
            );
            request_id
        };

        let db = Db::open_at(&path).unwrap();
        let mut other_namespace = ledger_request("key-1", "sha256:body-a");
        other_namespace.idempotency_namespace = "principal:tenant-b:operation:model-proxy".into();
        other_namespace.tenant_scope = "tenant-b".into();
        assert!(matches!(
            db.submit_model_proxy_request(&other_namespace).unwrap(),
            ModelProxySubmission::Inserted(other_id) if other_id != request_id
        ));
        assert_eq!(
            db.submit_model_proxy_request(&ledger_request("key-1", "sha256:body-a"))
                .unwrap(),
            ModelProxySubmission::Replayed(request_id)
        );
        assert!(
            !db.settle_model_proxy_attempt(&ledger_receipt(request_id))
                .unwrap()
        );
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
    fn canonical_receipt_projects_once_and_attempt_holds_adjustments_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("projection.sqlite");
        let (request_id, receipt) = {
            let db = Db::open_at(&path).unwrap();
            let ModelProxySubmission::Inserted(request_id) = db
                .submit_model_proxy_request(&ledger_request("shared-key", "sha256:body"))
                .unwrap()
            else {
                panic!("first submission must insert");
            };
            let mut receipt = ledger_receipt(request_id);
            receipt.provider_actual_micro_usd = Some("123".into());
            receipt.local_billed_micro_usd = Some("45".into());
            assert!(db.record_model_proxy_attempt(&receipt).unwrap());
            for attempt_no in [0, 1] {
                db.put_model_proxy_attempt_hold(&ModelProxyAttemptHold {
                    request_id,
                    attempt_no,
                    state: "held".into(),
                    amount_micro_usd: Some("900".into()),
                    updated_at_ms: 111,
                })
                .unwrap();
            }
            (request_id, receipt)
        };
        let db = Db::open_at(&path).unwrap();
        assert_eq!(db.model_proxy_attempt_holds(request_id).unwrap().len(), 2);
        assert!(
            db.settle_model_proxy_attempt(&receipt).unwrap(),
            "unsettled attempt must complete"
        );
        let mut changed_replay = receipt.clone();
        changed_replay.provider_actual_micro_usd = Some("999".into());
        assert!(!db.settle_model_proxy_attempt(&changed_replay).unwrap());
        for (kind, key) in [("tenant", "tenant-a"), ("worktree", "/repo/wt")] {
            let allocation = ModelProxyScopeAllocation {
                request_id,
                attempt_no: 0,
                tenant_scope: "tenant-a".into(),
                scope_kind: kind.into(),
                scope_key: key.into(),
            };
            db.allocate_model_proxy_receipt(&allocation).unwrap();
            db.allocate_model_proxy_receipt(&allocation).unwrap();
        }
        let adjustment = ModelProxyReceiptAdjustment {
            request_id,
            attempt_no: 0,
            adjustment_key: "provider-credit-1".into(),
            signed_actual_micro_usd: Some("2".into()),
            signed_local_billed_micro_usd: None,
            reason: "reconciliation".into(),
            created_at_ms: 200,
        };
        assert!(
            db.append_model_proxy_receipt_adjustment(&adjustment)
                .unwrap()
        );
        assert!(
            !db.append_model_proxy_receipt_adjustment(&adjustment)
                .unwrap()
        );
        assert_eq!(
            db.model_proxy_receipt_adjustments(request_id, 0).unwrap(),
            vec![adjustment.clone()]
        );
        drop(db);
        let db = Db::open_at(&path).unwrap();
        assert!(!db.settle_model_proxy_attempt(&changed_replay).unwrap());
        assert!(
            !db.append_model_proxy_receipt_adjustment(&adjustment)
                .unwrap()
        );
        assert_eq!(
            db.model_proxy_receipt_adjustments(request_id, 0).unwrap(),
            vec![adjustment]
        );
        let balances = db.rebuild_model_proxy_scope_balances().unwrap();
        assert_eq!(
            balances.len(),
            2,
            "duplicate allocation delivery adds no projection"
        );
        for balance in balances {
            assert_eq!(balance.known_actual_micro_usd, "125");
            assert_eq!(balance.known_local_billed_micro_usd, "45");
            assert_eq!(balance.unknown_actual_receipts, 0);
            assert_eq!(balance.unknown_local_billed_receipts, 0);
        }
        let (receipt_count, amount): (i64, String) = db
            .conn()
            .query_row(
                "SELECT COUNT(*), MAX(provider_actual_micro_usd) FROM model_proxy_receipts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((receipt_count, amount.as_str()), (1, "123"));
    }

    #[test]
    fn legacy_store_write_is_canonical_and_readable_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("compat.sqlite");
        {
            let db = Db::open_at(&path).unwrap();
            let mut legacy_row = req(1000, "provider-a", "ok");
            legacy_row.worktree = Some("/repo/build-host-1".into());
            db.put_model_proxy_request(&legacy_row).unwrap();
        }
        let db = Db::open_at(&path).unwrap();
        let counts: (i64, i64, i64, i64) = db
            .conn()
            .query_row(
                r#"SELECT (SELECT COUNT(*) FROM model_proxy_ledger_requests),
                      (SELECT COUNT(*) FROM model_proxy_attempts),
                      (SELECT COUNT(*) FROM model_proxy_receipts),
                      (SELECT COUNT(*) FROM model_proxy_compat_links)"#,
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(counts, (1, 1, 1, 1));
        assert_eq!(db.model_proxy_requests_since(0, 10).unwrap().len(), 1);
        let balances = db.rebuild_model_proxy_scope_balances().unwrap();
        assert!(balances.iter().any(|row| row.scope_kind == "worktree"));
    }

    #[test]
    fn malformed_v143_schema_is_rejected_on_ordinary_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.sqlite");
        let malformed = dir.path().join("malformed.sqlite");
        drop(Db::open_at(&source).unwrap());
        std::fs::copy(&source, &malformed).unwrap();
        let conn = Connection::open(&malformed).unwrap();
        conn.execute_batch("DROP TABLE model_proxy_scope_memberships")
            .unwrap();
        drop(conn);
        assert!(Db::open_at(&malformed).is_err());
    }

    #[test]
    fn failed_receipt_commit_releases_transaction_for_retry() {
        let db = Db::open_memory().unwrap();
        let ModelProxySubmission::Inserted(request_id) = db
            .submit_model_proxy_request(&ledger_request("commit-retry", "sha256:body"))
            .unwrap()
        else {
            panic!("first submission must insert");
        };
        db.conn().execute_batch(
            "PRAGMA foreign_keys=ON; \
             CREATE TEMP TABLE receipt_commit_parent(id INTEGER PRIMARY KEY); \
             CREATE TEMP TABLE receipt_commit_child(pid INTEGER REFERENCES receipt_commit_parent(id) \
                 DEFERRABLE INITIALLY DEFERRED); \
             CREATE TEMP TRIGGER fail_receipt_commit AFTER INSERT ON model_proxy_receipts \
             BEGIN INSERT INTO receipt_commit_child VALUES (999); END;",
        ).unwrap();
        assert!(
            db.settle_model_proxy_attempt(&ledger_receipt(request_id))
                .is_err()
        );
        db.conn()
            .execute_batch("DROP TRIGGER temp.fail_receipt_commit")
            .unwrap();
        assert!(
            db.settle_model_proxy_attempt(&ledger_receipt(request_id))
                .unwrap()
        );
        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM model_proxy_receipts", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn reused_key_in_same_namespace_across_tenants_conflicts() {
        let db = Db::open_memory().unwrap();
        let ModelProxySubmission::Inserted(request_id) = db
            .submit_model_proxy_request(&ledger_request("shared", "sha256:a"))
            .unwrap()
        else {
            panic!("first submission must insert");
        };
        let mut other = ledger_request("shared", "sha256:a");
        other.tenant_scope = "tenant-b".into();
        let error = match db.submit_model_proxy_request(&other) {
            Ok(submission) => panic!("cross-tenant replay must conflict, got {submission:?}"),
            Err(error) => format!("{error:#}"),
        };
        assert!(
            error.contains("across tenants"),
            "unexpected error: {error}"
        );
        assert_eq!(
            db.submit_model_proxy_request(&ledger_request("shared", "sha256:a"))
                .unwrap(),
            ModelProxySubmission::Replayed(request_id)
        );
    }

    #[test]
    fn same_key_and_worktree_are_isolated_by_tenant_namespace() {
        let db = Db::open_memory().unwrap();
        let request_a = db
            .submit_model_proxy_request(&ledger_request("shared", "sha256:a"))
            .unwrap();
        let mut other = ledger_request("shared", "sha256:a");
        other.idempotency_namespace = "principal:tenant-b:operation:model-proxy".into();
        other.tenant_scope = "tenant-b".into();
        let request_b = db.submit_model_proxy_request(&other).unwrap();
        let (ModelProxySubmission::Inserted(id_a), ModelProxySubmission::Inserted(id_b)) =
            (request_a, request_b)
        else {
            panic!("separate namespaces insert independently");
        };
        for request_id in [id_a, id_b] {
            let mut receipt = ledger_receipt(request_id);
            receipt.provider_actual_micro_usd = Some("50".into());
            db.settle_model_proxy_attempt(&receipt).unwrap();
        }
        let worktrees = db
            .rebuild_model_proxy_scope_balances()
            .unwrap()
            .into_iter()
            .filter(|balance| balance.scope_kind == "worktree")
            .collect::<Vec<_>>();
        assert_eq!(worktrees.len(), 2);
        assert_eq!(worktrees[0].scope_key, worktrees[1].scope_key);
        assert_ne!(worktrees[0].tenant_scope, worktrees[1].tenant_scope);
        assert_eq!(worktrees[0].known_actual_micro_usd, "50");
        assert_eq!(worktrees[1].known_actual_micro_usd, "50");
    }

    #[test]
    fn malformed_decimal_receipts_are_rejected_before_persistence() {
        let db = Db::open_memory().unwrap();
        let ModelProxySubmission::Inserted(request_id) = db
            .submit_model_proxy_request(&ledger_request("malformed", "sha256:body"))
            .unwrap()
        else {
            panic!("first submission must insert");
        };
        let mut receipt = ledger_receipt(request_id);
        receipt.provider_actual_micro_usd = Some("not-a-number".into());
        assert!(db.settle_model_proxy_attempt(&receipt).is_err());
        let attempts: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM model_proxy_attempts", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(attempts, 0);
    }

    #[test]
    fn scope_rebuild_serializes_with_a_separate_connection_writer() {
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rebuild-contention.sqlite");
        let mut db = Db::open_at(&path).unwrap();
        let ModelProxySubmission::Inserted(request_id) = db
            .submit_model_proxy_request(&ledger_request("contention", "sha256:body"))
            .unwrap()
        else {
            panic!("first submission must insert");
        };
        let mut receipt = ledger_receipt(request_id);
        receipt.provider_actual_micro_usd = Some("25".into());
        db.settle_model_proxy_attempt(&receipt).unwrap();
        db.conn_mut().busy_timeout(Duration::ZERO).unwrap();
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(db.rebuild_model_proxy_scope_balances().is_err());
        writer.execute_batch("ROLLBACK").unwrap();
        let rows = db.rebuild_model_proxy_scope_balances().unwrap();
        assert!(rows.iter().any(|row| row.known_actual_micro_usd == "25"));
    }

    #[test]
    fn durable_v137_upgrade_preserves_scoped_legacy_cost_and_uncertainty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-v137.sqlite");
        {
            let db = Db::open_at(&path).unwrap();
            db.conn()
                .execute(
                    r#"INSERT INTO model_proxy_requests
                   (ts_ms, protocol, route, agent, worktree, workspace, client_model,
                    backend, backend_model, cost_usd, cost_source, outcome)
                   VALUES (1000, 'openai', 'standard', 'agent-a', '/repo/build-host-1',
                           '/repo', 'm', 'provider-a', 'pm', 0.02, 'estimate', 'ok')"#,
                    [],
                )
                .unwrap();
            db.conn().execute(
                r#"INSERT INTO model_proxy_requests
                   (ts_ms, protocol, route, worktree, client_model, backend, backend_model,
                    cost_usd, cost_source, outcome)
                   VALUES (1100, 'openai', 'standard', '/repo/build-host-1', 'm', 'provider-a', 'pm',
                           0.0, 'subscription', 'ok')"#,
                [],
            ).unwrap();
            db.conn()
                .execute(
                    r#"INSERT INTO model_proxy_requests
                   (ts_ms, protocol, route, client_model, backend, backend_model,
                    worktree, cost_usd, cost_source, outcome)
                   VALUES (1200, 'openai', 'standard', 'm', 'provider-a', 'pm',
                           '/repo/build-host-1', 0.0, 'unknown', 'all_failed')"#,
                    [],
                )
                .unwrap();
            db.conn()
                .execute_batch(
                    "DROP TABLE model_proxy_compat_links; \
                 DROP TABLE model_proxy_receipt_adjustments; \
                 DROP TABLE model_proxy_scope_memberships; \
                 DROP TABLE model_proxy_scope_allocations; \
                 DROP TABLE model_proxy_scope_balances; \
                 DROP TABLE model_proxy_scope_balances_v139; \
                 DROP TABLE model_proxy_holds; \
                 DROP TABLE model_proxy_attempt_holds_v139; \
                 DROP TABLE model_proxy_receipts; \
                 DROP TABLE model_proxy_attempts; \
                 DROP TABLE model_proxy_ledger_requests; \
                 PRAGMA user_version = 137;",
                )
                .unwrap();
        }
        let db = Db::open_at(&path).unwrap();
        let (receipt_count, known_legacy, local_known_zero, actual_known): (i64, f64, i64, i64) =
            db.conn()
                .query_row(
                    r#"SELECT COUNT(*), SUM(COALESCE(legacy_cost_usd, 0)),
                          SUM(local_billed_micro_usd = '0'),
                          SUM(provider_actual_micro_usd IS NOT NULL)
                   FROM model_proxy_receipts"#,
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
        assert_eq!(receipt_count, 3);
        assert!((known_legacy - 0.02).abs() < f64::EPSILON);
        assert_eq!(
            local_known_zero, 1,
            "subscription zero remains known local billing"
        );
        assert_eq!(
            actual_known, 0,
            "legacy cost never establishes provider actual"
        );
        let first = db.rebuild_model_proxy_scope_balances().unwrap();
        let worktree = first
            .iter()
            .find(|row| row.scope_kind == "worktree")
            .unwrap();
        assert_eq!(worktree.tenant_scope, "unknown");
        assert!((worktree.legacy_cost_usd - 0.02).abs() < f64::EPSILON);
        assert_eq!(worktree.unknown_actual_receipts, 3);
        assert_eq!(worktree.unknown_local_billed_receipts, 2);
        drop(db);
        let reopened = Db::open_at(&path).unwrap();
        assert_eq!(
            reopened.rebuild_model_proxy_scope_balances().unwrap(),
            first
        );
        let receipt_count: i64 = reopened
            .conn()
            .query_row("SELECT COUNT(*) FROM model_proxy_receipts", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            receipt_count, 3,
            "reopen and rebuild do not duplicate historical charges"
        );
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
        for (scope_kind, scope_key) in [("worktree", "/repo/wt"), ("tenant", "tenant-a")] {
            db.allocate_model_proxy_receipt(&ModelProxyScopeAllocation {
                request_id,
                attempt_no: 0,
                tenant_scope: "tenant-a".into(),
                scope_kind: scope_kind.into(),
                scope_key: scope_key.into(),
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
        assert_eq!(worktree.known_local_billed_micro_usd, "0");
        assert_eq!(worktree.unknown_actual_receipts, 1);
        assert_eq!(worktree.unknown_local_billed_receipts, 0);
        let tenant = first.iter().find(|row| row.scope_kind == "tenant").unwrap();
        assert_eq!(tenant.known_local_billed_micro_usd, "0");
        assert_eq!(tenant.unknown_actual_receipts, 1);
        assert_eq!(tenant.unknown_local_billed_receipts, 0);
    }

    #[test]
    fn audit_row_prepares_scope_membership_insert_once() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut db = Db::open_memory().unwrap();
        let inserts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&inserts);
        db.conn_mut()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Insert {
                    table_name: "model_proxy_scope_memberships",
                } = ctx.action
                {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                Authorization::Allow
            }))
            .unwrap();

        let mut row = req(1000, "provider-a", "ok");
        row.worktree = Some("/repo/build-host-1".into());
        row.workspace = Some("workspace-a".into());
        row.agent = Some("agent-a".into());
        db.put_model_proxy_request(&row).unwrap();

        let scopes: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM model_proxy_scope_memberships",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(scopes, 4);
        assert_eq!(
            inserts.load(Ordering::SeqCst),
            1,
            "the membership insert should be prepared once per audit row"
        );
    }

    #[test]
    fn scope_rebuild_sums_large_adjustments_without_sql_integer_overflow() {
        let db = Db::open_memory().unwrap();
        let ModelProxySubmission::Inserted(request_id) = db
            .submit_model_proxy_request(&ledger_request("big-adj", "sha256:body"))
            .unwrap()
        else {
            panic!("first submission must insert");
        };
        let mut receipt = ledger_receipt(request_id);
        receipt.provider_actual_micro_usd = Some("10".into());
        receipt.local_billed_micro_usd = Some("10".into());
        db.settle_model_proxy_attempt(&receipt).unwrap();
        for key in ["adj-1", "adj-2"] {
            assert!(
                db.append_model_proxy_receipt_adjustment(&ModelProxyReceiptAdjustment {
                    request_id,
                    attempt_no: 0,
                    adjustment_key: key.into(),
                    signed_actual_micro_usd: Some(i64::MAX.to_string()),
                    signed_local_billed_micro_usd: Some(i64::MAX.to_string()),
                    reason: "large".into(),
                    created_at_ms: 1,
                })
                .unwrap()
            );
        }
        let balances = db.rebuild_model_proxy_scope_balances().unwrap();
        let expected = (10u128 + 2 * i64::MAX as u128).to_string();
        let tenant = balances
            .iter()
            .find(|row| row.scope_kind == "tenant")
            .unwrap();
        assert_eq!(tenant.known_actual_micro_usd, expected);
        assert_eq!(tenant.known_local_billed_micro_usd, expected);
    }

    #[test]
    fn scope_rebuild_rejects_malformed_persisted_adjustments_without_rewriting_projection() {
        let db = Db::open_memory().unwrap();
        let ModelProxySubmission::Inserted(request_id) = db
            .submit_model_proxy_request(&ledger_request("malformed-adj", "sha256:body"))
            .unwrap()
        else {
            panic!("first submission must insert");
        };
        let mut receipt = ledger_receipt(request_id);
        receipt.provider_actual_micro_usd = Some("10".into());
        receipt.local_billed_micro_usd = Some("10".into());
        db.settle_model_proxy_attempt(&receipt).unwrap();
        let previous = db.rebuild_model_proxy_scope_balances().unwrap();
        assert!(previous.iter().any(|row| row.scope_kind == "tenant"));

        let receipt_id: i64 = db
            .conn()
            .query_row(
                "SELECT r.id FROM model_proxy_receipts r \
                 JOIN model_proxy_attempts a ON a.id = r.attempt_id \
                 WHERE a.request_id = ?1 AND a.attempt_no = 0",
                params![request_id],
                |row| row.get(0),
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO model_proxy_receipt_adjustments \
                 (receipt_id, adjustment_key, signed_actual_micro_usd, \
                  signed_local_billed_micro_usd, reason, created_at_ms) \
                 VALUES (?1, 'malformed', 'not-a-number', NULL, 'corrupt', 1)",
                params![receipt_id],
            )
            .unwrap();

        let error = db.rebuild_model_proxy_scope_balances().unwrap_err();
        assert!(
            format!("{error:#}").contains("invalid signed adjusted actual"),
            "unexpected error: {error:#}"
        );
        let persisted = {
            let mut stmt = db
                .conn()
                .prepare(
                    "SELECT tenant_scope, scope_kind, scope_key, known_local_billed_micro_usd, \
                            known_actual_micro_usd, unknown_actual_receipts, \
                            unknown_local_billed_receipts, legacy_cost_usd \
                     FROM model_proxy_scope_balances_v139 \
                     ORDER BY tenant_scope, scope_kind, scope_key",
                )
                .unwrap();
            #[allow(clippy::let_and_return)]
            let rows = stmt
                .query_map([], |row| {
                    Ok(ModelProxyScopeBalance {
                        tenant_scope: row.get(0)?,
                        scope_kind: row.get(1)?,
                        scope_key: row.get(2)?,
                        known_local_billed_micro_usd: row.get(3)?,
                        known_actual_micro_usd: row.get(4)?,
                        unknown_actual_receipts: row.get(5)?,
                        unknown_local_billed_receipts: row.get(6)?,
                        legacy_cost_usd: row.get(7)?,
                    })
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            rows
        };
        assert_eq!(
            persisted, previous,
            "a failed rebuild must leave the previous projection intact"
        );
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
    fn for_each_request_visits_the_whole_window_uncapped() {
        let db = Db::open_memory().unwrap();
        for ts in 0..10_050 {
            // Each put opens its own transaction.
            db.put_model_proxy_request(&req(ts, "openrouter", "ok"))
                .unwrap();
        }
        let mut seen = Vec::new();
        db.for_each_model_proxy_request_since(50, &mut |r| seen.push(r.ts_ms))
            .unwrap();
        assert_eq!(seen.len(), 10_000, "rows before since_ms are excluded");
        assert_eq!(
            seen.iter().min(),
            Some(&50),
            "the oldest in-window row is kept"
        );
        let mut all = 0;
        db.for_each_model_proxy_request_since(0, &mut |_| all += 1)
            .unwrap();
        assert_eq!(all, 10_050, "no fixed cap on the scan");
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
    /// (another process flipping the kill-switch and recording spend) must keep
    /// its kill-switch and spend. The TEMP trigger plays that writer.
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
    fn spend_accumulator_saturates_instead_of_overflowing() {
        // THE-3458: a cumulative window fed huge/bogus usage must not overflow
        // i64 (debug panic / release wrap-to-negative that resets the budget).
        let db = Db::open_memory().unwrap();
        db.add_model_proxy_spend("agent:big", i64::MAX - 10, 0.0, 0, 0)
            .unwrap();
        db.set_model_proxy_kill_switch("agent:big", true).unwrap();
        let r = db
            .add_model_proxy_spend("agent:big", 100, 0.0, 1, 0)
            .unwrap();
        assert_eq!(r.spent_tokens, i64::MAX);
        let r = db
            .add_model_proxy_spend("agent:big", i64::MAX, 0.0, 2, 0)
            .unwrap();
        assert_eq!(r.spent_tokens, i64::MAX);
        let stored = db.model_proxy_budget_state("agent:big").unwrap().unwrap();
        assert_eq!(stored.spent_tokens, i64::MAX, "row stays readable as i64");
        assert!(
            stored.killed,
            "overflow saturation must preserve kill switch"
        );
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
