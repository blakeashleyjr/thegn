//! Process-local memo for schema-shape and page-integrity verification of a shared DB.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct VerificationKey {
    path: PathBuf,
    identity: String,
    version: i64,
    schema_cookie: i64,
}

impl VerificationKey {
    pub(super) fn for_path(path: &Path, version: i64, schema_cookie: i64) -> Option<Self> {
        Self::for_path_with_identity(
            path,
            version,
            schema_cookie,
            crate::util::file_identity_for_memo,
        )
    }

    fn for_path_with_identity(
        path: &Path,
        version: i64,
        schema_cookie: i64,
        identity_for_path: impl FnOnce(&Path) -> Option<String>,
    ) -> Option<Self> {
        let path = std::fs::canonicalize(path).ok()?;
        let identity = identity_for_path(&path);
        Self::from_canonical_path(path, version, schema_cookie, identity)
    }

    fn from_canonical_path(
        path: PathBuf,
        version: i64,
        schema_cookie: i64,
        identity: Option<String>,
    ) -> Option<Self> {
        let identity = identity?;
        Some(Self {
            path,
            identity,
            version,
            schema_cookie,
        })
    }
}

fn verified() -> &'static Mutex<HashSet<VerificationKey>> {
    static VERIFIED: OnceLock<Mutex<HashSet<VerificationKey>>> = OnceLock::new();
    VERIFIED.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(super) fn is_verified(key: &VerificationKey) -> bool {
    verified()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .contains(key)
}

pub(super) fn verify_once(
    key: VerificationKey,
    verify: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    // A key is inserted only after the caller's open has passed `quick_check`
    // and these schema-shape probes, so `is_verified` also gates the page scan
    // in `Db::init_with` (THE-4144).
    if is_verified(&key) {
        return Ok(());
    }
    verify()?;
    verified()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(key);
    Ok(())
}

