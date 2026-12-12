//! Persistent advisory cache for the last proven sandbox backend.
//!
//! The state database is owner-private. These records contain only identity
//! fingerprints and a backend label; they never contain commands or
//! environment values. Callers must perform this synchronous SQLite work away
//! from the host event loop.

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params, types::Value};

use crate::{db::Db, sandbox::Backend};

/// A hint is useful for at most seven days after a proven launch.
pub const SANDBOX_BACKEND_HINT_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
/// At most this many host/config/runtime combinations are retained.
pub const MAX_SANDBOX_BACKEND_HINTS: i64 = 64;

/// One advisory backend record, keyed by host, effective config, and binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxBackendHint {
    pub host_identity: String,
    pub config_fingerprint: String,
    pub binary_identity: String,
    pub backend: Backend,
    pub succeeded_at_ms: i64,
    pub generation: i64,
}

fn valid_text(value: &str, max_bytes: usize) -> bool {
    !value.is_empty() && value.len() <= max_bytes && !value.contains('\0')
}

fn validate(hint: &SandboxBackendHint) -> Result<()> {
    if !valid_text(&hint.host_identity, 256)
        || !valid_text(&hint.config_fingerprint, 128)
        || !valid_text(&hint.binary_identity, 256)
        || hint.succeeded_at_ms < 0
        || hint.generation <= 0
    {
        bail!("invalid sandbox backend hint identity, timestamp, or generation");
    }
    Ok(())
}

fn text(value: Value, max_bytes: usize) -> Option<String> {
    match value {
        Value::Text(value) if valid_text(&value, max_bytes) => Some(value),
        _ => None,
    }
}

