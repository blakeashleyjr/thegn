//! v40: the control-plane registry — `daemons` (running pane daemons),
//! `session_leases` (grace periods keeping detached PTYs warm), and `pairings`
//! (hashed scoped tokens for thin clients). SQLite impl of
//! [`crate::store::ControlStore`].
//!
//! Secrets never land here in plaintext: the caller (host/svc, which has the
//! CSPRNG and the hasher) stores only the sha-256 hex of a token's secret half;
//! this layer stores + matches opaque strings so it stays pure and testable.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::db::Db;
use crate::idempotency::{
    Fingerprint, IDEMPOTENCY_ROWS_PER_PRINCIPAL, IDEMPOTENCY_TTL_MS, IdempotencyKey,
    IdempotencyRecord, IdempotencyState, StoredResponse,
};
use crate::store::{
    ControlStore, DaemonRow, IdempotencyStore, LeaseRow, PairingRow, RouteCredentialRotation,
    RouteCredentialState,
};

/// Create the control-plane tables. Idempotent (`IF NOT EXISTS`), so re-running
/// an already-migrated DB is a no-op.
pub(crate) fn migrate_v40(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS daemons (
            daemon_id    TEXT PRIMARY KEY,
            pid          INTEGER NOT NULL,
            scope        TEXT NOT NULL,
            endpoint     TEXT NOT NULL,
            tcp_addr     TEXT,
            hostname     TEXT NOT NULL,
            version      TEXT NOT NULL DEFAULT '',
            started_at   INTEGER NOT NULL,
            heartbeat_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_daemons_scope ON daemons(scope);
        CREATE TABLE IF NOT EXISTS session_leases (
            lease_id   INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            daemon_id  TEXT NOT NULL,
            client_id  TEXT,
            kind       TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_leases_daemon  ON session_leases(daemon_id, expires_at);
        CREATE INDEX IF NOT EXISTS idx_leases_session ON session_leases(session_id);
        CREATE TABLE IF NOT EXISTS pairings (
            pairing_id  TEXT PRIMARY KEY,
            kind        TEXT NOT NULL,
            token_hash  TEXT NOT NULL,
            scope       TEXT NOT NULL,
            label       TEXT NOT NULL DEFAULT '',
            parent_id   TEXT,
            created_at  INTEGER NOT NULL,
            expires_at  INTEGER,
            redeemed_at INTEGER,
            approved_at INTEGER,
            revoked_at  INTEGER,
            allow_topics TEXT NOT NULL DEFAULT '[]'
        );
        "#,
    )?;
    Ok(())
}

/// v68: preserve the actual TCP bind address and persist the separately
/// advertised public origin used by off-host route clients.
pub(crate) fn migrate_v68(conn: &Connection) -> Result<()> {
    let has_control_origin: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('daemons') WHERE name = 'control_origin')",
        [],
        |row| row.get(0),
    )?;
    if !has_control_origin {
        conn.execute("ALTER TABLE daemons ADD COLUMN control_origin TEXT", [])?;
    }
    Ok(())
}

pub(crate) fn verify_v68_schema(conn: &Connection) -> Result<()> {
    conn.prepare("SELECT tcp_addr, control_origin FROM daemons LIMIT 0")?;
    Ok(())
}

/// v133: persist secret-free route credential publication progress.
pub(crate) fn migrate_v133(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS route_credential_rotations (
            operation_id TEXT PRIMARY KEY,
            owner TEXT NOT NULL,
            worktree TEXT NOT NULL,
            generation TEXT NOT NULL,
            predecessor_pairing_id TEXT,
            successor_pairing_id TEXT,
            state TEXT NOT NULL CHECK (state IN ('pending', 'verified', 'active', 'retiring')),
            updated_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_route_credential_rotation_scope
            ON route_credential_rotations(owner, worktree, updated_at DESC);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_route_credential_rotation_generation
            ON route_credential_rotations(owner, worktree, generation);",
    )?;
    Ok(())
}

pub(crate) fn verify_v133_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT operation_id, owner, worktree, generation, predecessor_pairing_id, \
         successor_pairing_id, state, updated_at FROM route_credential_rotations LIMIT 0",
    )?;
    Ok(())
}

/// v136: pairings gain nullable `device_kind`, `device_policy` and
/// `bound_peer` (THE-3142-S1). Existing rows read back NULL in all three.
/// Idempotent: each column is added only when missing.
pub(crate) fn migrate_v136(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    for column in ["device_kind", "device_policy", "bound_peer"] {
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('pairings') WHERE name = ?1)",
            params![column],
            |row| row.get(0),
        )?;
        if !exists {
            let definition = if column == "device_kind" {
                "device_kind TEXT CHECK (device_kind IS NULL OR device_kind = 'phone')"
            } else {
                column
            };
            tx.execute(&format!("ALTER TABLE pairings ADD COLUMN {definition}"), [])?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn verify_v136_schema(conn: &Connection) -> Result<()> {
    conn.prepare("SELECT device_kind, device_policy, bound_peer FROM pairings LIMIT 0")
        .map_err(|e| {
            anyhow::anyhow!("schema v136 pairings table is missing device columns ({e})")
        })?;
    Ok(())
}

/// Schema step for `pairings.allow_topics` (numbered at [`crate::db::SCHEMA_VERSION`]): persist per-pairing user-level view grants.
pub(crate) fn migrate_pairing_allow_topics(conn: &Connection) -> Result<()> {
    let has_allow_topics: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('pairings') WHERE name = 'allow_topics')",
        [],
        |row| row.get(0),
    )?;
    if !has_allow_topics {
        conn.execute(
            "ALTER TABLE pairings ADD COLUMN allow_topics TEXT NOT NULL DEFAULT '[]'",
            [],
        )?;
    }
    Ok(())
}

pub(crate) fn verify_pairing_allow_topics_schema(conn: &Connection) -> Result<()> {
    conn.prepare("SELECT allow_topics FROM pairings LIMIT 0")?;
    Ok(())
}

/// Schema step for `control_idempotency` (numbered at [`crate::db::SCHEMA_VERSION`]): durable idempotency claims and replayable control API responses.
pub(crate) fn migrate_control_idempotency(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS control_idempotency (
            principal     TEXT NOT NULL,
            key           TEXT NOT NULL,
            capability    TEXT NOT NULL,
            fingerprint   BLOB NOT NULL CHECK(length(fingerprint) = 32),
            state         TEXT NOT NULL CHECK(state IN ('in_flight', 'done', 'unknown')),
            status        INTEGER,
            code          TEXT,
            body          BLOB,
            body_truncated INTEGER NOT NULL DEFAULT 0 CHECK(body_truncated IN (0, 1)),
            epoch         TEXT NOT NULL,
            created_ms    INTEGER NOT NULL,
            completed_ms  INTEGER,
            PRIMARY KEY (principal, key),
            CHECK ((state = 'done' AND status IS NOT NULL AND completed_ms IS NOT NULL)
                OR (state != 'done' AND status IS NULL AND code IS NULL AND body IS NULL
                    AND body_truncated = 0 AND completed_ms IS NULL))
        );
        CREATE INDEX IF NOT EXISTS idx_control_idempotency_completed
            ON control_idempotency(principal, completed_ms, key) WHERE state = 'done';
        CREATE TABLE IF NOT EXISTS control_idempotency_maintenance (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            last_evicted_ms INTEGER NOT NULL
        );
        INSERT OR IGNORE INTO control_idempotency_maintenance(singleton, last_evicted_ms)
            VALUES (1, 0);
        "#,
    )?;
    Ok(())
}

pub(crate) fn verify_control_idempotency_schema(conn: &Connection) -> Result<()> {
    conn.prepare(
        "SELECT principal, key, capability, fingerprint, state, status, code, body, \
                body_truncated, epoch, created_ms, completed_ms \
         FROM control_idempotency LIMIT 0",
    )?;
    conn.prepare("SELECT last_evicted_ms FROM control_idempotency_maintenance LIMIT 0")?;
    Ok(())
}

fn idempotency_row(row: &Row<'_>) -> rusqlite::Result<IdempotencyRecord> {
    let digest: Vec<u8> = row.get(3)?;
    let fingerprint: [u8; 32] = digest.try_into().map_err(|bytes: Vec<u8>| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Blob,
            format!(
                "expected 32-byte idempotency fingerprint, got {} bytes",
                bytes.len()
            )
            .into(),
        )
    })?;
    let state_name: String = row.get(4)?;
    let status_raw: Option<i64> = row.get(5)?;
    let code: Option<String> = row.get(6)?;
    let body: Option<Vec<u8>> = row.get(7)?;
    let truncated: bool = row.get(8)?;
    let state = match state_name.as_str() {
        "in_flight" => IdempotencyState::InFlight,
        "unknown" => IdempotencyState::Unknown,
        "done" => IdempotencyState::Done(StoredResponse {
            status: u16::try_from(status_raw.ok_or_else(|| rusqlite::Error::InvalidQuery)?)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            code,
            body,
            truncated,
        }),
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(IdempotencyRecord {
        identity: IdempotencyKey {
            principal: row.get(0)?,
            key: row.get(1)?,
        },
        capability: row.get(2)?,
        fingerprint: Fingerprint(fingerprint),
        state,
        epoch: row.get(9)?,
        created_ms: row.get(10)?,
        completed_ms: row.get(11)?,
    })
}

fn daemon_row(r: &Row<'_>) -> rusqlite::Result<DaemonRow> {
    Ok(DaemonRow {
        daemon_id: r.get(0)?,
        pid: r.get(1)?,
        scope: r.get(2)?,
        endpoint: r.get(3)?,
        tcp_addr: r.get(4)?,
        control_origin: r.get(5)?,
        hostname: r.get(6)?,
        version: r.get(7)?,
        started_at: r.get(8)?,
        heartbeat_at: r.get(9)?,
    })
}

const DAEMON_COLS: &str = "daemon_id, pid, scope, endpoint, tcp_addr, control_origin, hostname, version, started_at, heartbeat_at";

fn newest_in_scope_sql() -> String {
    format!(
        "SELECT {DAEMON_COLS} FROM daemons INDEXED BY idx_daemons_scope_heartbeat WHERE scope = ?1 ORDER BY heartbeat_at DESC, rowid DESC LIMIT ?2"
    )
}