#[cfg(test)]
thread_local! {
    static VERIFICATION_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn count_verification() {
    VERIFICATION_COUNT.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
fn verification_count() -> usize {
    VERIFICATION_COUNT.with(std::cell::Cell::get)
}

#[cfg(test)]
thread_local! {
    static INTEGRITY_CHECK_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn count_integrity_check() {
    INTEGRITY_CHECK_COUNT.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
fn integrity_check_count() -> usize {
    INTEGRITY_CHECK_COUNT.with(std::cell::Cell::get)
}

#[cfg(test)]
mod tests {
    use super::verification_count;
    use super::{VerificationKey, integrity_check_count, verify_once};
    use crate::db::Db;

    /// Integrity is checked once per process for each file identity, schema
    /// version and schema cookie; warm opens do not repeat the page scan.
    #[test]
    fn fast_open_checks_integrity_once_per_file_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.db");
        ready_db(&path); // bootstrap
        ready_db(&path); // first fast open: checks and memoizes
        let before = integrity_check_count();
        for _ in 0..100 {
            ready_db(&path);
        }
        assert_eq!(
            integrity_check_count(),
            before,
            "warm opens of one file identity reuse the quick_check memo"
        );

        let replacement = dir.path().join("replacement.db");
        ready_db(&replacement);
        std::fs::rename(&replacement, &path).unwrap();
        let before = integrity_check_count();
        ready_db(&path);
        assert_eq!(
            integrity_check_count(),
            before + 1,
            "a replacement inode is checked again"
        );
    }

    /// An ordinary path is not the shared state DB, so its opens have no memo
    /// key and every one of them still scans the file.
    #[test]
    fn warm_open_without_memo_key_still_checks_integrity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unshared.db");
        drop(Db::open_at(&path).unwrap());
        let before = integrity_check_count();
        drop(Db::open_at(&path).unwrap());
        drop(Db::open_at(&path).unwrap());
        assert_eq!(
            integrity_check_count(),
            before + 2,
            "opens without a verification key check integrity every time"
        );
    }

    #[test]
    fn same_inode_data_page_corruption_returns_recovery_guidance() {
        use std::io::{Seek, SeekFrom, Write};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.db");
        ready_db(&path);
        ready_db(&path); // Establish the schema verification memo.

        let conn = Db::open_connection(&path, BUSY).unwrap();
        conn.execute_batch(
            "CREATE TABLE corruption_probe (payload BLOB); \
             INSERT INTO corruption_probe VALUES (zeroblob(20000)); \
             PRAGMA wal_checkpoint(TRUNCATE); \
             PRAGMA journal_mode=DELETE;",
        )
        .unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        let root_page: i64 = conn
            .query_row(
                "SELECT rootpage FROM sqlite_schema WHERE name = 'corruption_probe'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);

        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start((page_size * (root_page - 1)) as u64))
            .unwrap();
        file.write_all(&[0; 100]).unwrap();
        drop(file);

        // The probe table changed the schema cookie, so this open has a new key,
        // misses the memo (as a new process would) and runs quick_check.
        let error = match Db::open_connection(&path, BUSY)
            .and_then(|conn| Db::init_with(conn, true, Some(&path), Some(&path), BUSY))
        {
            Ok(_) => panic!("corrupt data page was accepted"),
            Err(error) => format!("{error:#}"),
        };
        assert!(error.contains("corrupt"), "unexpected error: {error}");
        assert!(
            error.contains("upgrading-and-uninstalling.md"),
            "missing recovery guidance: {error}"
        );
    }

    fn ready_db(path: &Path) {
        // This is the same canonical shared-path branch used by `open_at` for
        // the state DB; ordinary unrelated `open_at` paths intentionally do
        // not memoize verification.
        let conn = Db::open_connection(path, BUSY).unwrap();
        let db = Db::init_with(conn, true, Some(path), Some(path), BUSY).unwrap();
        drop(db);
    }

    use std::path::Path;

    const BUSY: std::time::Duration = std::time::Duration::from_millis(5000);

    #[test]
    fn fast_open_memo_is_path_and_inode_specific() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.db");
        let second = dir.path().join("second.db");
        ready_db(&first);
        ready_db(&first); // first fast open performs and memoizes verification
        let before = verification_count();
        ready_db(&first);
        assert_eq!(verification_count(), before, "same file verifies once");
        ready_db(&second);
        ready_db(&second);
        assert_eq!(
            verification_count(),
            before + 1,
            "different path verifies again"
        );

        let replacement = dir.path().join("replacement.db");
        ready_db(&replacement);
        std::fs::rename(&replacement, &first).unwrap();
        ready_db(&first);
        assert_eq!(
            verification_count(),
            before + 2,
            "replacement inode verifies again"
        );
    }

    #[test]
    fn verification_key_includes_schema_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schema.db");
        ready_db(&path);
        let v1 = VerificationKey::for_path(&path, 1, 0).unwrap();
        let v2 = VerificationKey::for_path(&path, 2, 0).unwrap();
        let changed_cookie = VerificationKey::for_path(&path, 1, 1).unwrap();
        assert_ne!(v1, v2);
        assert_ne!(v1, changed_cookie);

        let before = verification_count();
        verify_once(v1.clone(), || {
            super::count_verification();
            Ok(())
        })
        .unwrap();
        assert_eq!(verification_count(), before + 1);
        verify_once(v1, || {
            super::count_verification();
            Ok(())
        })
        .unwrap();
        assert_eq!(verification_count(), before + 1);
        verify_once(v2, || {
            super::count_verification();
            Ok(())
        })
        .unwrap();
        assert_eq!(verification_count(), before + 2);
    }

    #[test]
    fn in_place_schema_change_is_rejected_after_memoized_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in-place-schema.sqlite");
        ready_db(&path);
        ready_db(&path); // Establish the schema verification memo.
        let before = verification_count();
        ready_db(&path);
        assert_eq!(
            verification_count(),
            before,
            "a warm reopen must reuse the schema verification memo"
        );

        let conn = Db::open_connection(&path, BUSY).unwrap();
        conn.execute_batch("DROP TABLE model_proxy_scope_memberships")
            .unwrap();
        drop(conn);
        let error = match Db::open_connection(&path, BUSY)
            .and_then(|conn| Db::init_with(conn, true, Some(&path), Some(&path), BUSY))
        {
            Ok(_) => panic!("an in-place schema change must invalidate the verification memo"),
            Err(error) => error,
        };
        assert!(
            format!("{error:#}").contains("model_proxy_scope_memberships"),
            "unexpected error: {error:#}"
        );
    }

    #[test]
    fn verification_key_is_not_created_without_reliable_file_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        assert!(
            VerificationKey::for_path_with_identity(path, 1, 0, |_| None).is_none(),
            "a canonical path alone must not memoize schema verification"
        );
    }
}