impl Db {
    /// Return a matching hint if it is valid and not older than the seven-day
    /// advisory TTL. Missing, malformed, mismatched, and stale rows are cache
    /// misses.
    pub fn sandbox_backend_hint(
        &self,
        host_identity: &str,
        config_fingerprint: &str,
        binary_identity: &str,
        now_ms: i64,
    ) -> Result<Option<SandboxBackendHint>> {
        if !valid_text(host_identity, 256)
            || !valid_text(config_fingerprint, 128)
            || !valid_text(binary_identity, 256)
            || now_ms < 0
        {
            return Ok(None);
        }
        let raw = self
            .conn()
            .query_row(
                "SELECT host_identity, config_fingerprint, binary_identity, backend,
                        succeeded_at_ms, generation
                 FROM sandbox_backend_hints
                 WHERE host_identity=?1 AND config_fingerprint=?2 AND binary_identity=?3",
                params![host_identity, config_fingerprint, binary_identity],
                |row| {
                    Ok((
                        row.get::<_, Value>(0)?,
                        row.get::<_, Value>(1)?,
                        row.get::<_, Value>(2)?,
                        row.get::<_, Value>(3)?,
                        row.get::<_, Value>(4)?,
                        row.get::<_, Value>(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((host, config, binary, backend, succeeded_at, generation)) = raw else {
            return Ok(None);
        };
        let (Some(host), Some(config), Some(binary), Some(backend)) = (
            text(host, 256),
            text(config, 128),
            text(binary, 256),
            text(backend, 32),
        ) else {
            return Ok(None);
        };
        let (Value::Integer(succeeded_at_ms), Value::Integer(generation)) =
            (succeeded_at, generation)
        else {
            return Ok(None);
        };
        let Some(backend) = Backend::parse(&backend).filter(|parsed| parsed.label() == backend)
        else {
            return Ok(None);
        };
        let hint = SandboxBackendHint {
            host_identity: host,
            config_fingerprint: config,
            binary_identity: binary,
            backend,
            succeeded_at_ms,
            generation,
        };
        if validate(&hint).is_err()
            || hint.succeeded_at_ms > now_ms
            || now_ms.saturating_sub(hint.succeeded_at_ms) > SANDBOX_BACKEND_HINT_TTL_MS
        {
            return Ok(None);
        }
        Ok(Some(hint))
    }

    /// Atomically publish a hint only if the matching row still has
    /// expected_generation. For a missing or expired row, pass None; an
    /// expired row can be replaced only by a higher generation. Out-of-order
    /// writers therefore cannot overwrite a newer proof.
    pub fn compare_and_update_sandbox_backend_hint(
        &self,
        expected_generation: Option<i64>,
        now_ms: i64,
        hint: &SandboxBackendHint,
    ) -> Result<bool> {
        validate(hint)?;
        if now_ms < 0
            || expected_generation
                .is_some_and(|generation| generation <= 0 || hint.generation <= generation)
        {
            bail!("invalid sandbox backend hint compare-and-update generation");
        }
        let changed = self
            .transaction_immediate(|db| {
                let changed = if let Some(expected_generation) = expected_generation {
                    db.conn().execute(
                        "UPDATE sandbox_backend_hints
                     SET backend=?1, succeeded_at_ms=?2, generation=?3
                     WHERE host_identity=?4 AND config_fingerprint=?5
                       AND binary_identity=?6 AND generation=?7",
                        params![
                            hint.backend.label(),
                            hint.succeeded_at_ms,
                            hint.generation,
                            hint.host_identity,
                            hint.config_fingerprint,
                            hint.binary_identity,
                            expected_generation,
                        ],
                    )?
                } else {
                    db.conn().execute(
                        "INSERT INTO sandbox_backend_hints
                       (host_identity, config_fingerprint, binary_identity, backend,
                        succeeded_at_ms, generation)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(host_identity, config_fingerprint, binary_identity)
                     DO UPDATE SET backend=excluded.backend,
                       succeeded_at_ms=excluded.succeeded_at_ms,
                       generation=excluded.generation
                     WHERE sandbox_backend_hints.succeeded_at_ms <= ?7
                       AND excluded.generation > sandbox_backend_hints.generation",
                        params![
                            hint.host_identity,
                            hint.config_fingerprint,
                            hint.binary_identity,
                            hint.backend.label(),
                            hint.succeeded_at_ms,
                            hint.generation,
                            now_ms.saturating_sub(SANDBOX_BACKEND_HINT_TTL_MS),
                        ],
                    )?
                };
                if changed == 1 {
                    db.conn().execute(
                        "DELETE FROM sandbox_backend_hints WHERE rowid IN (
                       SELECT rowid FROM sandbox_backend_hints
                       ORDER BY succeeded_at_ms DESC, generation DESC
                       LIMIT -1 OFFSET ?1
                     )",
                        [MAX_SANDBOX_BACKEND_HINTS],
                    )?;
                }
                Ok(changed == 1)
            })
            .context("compare-and-update sandbox backend hint")?;
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hint(backend: Backend, succeeded_at_ms: i64, generation: i64) -> SandboxBackendHint {
        SandboxBackendHint {
            host_identity: "host-id-a".into(),
            config_fingerprint: "config-fp-a".into(),
            binary_identity: "podman-id-a".into(),
            backend,
            succeeded_at_ms,
            generation,
        }
    }

    fn put(db: &Db, expected: Option<i64>, row: &SandboxBackendHint) -> bool {
        db.compare_and_update_sandbox_backend_hint(expected, row.succeeded_at_ms, row)
            .unwrap()
    }

    #[test]
    fn a_hint_survives_reopening_the_state_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let expected = hint(Backend::Docker, 10_000, 1);
        {
            let db = Db::open_at(&path).unwrap();
            assert!(put(&db, None, &expected));
        }
        let db = Db::open_at(&path).unwrap();
        assert_eq!(
            db.sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 10_001)
                .unwrap(),
            Some(expected)
        );
    }

    #[test]
    fn expired_and_future_hints_are_cache_misses() {
        let db = Db::open_memory().unwrap();
        let row = hint(Backend::Docker, 1_000, 1);
        assert!(put(&db, None, &row));
        assert_eq!(
            db.sandbox_backend_hint(
                "host-id-a",
                "config-fp-a",
                "podman-id-a",
                1_000 + SANDBOX_BACKEND_HINT_TTL_MS + 1,
            )
            .unwrap(),
            None
        );
        assert_eq!(
            db.sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 999)
                .unwrap(),
            None
        );
    }

    #[test]
    fn malformed_rows_are_cache_misses() {
        let db = Db::open_memory().unwrap();
        let row = hint(Backend::Docker, 10_000, 1);
        assert!(put(&db, None, &row));
        db.conn()
            .execute("UPDATE sandbox_backend_hints SET backend='unknown'", [])
            .unwrap();
        assert_eq!(
            db.sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 10_001)
                .unwrap(),
            None
        );
    }

    #[test]
    fn host_config_and_binary_changes_each_miss() {
        let db = Db::open_memory().unwrap();
        let row = hint(Backend::Docker, 10_000, 1);
        assert!(put(&db, None, &row));
        for (host, config, binary) in [
            ("host-id-b", "config-fp-a", "podman-id-a"),
            ("host-id-a", "config-fp-b", "podman-id-a"),
            ("host-id-a", "config-fp-a", "podman-id-b"),
        ] {
            assert_eq!(
                db.sandbox_backend_hint(host, config, binary, 10_001)
                    .unwrap(),
                None
            );
        }
    }

    #[test]
    fn an_out_of_order_writer_cannot_replace_a_newer_generation() {
        let db = Db::open_memory().unwrap();
        let first = hint(Backend::Docker, 10_000, 1);
        assert!(put(&db, None, &first));
        let newer = hint(Backend::Podman, 10_100, 2);
        assert!(put(&db, Some(1), &newer));
        let stale = hint(Backend::Docker, 10_050, 2);
        assert!(!put(&db, Some(1), &stale));
        assert_eq!(
            db.sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 10_101)
                .unwrap(),
            Some(newer)
        );
    }

    #[test]
    fn the_hint_table_is_bounded() {
        let db = Db::open_memory().unwrap();
        for index in 0..(MAX_SANDBOX_BACKEND_HINTS + 3) {
            let mut row = hint(Backend::Docker, 10_000 + index, 1);
            row.host_identity = format!("host-{index}");
            assert!(put(&db, None, &row));
        }
        let count: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM sandbox_backend_hints", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, MAX_SANDBOX_BACKEND_HINTS);
    }
}
