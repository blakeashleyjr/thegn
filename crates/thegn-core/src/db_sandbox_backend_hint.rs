//! Persistent advisory cache for the last proven sandbox backend.
//!
//! The state database is owner-private. These records contain only identity
//! fingerprints and a backend label; they never contain commands or
//! environment values. Callers must perform this synchronous SQLite work away
//! from the host event loop.

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params, types::ValueRef};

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

fn text(value: ValueRef<'_>, max_bytes: usize) -> Option<String> {
    match value {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes)
            .ok()
            .filter(|value| valid_text(value, max_bytes))
            .map(str::to_owned),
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
                        text(row.get_ref(0)?, 256),
                        text(row.get_ref(1)?, 128),
                        text(row.get_ref(2)?, 256),
                        text(row.get_ref(3)?, 32),
                        match row.get_ref(4)? {
                            ValueRef::Integer(value) => Some(value),
                            _ => None,
                        },
                        match row.get_ref(5)? {
                            ValueRef::Integer(value) => Some(value),
                            _ => None,
                        },
                    ))
                },
            )
            .optional()?;
        let Some((host, config, binary, backend, succeeded_at, generation)) = raw else {
            return Ok(None);
        };
        let (Some(host), Some(config), Some(binary), Some(backend)) =
            (host, config, binary, backend)
        else {
            return Ok(None);
        };
        let (Some(succeeded_at_ms), Some(generation)) = (succeeded_at, generation) else {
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
            || hint.succeeded_at_ms <= now_ms.saturating_sub(SANDBOX_BACKEND_HINT_TTL_MS)
        {
            return Ok(None);
        }
        Ok(Some(hint))
    }

    /// Return the next process-wide fence generation for a proposed hint.
    /// The compare-and-update operation still arbitrates concurrent callers.
    pub fn next_sandbox_backend_hint_generation(&self) -> Result<i64> {
        self.conn()
            .query_row(
                "SELECT last_generation + 1 FROM sandbox_backend_hint_fence WHERE id=1",
                [],
                |row| row.get(0),
            )
            .context("read sandbox backend hint generation fence")
    }

    /// Return the process-shared sandbox recheck epoch.
    ///
    /// Hint writes advance their own generation fence without changing this
    /// value, so normal backend use does not look like a recheck.
    pub fn sandbox_backend_recheck_epoch(&self) -> Result<i64> {
        self.conn()
            .query_row(
                "SELECT epoch FROM sandbox_backend_recheck_epoch WHERE id=1",
                [],
                |row| row.get(0),
            )
            .context("read sandbox backend recheck epoch")
    }

    /// Clear durable sandbox backend hints and advance the shared recheck
    /// epoch in one transaction. A writer holding a generation from before
    /// this call cannot publish after the transaction commits.
    pub fn recheck_sandbox_backend_hints(&self) -> Result<i64> {
        self.transaction_immediate(|db| {
            let current_epoch = db.sandbox_backend_recheck_epoch()?;
            let next_epoch = current_epoch
                .checked_add(1)
                .context("sandbox backend recheck epoch exhausted")?;
            let current_generation: i64 = db.conn().query_row(
                "SELECT last_generation FROM sandbox_backend_hint_fence WHERE id=1",
                [],
                |row| row.get(0),
            )?;
            let next_generation = current_generation
                .checked_add(1)
                .context("sandbox backend hint generation exhausted")?;
            db.conn().execute(
                "UPDATE sandbox_backend_hint_fence SET last_generation=?1 WHERE id=1",
                [next_generation],
            )?;
            db.conn().execute(
                "UPDATE sandbox_backend_recheck_epoch SET epoch=?1 WHERE id=1",
                [next_epoch],
            )?;
            db.conn().execute("DELETE FROM sandbox_backend_hints", [])?;
            Ok(next_epoch)
        })
    }

    /// Atomically publish a hint only if the matching row still has
    /// expected_generation. For a missing or cache-miss row, pass None; the
    /// cache-miss row can be replaced only while it remains malformed, future,
    /// or expired. Generations are globally fenced across row eviction.
    pub fn compare_and_update_sandbox_backend_hint(
        &self,
        expected_epoch: i64,
        expected_generation: Option<i64>,
        now_ms: i64,
        hint: &SandboxBackendHint,
    ) -> Result<bool> {
        validate(hint)?;
        if now_ms < 0
            || hint.succeeded_at_ms > now_ms
            || hint.succeeded_at_ms <= now_ms.saturating_sub(SANDBOX_BACKEND_HINT_TTL_MS)
            || expected_generation
                .is_some_and(|generation| generation <= 0 || hint.generation <= generation)
        {
            bail!("invalid sandbox backend hint compare-and-update generation");
        }
        let changed = self
            .transaction_immediate(|db| {
                let epoch = db.sandbox_backend_recheck_epoch()?;
                if epoch != expected_epoch {
                    return Ok(false);
                }
                let fence: i64 = db.conn().query_row(
                    "SELECT last_generation FROM sandbox_backend_hint_fence WHERE id=1",
                    [],
                    |row| row.get(0),
                )?;
                if hint.generation <= fence {
                    return Ok(false);
                }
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
                     WHERE (typeof(sandbox_backend_hints.succeeded_at_ms) != 'integer'
                         OR typeof(sandbox_backend_hints.generation) != 'integer'
                         OR sandbox_backend_hints.generation <= 0
                         OR sandbox_backend_hints.succeeded_at_ms <= ?7
                         OR sandbox_backend_hints.succeeded_at_ms > ?8
                         OR sandbox_backend_hints.backend NOT IN
                           ('podman-rootless','podman-rootful','docker','smol','bwrap',
                            'systemd','apple','wsl','appcontainer','jobobject','host'))",
                        params![
                            hint.host_identity,
                            hint.config_fingerprint,
                            hint.binary_identity,
                            hint.backend.label(),
                            hint.succeeded_at_ms,
                            hint.generation,
                            now_ms.saturating_sub(SANDBOX_BACKEND_HINT_TTL_MS),
                            now_ms,
                        ],
                    )?
                };
                if changed == 1 {
                    db.conn().execute(
                        "UPDATE sandbox_backend_hint_fence SET last_generation=?1 WHERE id=1",
                        [hint.generation],
                    )?;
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
        db.compare_and_update_sandbox_backend_hint(
            db.sandbox_backend_recheck_epoch().unwrap(),
            expected,
            row.succeeded_at_ms,
            row,
        )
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
            assert_eq!(db.next_sandbox_backend_hint_generation().unwrap(), 2);
        }
        let db = Db::open_at(&path).unwrap();
        assert_eq!(db.next_sandbox_backend_hint_generation().unwrap(), 2);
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
        db.conn()
            .execute(
                "UPDATE sandbox_backend_hints SET backend=CAST(X'FF' AS TEXT)",
                [],
            )
            .unwrap();
        assert_eq!(
            db.sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 10_001)
                .unwrap(),
            None
        );
        let refreshed = hint(Backend::Podman, 10_002, 2);
        assert!(put(&db, None, &refreshed));
        assert_eq!(
            db.sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 10_003)
                .unwrap(),
            Some(refreshed)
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
            let mut row = hint(Backend::Docker, 10_000 + index, index + 1);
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

    #[test]
    fn misses_from_clock_rollback_and_expiry_can_be_refreshed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let row = hint(Backend::Docker, 10_000, 1);
        {
            let db = Db::open_at(&path).unwrap();
            assert!(put(&db, None, &row));
            assert_eq!(
                db.sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 9_999)
                    .unwrap(),
                None
            );
            let rollback_refresh = hint(Backend::Podman, 9_999, 2);
            assert!(put(&db, None, &rollback_refresh));
        }
        let db = Db::open_at(&path).unwrap();
        let expired_refresh = hint(Backend::Bwrap, 10_000 + SANDBOX_BACKEND_HINT_TTL_MS, 3);
        assert_eq!(
            db.sandbox_backend_hint(
                "host-id-a",
                "config-fp-a",
                "podman-id-a",
                expired_refresh.succeeded_at_ms,
            )
            .unwrap(),
            None
        );
        assert!(put(&db, None, &expired_refresh));
        assert_eq!(
            db.sandbox_backend_hint(
                "host-id-a",
                "config-fp-a",
                "podman-id-a",
                expired_refresh.succeeded_at_ms + 1,
            )
            .unwrap(),
            Some(expired_refresh)
        );
    }

    #[test]
    fn exact_ttl_is_expired_and_rejected_proofs_preserve_the_incumbent() {
        let db = Db::open_memory().unwrap();
        let row = hint(Backend::Docker, 1_000, 1);
        assert!(put(&db, None, &row));
        assert_eq!(
            db.sandbox_backend_hint(
                "host-id-a",
                "config-fp-a",
                "podman-id-a",
                1_000 + SANDBOX_BACKEND_HINT_TTL_MS,
            )
            .unwrap(),
            None
        );
        let future = hint(Backend::Podman, 2_000, 2);
        assert!(
            db.compare_and_update_sandbox_backend_hint(
                db.sandbox_backend_recheck_epoch().unwrap(),
                Some(1),
                1_999,
                &future,
            )
            .is_err()
        );
        assert_eq!(
            db.sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 1_001)
                .unwrap(),
            Some(row)
        );
    }

    #[test]
    fn miss_refresh_does_not_replace_a_concurrent_valid_replacement() {
        let db = Db::open_memory().unwrap();
        let first = hint(Backend::Docker, 1_000, 1);
        assert!(put(&db, None, &first));
        db.conn()
            .execute("UPDATE sandbox_backend_hints SET backend='unknown'", [])
            .unwrap();
        assert_eq!(
            db.sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 1_001)
                .unwrap(),
            None
        );
        let replacement = hint(Backend::Podman, 1_002, 2);
        assert!(put(&db, Some(1), &replacement));
        let stale_refresh = hint(Backend::Bwrap, 1_003, 3);
        assert!(!put(&db, None, &stale_refresh));
        assert_eq!(
            db.sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 1_004)
                .unwrap(),
            Some(replacement)
        );
    }

    #[test]
    fn generation_fence_survives_eviction_and_reinsertion() {
        let db = Db::open_memory().unwrap();
        let first = hint(Backend::Docker, 10_000, 1);
        assert!(put(&db, None, &first));
        let second = hint(Backend::Podman, 10_001, 2);
        assert!(put(&db, Some(1), &second));
        for generation in 3..=(MAX_SANDBOX_BACKEND_HINTS + 3) {
            let mut other = hint(Backend::Docker, 10_000 + generation, generation);
            other.host_identity = format!("other-{generation}");
            assert!(put(&db, None, &other));
        }
        let stale = hint(Backend::Docker, 10_000, MAX_SANDBOX_BACKEND_HINTS + 5);
        let reused_generation = hint(Backend::Bwrap, 20_000, 1);
        assert!(!put(&db, None, &reused_generation));
        let reinserted = hint(Backend::Bwrap, 20_000, MAX_SANDBOX_BACKEND_HINTS + 4);
        assert!(put(&db, None, &reinserted));
        assert!(!put(&db, Some(1), &stale));
        assert_eq!(
            db.sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 20_001)
                .unwrap(),
            Some(reinserted)
        );
    }

    #[test]
    fn recheck_is_shared_and_fences_a_previously_started_hint_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let writer = Db::open_at(&path).unwrap();
        let observer = Db::open_at(&path).unwrap();
        let current = hint(Backend::Docker, 10_000, 1);
        assert!(put(&writer, None, &current));
        let mut other_current = hint(Backend::Podman, 10_000, 2);
        other_current.host_identity = "host-id-b".into();
        assert!(put(&writer, None, &other_current));

        let observed_epoch = observer.sandbox_backend_recheck_epoch().unwrap();
        let stale_write = hint(Backend::Podman, 10_001, 3);
        assert_eq!(observer.next_sandbox_backend_hint_generation().unwrap(), 3);

        let new_epoch = writer.recheck_sandbox_backend_hints().unwrap();
        assert_eq!(new_epoch, observed_epoch + 1);
        assert_eq!(observer.sandbox_backend_recheck_epoch().unwrap(), new_epoch);
        assert_eq!(
            observer
                .sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 10_002)
                .unwrap(),
            None
        );
        assert_eq!(
            observer
                .sandbox_backend_hint("host-id-b", "config-fp-a", "podman-id-a", 10_002)
                .unwrap(),
            None
        );
        assert!(
            !observer
                .compare_and_update_sandbox_backend_hint(
                    observed_epoch,
                    None,
                    stale_write.succeeded_at_ms,
                    &stale_write,
                )
                .unwrap()
        );

        let fresh = hint(
            Backend::Podman,
            10_003,
            observer.next_sandbox_backend_hint_generation().unwrap(),
        );
        assert!(put(&observer, None, &fresh));
        assert_eq!(
            writer
                .sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 10_004)
                .unwrap(),
            Some(fresh)
        );
    }

    #[test]
    fn proof_started_before_recheck_cannot_publish_with_a_fresh_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let proof = Db::open_at(&path).unwrap();
        let rechecker = Db::open_at(&path).unwrap();
        let observed_epoch = proof.sandbox_backend_recheck_epoch().unwrap();
        rechecker.recheck_sandbox_backend_hints().unwrap();

        let retry_generation = proof.next_sandbox_backend_hint_generation().unwrap();
        let late_proof = hint(Backend::Docker, 10_001, retry_generation);
        assert!(
            !proof
                .compare_and_update_sandbox_backend_hint(
                    observed_epoch,
                    None,
                    late_proof.succeeded_at_ms,
                    &late_proof,
                )
                .unwrap()
        );
        assert_eq!(
            rechecker
                .sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 10_002)
                .unwrap(),
            None
        );
    }

    #[test]
    fn normal_hint_use_does_not_advance_the_recheck_epoch() {
        let db = Db::open_memory().unwrap();
        let before = db.sandbox_backend_recheck_epoch().unwrap();
        let current = hint(Backend::Docker, 10_000, before + 1);
        assert!(put(&db, None, &current));

        assert_eq!(db.sandbox_backend_recheck_epoch().unwrap(), before);
        assert_eq!(
            db.sandbox_backend_hint("host-id-a", "config-fp-a", "podman-id-a", 10_001)
                .unwrap(),
            Some(current)
        );
        assert_eq!(db.sandbox_backend_recheck_epoch().unwrap(), before);
    }
}