fn lease_row(r: &Row<'_>) -> rusqlite::Result<LeaseRow> {
    Ok(LeaseRow {
        lease_id: r.get(0)?,
        session_id: r.get(1)?,
        daemon_id: r.get(2)?,
        client_id: r.get(3)?,
        kind: r.get(4)?,
        created_at: r.get(5)?,
        expires_at: r.get(6)?,
    })
}

const LEASE_COLS: &str = "lease_id, session_id, daemon_id, client_id, kind, created_at, expires_at";

fn pairing_row(r: &Row<'_>) -> rusqlite::Result<PairingRow> {
    Ok(PairingRow {
        pairing_id: r.get(0)?,
        kind: r.get(1)?,
        token_hash: r.get(2)?,
        scope: r.get(3)?,
        allow_topics: serde_json::from_str(&r.get::<_, String>(14)?).unwrap_or_default(),
        label: r.get(4)?,
        parent_id: r.get(5)?,
        created_at: r.get(6)?,
        expires_at: r.get(7)?,
        redeemed_at: r.get(8)?,
        approved_at: r.get(9)?,
        revoked_at: r.get(10)?,
        device_kind: r.get(11)?,
        device_policy: r.get(12)?,
        bound_peer: r.get(13)?,
    })
}

fn route_credential_rotation_row(r: &Row<'_>) -> rusqlite::Result<RouteCredentialRotation> {
    let state: String = r.get(6)?;
    Ok(RouteCredentialRotation {
        operation_id: r.get(0)?,
        owner: r.get(1)?,
        worktree: r.get(2)?,
        generation: r.get(3)?,
        predecessor_pairing_id: r.get(4)?,
        successor_pairing_id: r.get(5)?,
        state: RouteCredentialState::parse(&state)?,
        updated_at: r.get(7)?,
    })
}

const PAIRING_COLS: &str = "pairing_id, kind, token_hash, scope, label, parent_id, \
                            created_at, expires_at, redeemed_at, approved_at, revoked_at, \
                            device_kind, device_policy, bound_peer, allow_topics";
const ROUTE_CREDENTIAL_ROTATION_COLS: &str = "operation_id, owner, worktree, generation, \
    predecessor_pairing_id, successor_pairing_id, state, updated_at";

impl ControlStore for Db {
    fn worktree_repo_roots(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn().prepare(
            "SELECT worktree, repo_path FROM worktrees \
             WHERE repo_path IS NOT NULL AND repo_path != ''",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn put_daemon(&self, row: &DaemonRow) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO daemons \
             (daemon_id, pid, scope, endpoint, tcp_addr, control_origin, hostname, version, started_at, heartbeat_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                row.daemon_id,
                row.pid,
                row.scope,
                row.endpoint,
                row.tcp_addr,
                row.control_origin,
                row.hostname,
                row.version,
                row.started_at,
                row.heartbeat_at
            ],
        )?;
        Ok(())
    }

    fn daemons(&self) -> Result<Vec<DaemonRow>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {DAEMON_COLS} FROM daemons ORDER BY started_at"
        ))?;
        let rows = stmt.query_map([], daemon_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn daemons_in_scope(&self, scope: &str) -> Result<Vec<DaemonRow>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {DAEMON_COLS} FROM daemons WHERE scope = ?1 ORDER BY started_at"
        ))?;
        let rows = stmt.query_map(params![scope], daemon_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn daemons_in_scope_newest(&self, scope: &str, limit: usize) -> Result<Vec<DaemonRow>> {
        let mut stmt = self.conn().prepare(&newest_in_scope_sql())?;
        let rows = stmt.query_map(
            params![scope, i64::try_from(limit).unwrap_or(i64::MAX)],
            daemon_row,
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn expired_daemons_in_scope(
        &self,
        scope: &str,
        heartbeat_before: i64,
        limit: usize,
    ) -> Result<Vec<DaemonRow>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {DAEMON_COLS} FROM daemons INDEXED BY idx_daemons_scope_heartbeat \
             WHERE scope = ?1 AND heartbeat_at < ?2 \
             ORDER BY heartbeat_at ASC, rowid ASC LIMIT ?3"
        ))?;
        let rows = stmt.query_map(
            params![
                scope,
                heartbeat_before,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            daemon_row,
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn del_daemon(&self, daemon_id: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM daemons WHERE daemon_id = ?1",
            params![daemon_id],
        )?;
        Ok(())
    }

    fn touch_daemon_heartbeat(&self, daemon_id: &str, now_ms: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE daemons SET heartbeat_at = ?2 WHERE daemon_id = ?1",
            params![daemon_id, now_ms],
        )?;
        Ok(())
    }

    fn live_daemons(&self, scope: &str, now_ms: i64, ttl_ms: i64) -> Result<Vec<DaemonRow>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {DAEMON_COLS} FROM daemons \
             WHERE scope = ?1 AND heartbeat_at >= ?2 ORDER BY started_at"
        ))?;
        let rows = stmt.query_map(params![scope, now_ms.saturating_sub(ttl_ms)], daemon_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn freshest_live_daemon(
        &self,
        scope: &str,
        now_ms: i64,
        ttl_ms: i64,
    ) -> Result<Option<DaemonRow>> {
        Ok(self
            .conn()
            .query_row(
                &format!(
                    "SELECT {DAEMON_COLS} FROM daemons \
                     WHERE scope = ?1 AND heartbeat_at >= ?2 \
                     ORDER BY heartbeat_at DESC, started_at DESC, daemon_id DESC LIMIT 1"
                ),
                params![scope, now_ms.saturating_sub(ttl_ms)],
                daemon_row,
            )
            .optional()?)
    }

    fn put_lease(
        &self,
        session_id: &str,
        daemon_id: &str,
        client_id: Option<&str>,
        kind: &str,
        expires_at: Option<i64>,
        now_ms: i64,
    ) -> Result<i64> {
        self.conn().execute(
            "INSERT INTO session_leases \
             (session_id, daemon_id, client_id, kind, created_at, expires_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![session_id, daemon_id, client_id, kind, now_ms, expires_at],
        )?;
        Ok(self.conn().last_insert_rowid())
    }

    fn leases(&self, daemon_id: &str) -> Result<Vec<LeaseRow>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {LEASE_COLS} FROM session_leases WHERE daemon_id = ?1 ORDER BY lease_id"
        ))?;
        let rows = stmt.query_map(params![daemon_id], lease_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn refresh_lease(&self, lease_id: i64, expires_at: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE session_leases SET expires_at = ?2 WHERE lease_id = ?1",
            params![lease_id, expires_at],
        )?;
        Ok(())
    }

    fn release_lease(&self, lease_id: i64) -> Result<()> {
        self.conn().execute(
            "DELETE FROM session_leases WHERE lease_id = ?1",
            params![lease_id],
        )?;
        Ok(())
    }

    fn release_session_leases(&self, session_id: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM session_leases WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(())
    }

    fn reap_expired_leases(&self, daemon_id: &str, now_ms: i64) -> Result<Vec<LeaseRow>> {
        // DELETE ... RETURNING makes the reap atomic: no window where a racing
        // refresh resurrects a lease this call already decided to reap.
        let mut stmt = self.conn().prepare(&format!(
            "DELETE FROM session_leases \
             WHERE daemon_id = ?1 AND kind = 'relay' \
               AND expires_at IS NOT NULL AND expires_at <= ?2 \
             RETURNING {LEASE_COLS}"
        ))?;
        let rows = stmt.query_map(params![daemon_id, now_ms], lease_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn clear_daemon_leases(&self, daemon_id: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM session_leases WHERE daemon_id = ?1",
            params![daemon_id],
        )?;
        Ok(())
    }

    fn put_pairing(&self, row: &PairingRow) -> Result<()> {
        // A child token must not be persisted after its pairing code was
        // revoked: a concurrent redeem can finish between the code's atomic
        // consume and this insert, after the revocation cascade has already
        // run. The guard is part of the insert so the two statements cannot
        // interleave across processes.
        let changed = self.conn().execute(
            "INSERT OR REPLACE INTO pairings \
             (pairing_id, kind, token_hash, scope, label, parent_id, \
              created_at, expires_at, redeemed_at, approved_at, revoked_at, \
              device_kind, device_policy, bound_peer, allow_topics) \
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15 \
             WHERE NOT EXISTS (SELECT 1 FROM pairings parent \
               WHERE parent.pairing_id = ?6 AND parent.kind = 'code' \
                 AND parent.revoked_at IS NOT NULL)",
            params![
                row.pairing_id,
                row.kind,
                row.token_hash,
                row.scope,
                row.label,
                row.parent_id,
                row.created_at,
                row.expires_at,
                row.redeemed_at,
                row.approved_at,
                row.revoked_at,
                row.device_kind,
                row.device_policy,
                row.bound_peer,
                serde_json::to_string(&row.allow_topics).unwrap_or_else(|_| "[]".into())
            ],
        )?;
        anyhow::ensure!(
            changed > 0,
            "cannot persist a pairing whose code parent is revoked"
        );
        Ok(())
    }

    fn pairings(&self) -> Result<Vec<PairingRow>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {PAIRING_COLS} FROM pairings ORDER BY created_at"
        ))?;
        let rows = stmt.query_map([], pairing_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn pairing_by_id(&self, pairing_id: &str) -> Result<Option<PairingRow>> {
        let row = self
            .conn()
            .query_row(
                &format!("SELECT {PAIRING_COLS} FROM pairings WHERE pairing_id = ?1"),
                params![pairing_id],
                pairing_row,
            )
            .optional()?;
        Ok(row)
    }

    fn pending_pairing(&self, pairing_id: &str, now_ms: i64) -> Result<Option<PairingRow>> {
        Ok(self
            .conn()
            .query_row(
                &format!(
                    "SELECT {PAIRING_COLS} FROM pairings \
                     WHERE pairing_id = ?1 AND kind = 'token' AND approved_at IS NULL \
                       AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?2) \
                       AND NOT EXISTS (SELECT 1 FROM pairings parent \
                         WHERE parent.pairing_id = pairings.parent_id \
                           AND parent.kind = 'code' AND parent.revoked_at IS NOT NULL)"
                ),
                params![pairing_id, now_ms],
                pairing_row,
            )
            .optional()?)
    }

    fn pairing_code(&self, pairing_id: &str) -> Result<Option<PairingRow>> {
        Ok(self
            .conn()
            .query_row(
                &format!(
                    "SELECT {PAIRING_COLS} FROM pairings WHERE pairing_id = ?1 AND kind = 'code'"
                ),
                params![pairing_id],
                pairing_row,
            )
            .optional()?)
    }

    fn pairing_for_auth(&self, pairing_id: &str, now_ms: i64) -> Result<Option<PairingRow>> {
        let row = self
            .conn()
            .query_row(
                &format!(
                    "SELECT {PAIRING_COLS} FROM pairings \
                     WHERE pairing_id = ?1 AND kind = 'token' AND revoked_at IS NULL \
                       AND approved_at IS NOT NULL \
                       AND (expires_at IS NULL OR expires_at > ?2) \
                       AND NOT EXISTS (SELECT 1 FROM pairings parent \
                         WHERE parent.pairing_id = pairings.parent_id \
                           AND parent.kind = 'code' AND parent.revoked_at IS NOT NULL)"
                ),
                params![pairing_id, now_ms],
                pairing_row,
            )
            .optional()?;
        Ok(row)
    }

    fn redeem_pairing_code(&self, pairing_id: &str, now_ms: i64) -> Result<Option<PairingRow>> {
        // Single UPDATE ... RETURNING: the redeemed_at guard in the WHERE makes
        // the consume atomic — a racing second redeem matches zero rows.
        let row = self
            .conn()
            .query_row(
                &format!(
                    "UPDATE pairings SET redeemed_at = ?2 \
                     WHERE pairing_id = ?1 AND kind = 'code' \
                       AND redeemed_at IS NULL AND revoked_at IS NULL \
                       AND (expires_at IS NULL OR expires_at > ?2) \
                     RETURNING {PAIRING_COLS}"
                ),
                params![pairing_id, now_ms],
                pairing_row,
            )
            .optional()?;
        Ok(row)
    }

    fn replace_parked_phone_token(
        &self,
        code_id: &str,
        peer: &str,
        token_hash: &str,
        expires_at: Option<i64>,
        now_ms: i64,
    ) -> Result<Option<PairingRow>> {
        // Every guard sits in the single UPDATE: a racing approval or revoke
        // either lands first (zero rows here) or acts on the replaced row.
        let row = self
            .conn()
            .query_row(
                &format!(
                    "UPDATE pairings SET token_hash = ?3, expires_at = ?4 \
                     WHERE parent_id = ?1 AND kind = 'token' AND device_kind = 'phone' \
                       AND bound_peer = ?2 AND approved_at IS NULL AND revoked_at IS NULL \
                       AND EXISTS (SELECT 1 FROM pairings parent \
                         WHERE parent.pairing_id = ?1 AND parent.kind = 'code' \
                           AND parent.revoked_at IS NULL \
                           AND (parent.expires_at IS NULL OR parent.expires_at > ?5)) \
                     RETURNING {PAIRING_COLS}"
                ),
                params![code_id, peer, token_hash, expires_at, now_ms],
                pairing_row,
            )
            .optional()?;
        Ok(row)
    }

    fn approve_pairing(&self, pairing_id: &str, now_ms: i64) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE pairings SET approved_at = ?2 \
             WHERE pairing_id = ?1 AND kind = 'token' \
               AND approved_at IS NULL AND revoked_at IS NULL \
               AND (expires_at IS NULL OR expires_at > ?2) \
               AND NOT EXISTS (SELECT 1 FROM pairings parent \
                 WHERE parent.pairing_id = pairings.parent_id \
                   AND parent.kind = 'code' AND parent.revoked_at IS NOT NULL)",
            params![pairing_id, now_ms],
        )?;
        Ok(changed > 0)
    }

    fn revoke_pairing(&self, pairing_id: &str, now_ms: i64) -> Result<bool> {
        // Revoking a `code` pairing also revokes the tokens redeemed from it.
        let changed = self.conn().execute(
            "UPDATE pairings SET revoked_at = ?2 \
             WHERE revoked_at IS NULL AND (pairing_id = ?1 OR \
               (parent_id = ?1 AND EXISTS (SELECT 1 FROM pairings parent \
                 WHERE parent.pairing_id = ?1 AND parent.kind = 'code'))) ",
            params![pairing_id, now_ms],
        )?;
        Ok(changed > 0)
    }

    fn slide_pairing_expiry(&self, pairing_id: &str, expires_at: i64) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE pairings SET expires_at = ?2 WHERE pairing_id = ?1 AND revoked_at IS NULL",
            params![pairing_id, expires_at],
        )?;
        Ok(changed > 0)
    }

    fn put_route_credential_rotation(&self, row: &RouteCredentialRotation) -> Result<()> {
        let changed = self.conn().execute(
            "INSERT INTO route_credential_rotations \
             (operation_id, owner, worktree, generation, predecessor_pairing_id, \
              successor_pairing_id, state, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(operation_id) DO UPDATE SET \
              predecessor_pairing_id = excluded.predecessor_pairing_id, \
              successor_pairing_id = excluded.successor_pairing_id, \
              state = excluded.state, updated_at = excluded.updated_at \
             WHERE owner = excluded.owner AND worktree = excluded.worktree \
               AND generation = excluded.generation \
               AND predecessor_pairing_id IS excluded.predecessor_pairing_id \
               AND successor_pairing_id IS excluded.successor_pairing_id \
               AND (state = excluded.state \
                 OR (state = 'pending' AND excluded.state = 'verified') \
                 OR (state IN ('verified', 'active') AND excluded.state = 'retiring') \
                 OR (state IN ('verified', 'retiring') AND excluded.state = 'active'))",
            params![
                row.operation_id,
                row.owner,
                row.worktree,
                row.generation,
                row.predecessor_pairing_id,
                row.successor_pairing_id,
                row.state.as_str(),
                row.updated_at,
            ],
        )?;
        anyhow::ensure!(
            changed == 1,
            "route credential rotation identity or phase changed before update"
        );
        Ok(())
    }

    fn route_credential_rotations(&self) -> Result<Vec<RouteCredentialRotation>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {ROUTE_CREDENTIAL_ROTATION_COLS} FROM route_credential_rotations \
             ORDER BY updated_at, operation_id"
        ))?;
        let rows = stmt.query_map([], route_credential_rotation_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn delete_route_credential_rotation(&self, operation_id: &str) -> Result<()> {
        self.conn().execute(
            "DELETE FROM route_credential_rotations WHERE operation_id = ?1",
            params![operation_id],
        )?;
        Ok(())
    }

    fn bind_pairing_peer(&self, pairing_id: &str, peer: &str) -> Result<bool> {
        // The NULL guard sits in the single UPDATE, so two racing binds cannot
        // both win and a bound peer is never overwritten.
        let changed = self.conn().execute(
            "UPDATE pairings SET bound_peer = ?2 \
             WHERE pairing_id = ?1 AND kind = 'token' AND revoked_at IS NULL \
               AND bound_peer IS NULL",
            params![pairing_id, peer],
        )?;
        Ok(changed > 0)
    }

    fn has_live_bound_peer(&self, peer: &str, now_ms: i64) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM pairings \
               WHERE bound_peer = ?1 AND kind = 'token' AND revoked_at IS NULL \
                 AND approved_at IS NOT NULL \
                 AND (expires_at IS NULL OR expires_at > ?2) \
                 AND NOT EXISTS (SELECT 1 FROM pairings parent \
                   WHERE parent.pairing_id = pairings.parent_id \
                     AND parent.kind = 'code' AND parent.revoked_at IS NOT NULL))",
            params![peer, now_ms],
            |row| row.get::<_, bool>(0),
        )?)
    }
}

/// Reply bodies one principal may keep for replay, in total.
const IDEMPOTENCY_PRINCIPAL_BODY_BUDGET_BYTES: i64 = 1024 * 1024;

/// Free enough of `principal`'s stored reply bytes for `incoming` more, by
/// dropping the OLDEST completed bodies first. The row itself stays (status,
/// code, `body_truncated`): a duplicate of an old request still finds its key
/// and answers `already_applied`; deleting the row would make that duplicate
/// run the mutation again. In-flight and unknown rows hold no body and are
/// never touched.
fn make_room_for_reply_body(
    tx: &rusqlite::Transaction<'_>,
    principal: &str,
    incoming: i64,
) -> Result<()> {
    let mut current: i64 = tx.query_row(
        "SELECT COALESCE(SUM(length(body)), 0) FROM control_idempotency \
         WHERE principal = ?1 AND state = 'done'",
        params![principal],
        |row| row.get(0),
    )?;
    if current.saturating_add(incoming) <= IDEMPOTENCY_PRINCIPAL_BODY_BUDGET_BYTES {
        return Ok(());
    }
    let oldest: Vec<(String, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT key, length(body) FROM control_idempotency \
             WHERE principal = ?1 AND state = 'done' AND body IS NOT NULL \
             ORDER BY completed_ms, key",
        )?;
        let rows = stmt.query_map(params![principal], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for (key, len) in oldest {
        if current.saturating_add(incoming) <= IDEMPOTENCY_PRINCIPAL_BODY_BUDGET_BYTES {
            break;
        }
        tx.execute(
            "UPDATE control_idempotency SET body = NULL, body_truncated = 1 \
             WHERE principal = ?1 AND key = ?2 AND state = 'done'",
            params![principal, key],
        )?;
        current -= len;
    }
    Ok(())
}

impl IdempotencyStore for Db {
    fn idempotency_record(&self, identity: &IdempotencyKey) -> Result<Option<IdempotencyRecord>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT principal, key, capability, fingerprint, state, status, code, body, \
                        body_truncated, epoch, created_ms, completed_ms \
                 FROM control_idempotency WHERE principal = ?1 AND key = ?2",
                params![identity.principal, identity.key],
                idempotency_row,
            )
            .optional()?)
    }

    fn insert_idempotency_if_absent(&self, row: &IdempotencyRecord) -> Result<bool> {
        let changed = self.conn().execute(
            "INSERT OR IGNORE INTO control_idempotency \
             (principal, key, capability, fingerprint, state, epoch, created_ms) \
             VALUES (?1, ?2, ?3, ?4, 'in_flight', ?5, ?6)",
            params![
                row.identity.principal,
                row.identity.key,
                row.capability,
                row.fingerprint.0.as_slice(),
                row.epoch,
                row.created_ms
            ],
        )?;
        Ok(changed == 1)
    }

    fn complete_idempotency(&self, row: &IdempotencyRecord, completed_ms: i64) -> Result<bool> {
        let IdempotencyState::Done(response) = &row.state else {
            return Ok(false);
        };
        let capped = StoredResponse::for_capability(
            &row.capability,
            response.status,
            response.code.clone(),
            response.body.clone(),
        );
        let response = StoredResponse {
            truncated: response.truncated || capped.truncated,
            ..capped
        };
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        // `capped` bounds one body at 64 KiB, far below the budget, so making
        // room always succeeds.
        if let Some(body) = &response.body {
            make_room_for_reply_body(&tx, &row.identity.principal, body.len() as i64)?;
        }
        let changed = tx.execute(
            "UPDATE control_idempotency SET state = 'done', status = ?3, code = ?4, \
                    body = ?5, body_truncated = ?6, completed_ms = ?7 \
             WHERE principal = ?1 AND key = ?2 AND state = 'in_flight' \
               AND fingerprint = ?8 AND epoch = ?9",
            params![
                row.identity.principal,
                row.identity.key,
                i64::from(response.status),
                response.code,
                response.body,
                response.truncated,
                completed_ms,
                row.fingerprint.0.as_slice(),
                row.epoch
            ],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    fn release_idempotency(&self, row: &IdempotencyRecord) -> Result<bool> {
        let changed = self.conn().execute(
            "DELETE FROM control_idempotency \
             WHERE principal = ?1 AND key = ?2 AND state = 'in_flight' \
               AND fingerprint = ?3 AND epoch = ?4",
            params![
                row.identity.principal,
                row.identity.key,
                row.fingerprint.0.as_slice(),
                row.epoch
            ],
        )?;
        Ok(changed == 1)
    }

    fn mark_idempotency_unknown(&self, identity: &IdempotencyKey) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE control_idempotency SET state = 'unknown' \
             WHERE principal = ?1 AND key = ?2 AND state = 'in_flight'",
            params![identity.principal, identity.key],
        )?;
        Ok(changed == 1)
    }

    fn evict_idempotency(&self, now_ms: i64) -> Result<Vec<IdempotencyKey>> {
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let expiry = now_ms.saturating_sub(IDEMPOTENCY_TTL_MS);
        let expired = {
            let mut stmt = tx.prepare(
                "SELECT principal, key FROM control_idempotency \
                 WHERE (state = 'done' AND completed_ms < ?1) \
                    OR (state = 'unknown' AND created_ms < ?1) \
                 ORDER BY created_ms, key",
            )?;
            let rows = stmt.query_map(params![expiry], |row| {
                Ok(IdempotencyKey {
                    principal: row.get(0)?,
                    key: row.get(1)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.execute(
            "DELETE FROM control_idempotency \
             WHERE (state = 'done' AND completed_ms < ?1) \
                OR (state = 'unknown' AND created_ms < ?1)",
            params![expiry],
        )?;

        let principals = {
            let mut stmt = tx.prepare("SELECT DISTINCT principal FROM control_idempotency")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut removed = expired;
        for principal in principals {
            let count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM control_idempotency WHERE principal = ?1",
                params![principal],
                |row| row.get(0),
            )?;
            let excess = count.saturating_sub(IDEMPOTENCY_ROWS_PER_PRINCIPAL as i64);
            if excess <= 0 {
                continue;
            }
            let oldest = {
                let mut stmt = tx.prepare(
                    "SELECT principal, key FROM control_idempotency \
                     WHERE principal = ?1 AND state = 'done' \
                     ORDER BY completed_ms, key LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![principal, excess], |row| {
                    Ok(IdempotencyKey {
                        principal: row.get(0)?,
                        key: row.get(1)?,
                    })
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for identity in oldest {
                tx.execute(
                    "DELETE FROM control_idempotency WHERE principal = ?1 AND key = ?2 AND state = 'done'",
                    params![identity.principal, identity.key],
                )?;
                removed.push(identity);
            }
        }
        tx.commit()?;
        Ok(removed)
    }

    fn evict_idempotency_if_due(&self, now_ms: i64) -> Result<Vec<IdempotencyKey>> {
        const EVICTION_INTERVAL_MS: i64 = 60_000;
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE control_idempotency_maintenance SET last_evicted_ms = ?1 \
             WHERE singleton = 1 AND last_evicted_ms <= ?2",
            params![now_ms, now_ms.saturating_sub(EVICTION_INTERVAL_MS)],
        )?;
        if changed == 1 {
            self.evict_idempotency(now_ms)
        } else {
            Ok(Vec::new())
        }
    }

    fn delete_idempotency_principal(&self, principal: &str) -> Result<usize> {
        Ok(self.conn().execute(
            "DELETE FROM control_idempotency WHERE principal = ?1",
            params![principal],
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::WorkspaceStore;

    #[test]
    fn worktree_repo_roots_lists_registered_roots() {
        let db = Db::open_memory().unwrap();
        db.put_worktree("tab", "/r", "/r/wt", "main", None, None)
            .unwrap();
        db.conn()
            .execute(
                "UPDATE worktrees SET repo_path = NULL WHERE worktree = '/r/wt'",
                [],
            )
            .unwrap();
        db.put_worktree("tab", "/r", "/r/wt-2", "main", None, None)
            .unwrap();

        assert_eq!(
            db.worktree_repo_roots().unwrap(),
            [("/r/wt-2".into(), "/r".into())]
        );
    }

    fn idem_record(key: &str, state: IdempotencyState) -> IdempotencyRecord {
        IdempotencyRecord {
            identity: IdempotencyKey {
                principal: "t:pairing-1".into(),
                key: key.into(),
            },
            capability: "worktrees.create".into(),
            fingerprint: Fingerprint([7; 32]),
            state,
            epoch: "epoch-1".into(),
            created_ms: 100,
            completed_ms: None,
        }
    }

    #[test]
    fn the_control_idempotency_migration_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        migrate_control_idempotency(&conn).unwrap();
        migrate_control_idempotency(&conn).unwrap();
        verify_control_idempotency_schema(&conn).unwrap();

        const { assert!(crate::db::SCHEMA_VERSION >= 120) };
        let db = Db::open_memory().unwrap();
        let version: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        verify_control_idempotency_schema(db.conn()).unwrap();
    }

    #[test]
    fn idempotency_store_claim_complete_unknown_and_evict_round_trip() {
        let db = Db::open_memory().unwrap();
        let row = idem_record("key-1", IdempotencyState::InFlight);
        assert!(db.insert_idempotency_if_absent(&row).unwrap());
        assert!(!db.insert_idempotency_if_absent(&row).unwrap());
        assert_eq!(
            db.idempotency_record(&row.identity).unwrap(),
            Some(row.clone())
        );

        let mut done = row.clone();
        done.state = IdempotencyState::Done(StoredResponse::capped(
            201,
            Some("created".into()),
            Some(b"{}".to_vec()),
        ));
        assert!(db.complete_idempotency(&done, 200).unwrap());
        assert!(!db.complete_idempotency(&done, 201).unwrap());
        assert_eq!(
            db.idempotency_record(&row.identity).unwrap(),
            Some(IdempotencyRecord {
                state: done.state.clone(),
                completed_ms: Some(200),
                ..row.clone()
            })
        );
        assert_eq!(
            db.evict_idempotency(200 + IDEMPOTENCY_TTL_MS + 1).unwrap(),
            vec![row.identity.clone()]
        );
        assert_eq!(db.idempotency_record(&row.identity).unwrap(), None);

        let pending = idem_record("key-2", IdempotencyState::InFlight);
        db.insert_idempotency_if_absent(&pending).unwrap();
        assert!(db.mark_idempotency_unknown(&pending.identity).unwrap());
        assert!(!db.mark_idempotency_unknown(&pending.identity).unwrap());
        let stored = db.idempotency_record(&pending.identity).unwrap().unwrap();
        assert_eq!(stored.state, IdempotencyState::Unknown);
        assert!(
            db.evict_idempotency(100 + IDEMPOTENCY_TTL_MS)
                .unwrap()
                .is_empty(),
            "an unknown row lives for the whole TTL"
        );
        assert_eq!(
            db.evict_idempotency(100 + IDEMPOTENCY_TTL_MS + 1).unwrap(),
            vec![pending.identity.clone()],
            "and is then evicted like any other expired row"
        );
        db.insert_idempotency_if_absent(&pending).unwrap();
        db.mark_idempotency_unknown(&pending.identity).unwrap();
        assert_eq!(db.delete_idempotency_principal("t:pairing-1").unwrap(), 1);
        assert!(db.idempotency_record(&pending.identity).unwrap().is_none());
    }

    #[test]
    fn idempotency_body_storage_has_a_per_principal_byte_budget() {
        let db = Db::open_memory().unwrap();
        for n in 0..17 {
            let key = format!("key-{n}");
            let row = idem_record(&key, IdempotencyState::InFlight);
            assert!(db.insert_idempotency_if_absent(&row).unwrap());
            let mut done = row.clone();
            done.state = IdempotencyState::Done(StoredResponse::capped(
                200,
                None,
                Some(vec![n as u8; 64 * 1024]),
            ));
            assert!(db.complete_idempotency(&done, 1_000 + n).unwrap());
        }
        let stored = |key: &str| {
            let row = db
                .idempotency_record(&IdempotencyKey {
                    principal: "t:pairing-1".into(),
                    key: key.into(),
                })
                .unwrap()
                .expect("a completed row is never deleted to make room for a body");
            let IdempotencyState::Done(response) = row.state else {
                panic!("completed response must remain done")
            };
            response
        };
        // The newest reply keeps its body; the OLDEST completed body made room.
        let newest = stored("key-16");
        assert!(newest.body.is_some() && !newest.truncated);
        let oldest = stored("key-0");
        assert!(
            oldest.body.is_none() && oldest.truncated,
            "oldest body dropped"
        );
        assert_eq!(
            oldest.status, 200,
            "status survives: a replay is `already_applied`"
        );
        assert!(stored("key-1").body.is_some(), "only as many as needed");
    }

    #[test]
    fn idempotency_store_never_persists_uncacheable_reply_bodies() {
        let db = Db::open_memory().unwrap();
        let mut row = idem_record("key-secret", IdempotencyState::InFlight);
        row.capability = "pairings.issue".into();
        assert!(db.insert_idempotency_if_absent(&row).unwrap());
        let mut done = row.clone();
        done.state = IdempotencyState::Done(StoredResponse::capped(
            200,
            Some("tgp1_secret".into()),
            Some(br#"{"code":"tgp1_secret"}"#.to_vec()),
        ));
        assert!(db.complete_idempotency(&done, 200).unwrap());
        let stored = db.idempotency_record(&row.identity).unwrap().unwrap();
        let IdempotencyState::Done(response) = stored.state else {
            panic!("completed response must remain done")
        };
        assert!(
            response.body.is_none(),
            "secret-bearing capability replies must not be stored"
        );
        assert!(
            response.code.is_none(),
            "secret-bearing reply metadata must not be stored"
        );
        assert!(response.truncated);
    }

    #[test]
    fn idempotency_eviction_is_throttled_between_begins() {
        let db = Db::open_memory().unwrap();
        let row = idem_record(
            "old-key",
            IdempotencyState::Done(StoredResponse::capped(200, None, None)),
        );
        let mut completed = row.clone();
        completed.completed_ms = Some(1);
        assert!(
            db.insert_idempotency_if_absent(&IdempotencyRecord {
                state: IdempotencyState::InFlight,
                completed_ms: None,
                ..row.clone()
            })
            .unwrap()
        );
        assert!(db.complete_idempotency(&completed, 1).unwrap());
        assert_eq!(
            db.evict_idempotency_if_due(IDEMPOTENCY_TTL_MS + 10)
                .unwrap(),
            vec![row.identity.clone()]
        );

        let mut later = row.clone();
        later.identity.key = "expires-soon-but-not-yet-scanned".into();
        later.state = IdempotencyState::InFlight;
        later.created_ms = 2;
        assert!(db.insert_idempotency_if_absent(&later).unwrap());
        let mut later_done = later.clone();
        later_done.state = IdempotencyState::Done(StoredResponse::capped(200, None, None));
        assert!(db.complete_idempotency(&later_done, 2).unwrap());
        assert!(
            db.evict_idempotency_if_due(IDEMPOTENCY_TTL_MS + 30_000)
                .unwrap()
                .is_empty()
        );
        assert!(db.idempotency_record(&later.identity).unwrap().is_some());
    }

    fn daemon(id: &str, scope: &str, hb: i64) -> DaemonRow {
        DaemonRow {
            daemon_id: id.into(),
            pid: 4242,
            scope: scope.into(),
            endpoint: format!("/run/{id}.sock"),
            tcp_addr: None,
            control_origin: None,
            hostname: "testhost".into(),
            version: "0.0-test".into(),
            started_at: 1_000,
            heartbeat_at: hb,
        }
    }

    fn pairing(id: &str, kind: &str, hash: &str, expires_at: Option<i64>) -> PairingRow {
        PairingRow {
            pairing_id: id.into(),
            kind: kind.into(),
            token_hash: hash.into(),
            scope: "read,git".into(),
            allow_topics: Vec::new(),
            label: "phone".into(),
            parent_id: None,
            created_at: 1_000,
            expires_at,
            redeemed_at: None,
            approved_at: Some(1_000),
            revoked_at: None,
            device_kind: None,
            device_policy: None,
            bound_peer: None,
        }
    }

    fn pairing_by_id(db: &Db, id: &str) -> PairingRow {
        db.pairings()
            .unwrap()
            .into_iter()
            .find(|pairing| pairing.pairing_id == id)
            .unwrap()
    }

    #[test]
    fn v136_adds_device_columns_to_existing_pairings_and_reopens() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("thegn.db");
        drop(Db::open_at(&path).unwrap());
        {
            // Rewind to the true v135 shape and seed an ordinary live token.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "ALTER TABLE pairings RENAME TO pairings_with_device_columns;
                 CREATE TABLE pairings (
                    pairing_id TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    token_hash TEXT NOT NULL,
                    scope TEXT NOT NULL,
                    label TEXT NOT NULL DEFAULT '',
                    parent_id TEXT,
                    created_at INTEGER NOT NULL,
                    expires_at INTEGER,
                    redeemed_at INTEGER,
                    approved_at INTEGER,
                    revoked_at INTEGER
                 );
                 INSERT INTO pairings
                    (pairing_id, kind, token_hash, scope, label, parent_id,
                     created_at, expires_at, redeemed_at, approved_at, revoked_at)
                 SELECT pairing_id, kind, token_hash, scope, label, parent_id,
                        created_at, expires_at, redeemed_at, approved_at, revoked_at
                 FROM pairings_with_device_columns;
                 DROP TABLE pairings_with_device_columns;
                 INSERT INTO pairings
                    (pairing_id, kind, token_hash, scope, label, parent_id,
                     created_at, expires_at, redeemed_at, approved_at, revoked_at)
                 VALUES ('old', 'token', 'hash-old', 'read', 'legacy', NULL,
                         1000, NULL, NULL, 1000, NULL);",
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 135).unwrap();
        }

        let db = Db::open_at(&path).unwrap();
        let version: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
        let old = pairing_by_id(&db, "old");
        assert_eq!(old.token_hash, "hash-old");
        assert_eq!(old.device_kind, None);
        assert_eq!(old.device_policy, None);
        assert_eq!(old.bound_peer, None);
        assert_eq!(db.pairing_for_auth("old", 2_000).unwrap(), Some(old));
        drop(db);

        let reopened = Db::open_at(&path).unwrap();
        assert_eq!(
            reopened.pairing_for_auth("old", 2_000).unwrap(),
            Some(pairing_by_id(&reopened, "old"))
        );
        super::verify_v136_schema(reopened.conn()).unwrap();
    }

    #[test]
    fn migrate_v136_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        super::migrate_v40(&conn).unwrap();
        assert!(super::verify_v136_schema(&conn).is_err());
        super::migrate_v136(&conn).unwrap();
        super::migrate_v136(&conn).unwrap();
        super::verify_v136_schema(&conn).unwrap();
    }

    #[test]
    fn pairing_device_fields_round_trip_through_auth_lookup() {
        let db = Db::open_memory().unwrap();
        let mut device = pairing("dev", "token", "hash-d", Some(9_000));
        device.device_kind = Some("phone".into());
        device.device_policy = Some(r#"{"scopes":["read"]}"#.into());
        device.bound_peer = Some("peer-a".into());
        db.put_pairing(&device).unwrap();
        assert_eq!(pairing_by_id(&db, "dev"), device);
        assert_eq!(db.pairing_for_auth("dev", 2_000).unwrap(), Some(device));

        let mut code = pairing("code-d", "code", "hash-c", Some(9_000));
        code.device_kind = Some("phone".into());
        code.device_policy = Some(r#"{"scopes":["read"]}"#.into());
        db.put_pairing(&code).unwrap();
        let redeemed = db.redeem_pairing_code("code-d", 2_000).unwrap().unwrap();
        assert_eq!(redeemed.device_kind.as_deref(), Some("phone"));
        assert_eq!(
            redeemed.device_policy.as_deref(),
            Some(r#"{"scopes":["read"]}"#)
        );
        assert_eq!(redeemed.bound_peer, None);
    }

    #[test]
    fn pairing_rejects_unsupported_device_kind() {
        let db = Db::open_memory().unwrap();
        let mut device = pairing("dev", "token", "hash-d", Some(9_000));
        device.device_kind = Some("laptop".into());
        assert!(db.put_pairing(&device).is_err());
    }

    #[test]
    fn bind_pairing_peer_sets_once_and_never_overwrites() {
        let db = Db::open_memory().unwrap();
        db.put_pairing(&pairing("tok", "token", "h", None)).unwrap();
        assert!(db.bind_pairing_peer("tok", "peer-a").unwrap());
        assert!(!db.bind_pairing_peer("tok", "peer-b").unwrap());
        assert!(!db.bind_pairing_peer("tok", "peer-a").unwrap());
        assert_eq!(
            pairing_by_id(&db, "tok").bound_peer.as_deref(),
            Some("peer-a")
        );
        assert!(!db.bind_pairing_peer("missing", "peer-a").unwrap());
    }

    #[test]
    fn has_live_bound_peer_ignores_revoked_unapproved_and_expired_rows() {
        let db = Db::open_memory().unwrap();
        let mut live = pairing("live", "token", "h1", None);
        live.bound_peer = Some("peer-live".into());
        db.put_pairing(&live).unwrap();
        let mut revoked = pairing("revoked", "token", "h2", None);
        revoked.bound_peer = Some("peer-revoked".into());
        db.put_pairing(&revoked).unwrap();
        db.revoke_pairing("revoked", 2_000).unwrap();
        let mut unapproved = pairing("unapproved", "token", "h3", None);
        unapproved.bound_peer = Some("peer-unapproved".into());
        unapproved.approved_at = None;
        db.put_pairing(&unapproved).unwrap();
        let mut expired = pairing("expired", "token", "h4", Some(5_000));
        expired.bound_peer = Some("peer-expired".into());
        db.put_pairing(&expired).unwrap();

        assert!(db.has_live_bound_peer("peer-live", 10_000).unwrap());
        assert!(!db.has_live_bound_peer("peer-other", 10_000).unwrap());
        assert!(!db.has_live_bound_peer("peer-revoked", 10_000).unwrap());
        assert!(!db.has_live_bound_peer("peer-unapproved", 10_000).unwrap());
        assert!(!db.has_live_bound_peer("peer-expired", 10_000).unwrap());
    }

    #[test]
    fn bind_pairing_peer_skips_revoked_and_code_rows() {
        let db = Db::open_memory().unwrap();
        db.put_pairing(&pairing("gone", "token", "h1", None))
            .unwrap();
        db.revoke_pairing("gone", 2_000).unwrap();
        db.put_pairing(&pairing("code", "code", "h2", None))
            .unwrap();
        assert!(!db.bind_pairing_peer("gone", "peer-a").unwrap());
        assert!(!db.bind_pairing_peer("code", "peer-a").unwrap());
        assert_eq!(pairing_by_id(&db, "gone").bound_peer, None);
        assert_eq!(pairing_by_id(&db, "code").bound_peer, None);
    }

    #[test]
    fn pairing_by_id_returns_one_row_of_any_kind_or_state() {
        let db = Db::open_memory().unwrap();
        db.put_pairing(&pairing("code-1", "code", "h1", Some(5_000)))
            .unwrap();
        db.put_pairing(&pairing("tok-1", "token", "h2", None))
            .unwrap();
        db.revoke_pairing("tok-1", 2_000).unwrap();
        let code = db.pairing_by_id("code-1").unwrap().expect("code row");
        assert_eq!(
            (code.kind.as_str(), code.token_hash.as_str()),
            ("code", "h1")
        );
        let revoked = db.pairing_by_id("tok-1").unwrap().expect("revoked row");
        assert_eq!(revoked.revoked_at, Some(2_000));
        assert!(db.pairing_by_id("missing").unwrap().is_none());
    }

    #[test]
    fn slide_pairing_expiry_moves_live_rows_and_skips_revoked() {
        let db = Db::open_memory().unwrap();
        db.put_pairing(&pairing("live", "token", "h1", Some(5_000)))
            .unwrap();
        db.put_pairing(&pairing("gone", "token", "h2", Some(5_000)))
            .unwrap();
        db.revoke_pairing("gone", 2_000).unwrap();
        assert!(db.slide_pairing_expiry("live", 9_000).unwrap());
        assert!(
            !db.slide_pairing_expiry("gone", 9_000).unwrap(),
            "revoked stays dead"
        );
        assert!(!db.slide_pairing_expiry("missing", 9_000).unwrap());
        assert!(
            db.pairing_for_auth("live", 8_000).unwrap().is_some(),
            "slid past 5_000"
        );
        let gone = db
            .pairings()
            .unwrap()
            .into_iter()
            .find(|p| p.pairing_id == "gone")
            .unwrap();
        assert_eq!(gone.expires_at, Some(5_000));
    }

    #[test]
    fn route_rotation_progress_round_trips_without_secret_fields() {
        let db = Db::open_memory().unwrap();
        migrate_v133(db.conn()).unwrap();
        let pending = RouteCredentialRotation {
            operation_id: "pairing-public-id".into(),
            owner: "owner-label".into(),
            worktree: "/worktree/a".into(),
            generation: "generation-1".into(),
            predecessor_pairing_id: Some("prior-public-id".into()),
            successor_pairing_id: Some("pairing-public-id".into()),
            state: RouteCredentialState::Pending,
            updated_at: 10,
        };
        db.put_route_credential_rotation(&pending).unwrap();
        let mut verified = pending.clone();
        verified.state = RouteCredentialState::Verified;
        verified.updated_at = 11;
        db.put_route_credential_rotation(&verified).unwrap();
        assert!(
            db.put_route_credential_rotation(&pending).is_err(),
            "a stale retry must not move a verified operation back to pending"
        );

        assert_eq!(db.route_credential_rotations().unwrap(), vec![verified]);
        let stored = db.route_credential_rotations().unwrap();
        let debug = format!("{stored:?}");
        assert!(!debug.contains("token"));
        db.delete_route_credential_rotation("pairing-public-id")
            .unwrap();
        assert!(db.route_credential_rotations().unwrap().is_empty());
    }

    #[test]
    fn route_rotation_progress_rejects_rewritten_pairing_bindings() {
        let db = Db::open_memory().unwrap();
        let pending = RouteCredentialRotation {
            operation_id: "pairing-public-id".into(),
            owner: "owner-label".into(),
            worktree: "/worktree/a".into(),
            generation: "generation-1".into(),
            predecessor_pairing_id: Some("prior-public-id".into()),
            successor_pairing_id: Some("pairing-public-id".into()),
            state: RouteCredentialState::Pending,
            updated_at: 10,
        };
        db.put_route_credential_rotation(&pending).unwrap();

        let mut rewritten_successor = pending.clone();
        rewritten_successor.successor_pairing_id = Some("other-public-id".into());
        assert!(
            db.put_route_credential_rotation(&rewritten_successor)
                .is_err()
        );
        let mut rewritten_predecessor = pending.clone();
        rewritten_predecessor.predecessor_pairing_id = None;
        assert!(
            db.put_route_credential_rotation(&rewritten_predecessor)
                .is_err()
        );
        assert_eq!(db.route_credential_rotations().unwrap(), vec![pending]);
    }

    #[test]
    fn daemon_registry_round_trip_and_heartbeat() {
        let db = Db::open_memory().unwrap();
        db.put_daemon(&daemon("d1", "/state/a", 5_000)).unwrap();
        db.put_daemon(&daemon("d2", "/state/b", 5_000)).unwrap();
        assert_eq!(db.daemons().unwrap().len(), 2);

        // Discovery is scope-keyed and heartbeat-gated.
        let live = db.live_daemons("/state/a", 10_000, 6_000).unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].daemon_id, "d1");
        // A heartbeat older than the TTL cutoff is not live.
        assert!(
            db.live_daemons("/state/a", 20_000, 6_000)
                .unwrap()
                .is_empty()
        );
        db.touch_daemon_heartbeat("d1", 19_000).unwrap();
        assert_eq!(db.live_daemons("/state/a", 20_000, 6_000).unwrap().len(), 1);

        // put_daemon replaces by id (a restarted daemon re-registers).
        db.put_daemon(&daemon("d1", "/state/a", 30_000)).unwrap();
        assert_eq!(db.daemons().unwrap().len(), 2);

        db.del_daemon("d1").unwrap();
        assert!(
            db.live_daemons("/state/a", 20_000, 60_000)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn live_daemon_queries_saturate_heartbeat_cutoff_at_i64_min() {
        let db = Db::open_memory().unwrap();
        db.put_daemon(&daemon("old-clock", "/state", i64::MIN))
            .unwrap();

        let now_ms = i64::MIN + 1;
        assert_eq!(db.live_daemons("/state", now_ms, 2).unwrap().len(), 1);
        assert_eq!(
            db.freshest_live_daemon("/state", now_ms, 2)
                .unwrap()
                .map(|row| row.daemon_id),
            Some("old-clock".into())
        );
    }

    #[test]
    fn pre_v68_daemon_registry_gains_distinct_control_origin() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("thegn.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE daemons (
                    daemon_id TEXT PRIMARY KEY, pid INTEGER NOT NULL,
                    scope TEXT NOT NULL, endpoint TEXT NOT NULL, tcp_addr TEXT,
                    hostname TEXT NOT NULL, version TEXT NOT NULL DEFAULT '',
                    started_at INTEGER NOT NULL, heartbeat_at INTEGER NOT NULL
                 );
                 INSERT INTO daemons VALUES
                    ('old', 1, '/state', '/run/thegn.sock', '127.0.0.1:8484',
                     'host', 'old', 1, 2);
                 PRAGMA user_version = 67;",
            )
            .unwrap();
        }

        let db = Db::open_at(&path).unwrap();
        let rows = db.daemons().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tcp_addr.as_deref(), Some("127.0.0.1:8484"));
        assert_eq!(rows[0].control_origin, None);
        let version: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, crate::db::SCHEMA_VERSION);
    }

    #[test]
    fn lease_round_trip_reap_and_refresh() {
        let db = Db::open_memory().unwrap();
        let attached = db
            .put_lease("s1", "d1", Some("client-a"), "attached", None, 1_000)
            .unwrap();
        let relay = db
            .put_lease("s2", "d1", None, "relay", Some(5_000), 1_000)
            .unwrap();
        let _other_daemon = db
            .put_lease("s3", "d2", None, "relay", Some(2_000), 1_000)
            .unwrap();
        assert_eq!(db.leases("d1").unwrap().len(), 2);

        // Nothing expires before its time; the attached lease (NULL expiry)
        // never reaps; other daemons' leases are untouched.
        assert!(db.reap_expired_leases("d1", 4_999).unwrap().is_empty());
        let reaped = db.reap_expired_leases("d1", 5_000).unwrap();
        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].session_id, "s2");
        assert_eq!(reaped[0].lease_id, relay);
        assert_eq!(db.leases("d1").unwrap().len(), 1);
        assert_eq!(db.leases("d2").unwrap().len(), 1);

        // A refreshed lease survives the reap that would have taken it.
        let relay2 = db
            .put_lease("s4", "d1", None, "relay", Some(6_000), 5_500)
            .unwrap();
        db.refresh_lease(relay2, 9_000).unwrap();
        assert!(db.reap_expired_leases("d1", 6_500).unwrap().is_empty());

        // Attach cancels a session's relay lease by session id.
        db.release_session_leases("s4").unwrap();
        db.release_lease(attached).unwrap();
        assert!(db.leases("d1").unwrap().is_empty());
    }

    #[test]
    fn clear_daemon_leases_boot_sweep() {
        let db = Db::open_memory().unwrap();
        db.put_lease("s1", "d1", None, "relay", Some(5_000), 1_000)
            .unwrap();
        db.put_lease("s2", "d1", Some("c"), "attached", None, 1_000)
            .unwrap();
        db.put_lease("s3", "d2", None, "relay", Some(5_000), 1_000)
            .unwrap();
        db.clear_daemon_leases("d1").unwrap();
        assert!(db.leases("d1").unwrap().is_empty());
        assert_eq!(db.leases("d2").unwrap().len(), 1);
    }

    #[test]
    fn pairing_auth_lookup_gates_kind_expiry_and_revocation() {
        let db = Db::open_memory().unwrap();
        db.put_pairing(&pairing("tok1", "token", "hash-a", None))
            .unwrap();
        db.put_pairing(&pairing("tok2", "token", "hash-b", Some(5_000)))
            .unwrap();
        db.put_pairing(&pairing("code1", "code", "hash-c", None))
            .unwrap();

        // The stored value is the caller-supplied hash — never a plaintext secret.
        let hit = db.pairing_for_auth("tok1", 1_000).unwrap().unwrap();
        assert_eq!(hit.token_hash, "hash-a");
        assert_eq!(hit.scope, "read,git");

        // Expiry boundary: valid strictly before expires_at.
        assert!(db.pairing_for_auth("tok2", 4_999).unwrap().is_some());
        assert!(db.pairing_for_auth("tok2", 5_000).unwrap().is_none());

        // A code row is never a bearer credential.
        assert!(db.pairing_for_auth("code1", 1_000).unwrap().is_none());

        // Revocation is immediate and idempotent.
        db.revoke_pairing("tok1", 2_000).unwrap();
        db.revoke_pairing("tok1", 3_000).unwrap();
        assert!(db.pairing_for_auth("tok1", 2_500).unwrap().is_none());
        let revoked = db
            .pairings()
            .unwrap()
            .into_iter()
            .find(|p| p.pairing_id == "tok1")
            .unwrap();
        assert_eq!(revoked.revoked_at, Some(2_000));
    }

    #[test]
    fn pairing_user_topic_grants_round_trip_and_default_empty() {
        let db = Db::open_memory().unwrap();
        let mut row = pairing("pairing", "code", "hash", Some(9_000));
        assert!(row.allow_topics.is_empty());
        row.allow_topics = vec!["weather".into(), "usage".into()];
        db.put_pairing(&row).unwrap();
        assert_eq!(db.pairings().unwrap()[0].allow_topics, row.allow_topics);
    }

    #[test]
    fn the_allow_topics_migration_adds_an_empty_grant_to_existing_pairing_rows_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE pairings (pairing_id TEXT PRIMARY KEY); \
             INSERT INTO pairings(pairing_id) VALUES ('legacy');",
        )
        .unwrap();
        migrate_pairing_allow_topics(&conn).unwrap();
        migrate_pairing_allow_topics(&conn).unwrap();
        verify_pairing_allow_topics_schema(&conn).unwrap();
        let grant: String = conn
            .query_row(
                "SELECT allow_topics FROM pairings WHERE pairing_id='legacy'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(grant, "[]");
    }

    #[test]
    fn revoking_a_pairing_code_revokes_every_redeemed_token_child() {
        let db = Db::open_memory().unwrap();
        let mut code = pairing("code-parent", "code", "hash-c", None);
        code.redeemed_at = Some(1_500);
        let mut child = pairing("token-child", "token", "hash-t", None);
        child.parent_id = Some(code.pairing_id.clone());
        db.put_pairing(&code).unwrap();
        db.put_pairing(&child).unwrap();

        db.revoke_pairing("code-parent", 2_000).unwrap();
        assert!(db.pairing_for_auth("token-child", 2_001).unwrap().is_none());
        assert_eq!(db.pending_pairing("token-child", 2_001).unwrap(), None);
    }

    #[test]
    fn revoked_code_blocks_late_child_tokens_and_their_authorization() {
        let db = Db::open_memory().unwrap();
        let code = pairing("code-race", "code", "hash-code", Some(9_000));
        db.put_pairing(&code).unwrap();
        assert!(
            db.redeem_pairing_code("code-race", 2_000)
                .unwrap()
                .is_some()
        );
        assert!(db.revoke_pairing("code-race", 2_100).unwrap());

        // A redeem racing a revoke can mint after the cascade already ran;
        // the write boundary refuses the late child atomically.
        let mut late = pairing("tok-late", "token", "hash-late", Some(9_000));
        late.parent_id = Some("code-race".into());
        late.approved_at = Some(2_200);
        assert!(db.put_pairing(&late).is_err());
        assert!(db.pairing_by_id("tok-late").unwrap().is_none());

        // Pre-existing rows that slipped past the cascade are still refused
        // at auth and approval time.
        {
            let conn = db.conn();
            conn.execute(
                "INSERT INTO pairings (pairing_id, kind, token_hash, scope, parent_id, \
                 created_at, approved_at) VALUES ('tok-stale', 'token', 'hash-stale', \
                 'read', 'code-race', 1_000, 1_500)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pairings (pairing_id, kind, token_hash, scope, parent_id, \
                 created_at, approved_at) VALUES ('tok-pending', 'token', 'hash-pending', \
                 'read', 'code-race', 1_000, NULL)",
                [],
            )
            .unwrap();
        }
        assert!(db.pairing_for_auth("tok-stale", 3_000).unwrap().is_none());
        assert!(db.pending_pairing("tok-pending", 3_000).unwrap().is_none());
        assert!(!db.approve_pairing("tok-pending", 3_000).unwrap());
    }

    #[test]
    fn redeem_pairing_code_is_single_use_and_atomic() {
        let db = Db::open_memory().unwrap();
        db.put_pairing(&pairing("code1", "code", "hash-c", Some(10_000)))
            .unwrap();

        let first = db.redeem_pairing_code("code1", 2_000).unwrap().unwrap();
        assert_eq!(first.token_hash, "hash-c");
        assert_eq!(first.redeemed_at, Some(2_000));
        // Second redeem of the same code fails (single-use).
        assert!(db.redeem_pairing_code("code1", 2_001).unwrap().is_none());

        // Expired and revoked codes refuse redemption.
        db.put_pairing(&pairing("code2", "code", "h", Some(1_000)))
            .unwrap();
        assert!(db.redeem_pairing_code("code2", 1_000).unwrap().is_none());
        db.put_pairing(&pairing("code3", "code", "h", None))
            .unwrap();
        db.revoke_pairing("code3", 500).unwrap();
        assert!(db.redeem_pairing_code("code3", 1_000).unwrap().is_none());

        // A token row is not redeemable (wrong kind).
        db.put_pairing(&pairing("tok1", "token", "h", None))
            .unwrap();
        assert!(db.redeem_pairing_code("tok1", 1_000).unwrap().is_none());
    }

    #[test]
    fn replace_parked_phone_token_needs_a_live_code_the_same_peer_and_no_decision() {
        let db = Db::open_memory().unwrap();
        db.put_pairing(&pairing("code-r", "code", "hash-c", Some(10_000)))
            .unwrap();
        let mut token = pairing("tok-r", "token", "hash-1", Some(5_000));
        token.parent_id = Some("code-r".into());
        token.approved_at = None;
        token.device_kind = Some("phone".into());
        token.bound_peer = Some("peer-a".into());
        db.put_pairing(&token).unwrap();
        let replace = |peer: &str, now_ms: i64| {
            db.replace_parked_phone_token("code-r", peer, "hash-2", Some(8_000), now_ms)
                .unwrap()
        };

        assert!(replace("peer-b", 2_000).is_none(), "another endpoint");
        assert!(replace("peer-a", 10_000).is_none(), "expired code");
        assert_eq!(
            pairing_by_id(&db, "tok-r"),
            token,
            "refusals change nothing"
        );

        let replaced = replace("peer-a", 2_000).expect("same endpoint, still parked");
        let mut expected = token.clone();
        expected.token_hash = "hash-2".into();
        expected.expires_at = Some(8_000);
        assert_eq!(replaced, expected);
        assert_eq!(pairing_by_id(&db, "tok-r"), expected);

        assert!(db.approve_pairing("tok-r", 3_000).unwrap());
        assert!(replace("peer-a", 3_100).is_none(), "approved token");

        // A token the operator refused stays refused.
        db.put_pairing(&token).unwrap();
        assert!(db.revoke_pairing("tok-r", 3_200).unwrap());
        assert!(replace("peer-a", 3_300).is_none(), "revoked token");

        // Revoking the code ends the retry window too.
        db.put_pairing(&token).unwrap();
        assert!(db.revoke_pairing("code-r", 3_400).unwrap());
        assert!(replace("peer-a", 3_500).is_none(), "revoked code");
    }

    #[test]
    fn parked_token_needs_approval() {
        let db = Db::open_memory().unwrap();
        let mut parked = pairing("tok-p", "token", "h", None);
        parked.approved_at = None; // [serve] require_approval parks it
        db.put_pairing(&parked).unwrap();
        assert!(db.pairing_for_auth("tok-p", 2_000).unwrap().is_none());

        assert!(db.approve_pairing("tok-p", 3_000).unwrap());
        let ok = db.pairing_for_auth("tok-p", 4_000).unwrap().unwrap();
        assert_eq!(ok.approved_at, Some(3_000));
        // Approval never resurrects a revoked row; approve is idempotent.
        assert!(!db.approve_pairing("tok-p", 9_000).unwrap());
        assert_eq!(
            db.pairing_for_auth("tok-p", 9_500)
                .unwrap()
                .unwrap()
                .approved_at,
            Some(3_000)
        );
        assert!(db.revoke_pairing("tok-p", 10_000).unwrap());
        assert!(!db.approve_pairing("tok-p", 11_000).unwrap());
        assert!(db.pairing_for_auth("tok-p", 12_000).unwrap().is_none());
    }

    /// THE-3454: approve/revoke report whether a row actually moved, so the
    /// HTTP handler can refuse instead of announcing a phantom approval.
    #[test]
    fn approve_and_revoke_report_whether_a_row_matched() {
        let db = Db::open_memory().unwrap();
        // Missing id.
        assert!(!db.approve_pairing("nope", 1_000).unwrap());
        assert!(!db.revoke_pairing("nope", 1_000).unwrap());

        // Revoke is idempotent but only the first call reports a change.
        db.put_pairing(&pairing("tok-r", "token", "h", None))
            .unwrap();
        assert!(db.revoke_pairing("tok-r", 1_000).unwrap());
        assert!(!db.revoke_pairing("tok-r", 2_000).unwrap());
    }

    /// THE-3454: only a live parked `token` row is approvable — never a
    /// `code` row, never a token already expired at approval time.
    #[test]
    fn approve_pairing_refuses_code_and_expired_rows() {
        let db = Db::open_memory().unwrap();
        let mut code = pairing("code-p", "code", "h", None);
        code.approved_at = None;
        db.put_pairing(&code).unwrap();
        assert!(!db.approve_pairing("code-p", 1_000).unwrap());

        let mut expired = pairing("tok-x", "token", "h", Some(5_000));
        expired.approved_at = None;
        db.put_pairing(&expired).unwrap();
        // Expiry boundary matches pairing_for_auth: dead at expires_at.
        assert!(!db.approve_pairing("tok-x", 5_000).unwrap());
        assert!(!db.approve_pairing("tok-x", 6_000).unwrap());

        let stamped: Vec<_> = db
            .pairings()
            .unwrap()
            .into_iter()
            .filter(|p| p.approved_at.is_some())
            .map(|p| p.pairing_id)
            .collect();
        assert!(stamped.is_empty(), "nothing approved: {stamped:?}");

        // Still approvable strictly before expiry.
        let mut live = pairing("tok-l", "token", "h", Some(5_000));
        live.approved_at = None;
        db.put_pairing(&live).unwrap();
        assert!(db.approve_pairing("tok-l", 4_999).unwrap());
    }

    #[test]
    fn daemons_in_scope_returns_only_that_scope_among_thousands() {
        let db = Db::open_memory().unwrap();
        db.conn().execute_batch("BEGIN").unwrap();
        for n in 0..5_000 {
            db.put_daemon(&daemon(&format!("o{n}"), &format!("/other/{n}"), 1))
                .unwrap();
        }
        db.put_daemon(&daemon("a1", "/mine", 1)).unwrap();
        db.put_daemon(&daemon("a2", "/mine", 2)).unwrap();
        db.conn().execute_batch("COMMIT").unwrap();

        let mut ids = db
            .daemons_in_scope("/mine")
            .unwrap()
            .into_iter()
            .map(|row| row.daemon_id)
            .collect::<Vec<_>>();
        ids.sort();
        assert_eq!(ids, vec!["a1".to_string(), "a2".to_string()]);
        assert!(db.daemons_in_scope("/absent").unwrap().is_empty());
    }

    #[test]
    fn daemons_in_scope_includes_stale_heartbeats() {
        let db = Db::open_memory().unwrap();
        db.put_daemon(&daemon("stale", "/mine", 0)).unwrap();

        let rows = db.daemons_in_scope("/mine").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].daemon_id, "stale");
        assert_eq!(rows[0].heartbeat_at, 0);
    }

    #[test]
    fn daemons_in_scope_newest_is_bounded_and_newest_first() {
        let db = Db::open_memory().unwrap();
        db.conn().execute_batch("BEGIN").unwrap();
        for n in 0..5_000 {
            db.put_daemon(&daemon(&format!("d{n:05}"), "/mine", 10_000 + n))
                .unwrap();
        }
        for n in 0..1_000 {
            db.put_daemon(&daemon(&format!("other{n:04}"), "/other", 99_999))
                .unwrap();
        }
        db.conn().execute_batch("COMMIT").unwrap();

        let ids = db
            .daemons_in_scope_newest("/mine", 3)
            .unwrap()
            .into_iter()
            .map(|row| row.daemon_id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["d04999", "d04998", "d04997"]);
        assert!(db.daemons_in_scope_newest("/mine", 0).unwrap().is_empty());
        assert!(db.daemons_in_scope_newest("/absent", 3).unwrap().is_empty());

        db.put_daemon(&daemon("t1", "/tie", 50_000)).unwrap();
        db.put_daemon(&daemon("t2", "/tie", 50_000)).unwrap();
        let tied = db.daemons_in_scope_newest("/tie", 5).unwrap();
        assert_eq!(tied[0].daemon_id, "t2");
        assert_eq!(tied[1].daemon_id, "t1");
    }

    #[test]
    fn daemons_in_scope_newest_reads_through_the_scope_heartbeat_index() {
        let db = Db::open_memory().unwrap();
        let sql = newest_in_scope_sql();
        let mut stmt = db
            .conn()
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let details = stmt
            .query_map(params!["/mine", 5_i64], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n");
        assert!(details.contains("idx_daemons_scope_heartbeat"), "{details}");
        assert!(!details.contains("TEMP B-TREE"), "{details}");
    }

    #[test]
    fn expired_daemons_in_scope_is_indexed_scoped_and_bounded() {
        let db = Db::open_memory().unwrap();
        db.conn().execute_batch("BEGIN").unwrap();
        for n in 0..2_000 {
            db.put_daemon(&daemon(&format!("expired{n:04}"), "/mine", n))
                .unwrap();
        }
        db.put_daemon(&daemon("boundary", "/mine", 2_000)).unwrap();
        db.put_daemon(&daemon("other", "/other", 0)).unwrap();
        db.conn().execute_batch("COMMIT").unwrap();

        let rows = db.expired_daemons_in_scope("/mine", 2_000, 3).unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.daemon_id.as_str())
                .collect::<Vec<_>>(),
            vec!["expired0000", "expired0001", "expired0002"]
        );
        assert!(
            db.expired_daemons_in_scope("/mine", 2_000, 0)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            db.expired_daemons_in_scope("/other", 2_000, 3).unwrap()[0].daemon_id,
            "other"
        );

        let sql = format!(
            "SELECT {DAEMON_COLS} FROM daemons INDEXED BY idx_daemons_scope_heartbeat \
             WHERE scope = ?1 AND heartbeat_at < ?2 \
             ORDER BY heartbeat_at ASC, rowid ASC LIMIT ?3"
        );
        let mut stmt = db
            .conn()
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let details = stmt
            .query_map(params!["/mine", 2_000_i64, 3_i64], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .join("\n");
        assert!(details.contains("idx_daemons_scope_heartbeat"), "{details}");
        assert!(!details.contains("TEMP B-TREE"), "{details}");
    }

    #[test]
    fn migration_is_idempotent() {
        let db = Db::open_memory().unwrap();
        super::migrate_v40(db.conn()).expect("re-migrate");
        super::migrate_v68(db.conn()).expect("re-migrate v68");
        super::migrate_v136(db.conn()).expect("re-migrate v136");
        super::verify_v68_schema(db.conn()).expect("verify v68");
        super::verify_v136_schema(db.conn()).expect("verify v136");
        db.put_daemon(&daemon("d", "/s", 1)).unwrap();
        assert_eq!(db.daemons().unwrap().len(), 1);
    }

    #[test]
    fn pending_pairing_and_pairing_code_are_indexed_id_lookups() {
        let db = Db::open_memory().unwrap();
        let mut pending = pairing("pending", "token", "hash-p", None);
        pending.approved_at = None;
        db.put_pairing(&pending).unwrap();
        db.put_pairing(&pairing("code", "code", "hash-c", None))
            .unwrap();

        assert_eq!(db.pending_pairing("pending", 2_000).unwrap(), Some(pending));
        assert_eq!(db.pending_pairing("code", 2_000).unwrap(), None);
        assert_eq!(db.pairing_code("code").unwrap().unwrap().pairing_id, "code");
        assert!(db.pairing_code("missing").unwrap().is_none());

        for (query, expected) in [
            (
                "pending_pairing",
                vec![
                    "SEARCH pairings USING INDEX sqlite_autoindex_pairings_1",
                    "SEARCH parent USING INDEX sqlite_autoindex_pairings_1",
                ],
            ),
            (
                "pairing_code",
                vec!["SEARCH pairings USING INDEX sqlite_autoindex_pairings_1"],
            ),
        ] {
            let sql = match query {
                "pending_pairing" => format!(
                    "SELECT {PAIRING_COLS} FROM pairings WHERE pairing_id = ?1 AND kind = 'token' AND approved_at IS NULL AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?2) AND NOT EXISTS (SELECT 1 FROM pairings parent WHERE parent.pairing_id = pairings.parent_id AND parent.kind = 'code' AND parent.revoked_at IS NOT NULL)"
                ),
                _ => format!(
                    "SELECT {PAIRING_COLS} FROM pairings WHERE pairing_id = ?1 AND kind = 'code'"
                ),
            };
            let mut stmt = db
                .conn()
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let details = if query == "pending_pairing" {
                stmt.query_map(params!["pending", 2_000_i64], |row| row.get::<_, String>(3))
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap()
                    .join("\n")
            } else {
                stmt.query_map(params!["code"], |row| row.get::<_, String>(3))
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap()
                    .join("\n")
            };
            for wanted in expected {
                assert!(details.contains(wanted), "{query}: {details}");
            }
        }
    }

    #[test]
    fn freshest_live_daemon_picks_the_newest_heartbeat_among_thousands() {
        let db = Db::open_memory().unwrap();
        db.conn().execute_batch("BEGIN").unwrap();
        for n in 0..5_000 {
            db.put_daemon(&daemon(&format!("d{n:05}"), "/state/a", 10_000 + n))
                .unwrap();
        }
        db.put_daemon(&daemon("winner", "/state/a", 20_000))
            .unwrap();
        for n in 0..1_000 {
            db.put_daemon(&daemon(&format!("foreign{n:04}"), "/state/b", 30_000))
                .unwrap();
            db.put_daemon(&daemon(&format!("stale{n:04}"), "/state/a", 1))
                .unwrap();
        }
        db.conn().execute_batch("COMMIT").unwrap();

        let winner = db
            .freshest_live_daemon("/state/a", 20_500, 15_000)
            .unwrap()
            .expect("winner is live");
        assert_eq!(winner.daemon_id, "winner");
    }

    #[test]
    fn freshest_live_daemon_breaks_heartbeat_ties_by_start_then_id() {
        let db = Db::open_memory().unwrap();
        let mut first = daemon("a", "/state/a", 8_000);
        first.started_at = 1_000;
        let mut second = daemon("b", "/state/a", 8_000);
        second.started_at = 2_000;
        let mut third = daemon("c", "/state/a", 8_000);
        third.started_at = 2_000;
        db.put_daemon(&first).unwrap();
        db.put_daemon(&second).unwrap();
        db.put_daemon(&third).unwrap();

        assert_eq!(
            db.freshest_live_daemon("/state/a", 10_000, 6_000)
                .unwrap()
                .unwrap()
                .daemon_id,
            "c"
        );

        let newer_heartbeat = daemon("older-start", "/state/a", 9_000);
        db.put_daemon(&newer_heartbeat).unwrap();
        assert_eq!(
            db.freshest_live_daemon("/state/a", 10_000, 6_000)
                .unwrap()
                .unwrap()
                .daemon_id,
            "older-start"
        );
    }

    #[test]
    fn freshest_live_daemon_is_none_when_every_row_is_stale_or_foreign() {
        let db = Db::open_memory().unwrap();
        db.put_daemon(&daemon("stale", "/state/a", 1)).unwrap();
        db.put_daemon(&daemon("foreign", "/state/b", 9_000))
            .unwrap();

        assert!(
            db.freshest_live_daemon("/state/a", 10_000, 6_000)
                .unwrap()
                .is_none()
        );
    }

    /// Regression (THE-3482): `now_ms - ttl_ms` overflowed for an extreme TTL
    /// (a panic in debug, a wrapped cutoff in release that flipped the
    /// liveness filter). The cutoff now saturates.
    #[test]
    fn extreme_ttl_saturates_the_liveness_cutoff() {
        let db = Db::open_memory().unwrap();
        db.put_daemon(&daemon("d", "/state/a", 9_000)).unwrap();

        // A huge negative TTL saturates the cutoff at i64::MAX: nothing is live.
        assert!(
            db.live_daemons("/state/a", 10_000, i64::MIN)
                .unwrap()
                .is_empty()
        );
        assert!(
            db.freshest_live_daemon("/state/a", 10_000, i64::MIN)
                .unwrap()
                .is_none()
        );

        // A huge TTL from a negative clock saturates at i64::MIN: everything is live.
        assert_eq!(db.live_daemons("/state/a", -10, i64::MAX).unwrap().len(), 1);
        assert!(
            db.freshest_live_daemon("/state/a", -10, i64::MAX)
                .unwrap()
                .is_some()
        );
    }
}
