//! Process-local memo for schema-shape and page-integrity verification of a shared DB.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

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

    pub(super) fn schema_cookie(&self) -> i64 {
        self.schema_cookie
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

/// One verification slot per key. The slot's own lock is held while the check
/// runs, so concurrent first opens of the same key share one check while checks
/// of unrelated keys never wait on each other. A failed check leaves the slot
/// unset, so the next open retries it.
type Slot = Arc<Mutex<bool>>;
type Slots = Mutex<HashMap<VerificationKey, Slot>>;

/// Schema-shape probes, memoized per key.
fn schema_slots() -> &'static Slots {
    static SLOTS: OnceLock<Slots> = OnceLock::new();
    SLOTS.get_or_init(Slots::default)
}

/// Page-integrity (`quick_check`) results, memoized per key (THE-4144).
fn integrity_slots() -> &'static Slots {
    static SLOTS: OnceLock<Slots> = OnceLock::new();
    SLOTS.get_or_init(Slots::default)
}

fn slot_for(slots: &Slots, key: &VerificationKey) -> Slot {
    slots
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .entry(key.clone())
        .or_default()
        .clone()
}

/// Run `check` unless this key already passed. `check` returns `Ok(true)` to
/// memoize its success, or `Ok(false)` for a pass that must not be remembered.
fn run_once(
    slots: &Slots,
    key: &VerificationKey,
    check: impl FnOnce() -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
    let slot = slot_for(slots, key);
    let mut done = slot.lock().unwrap_or_else(|poison| poison.into_inner());
    if !*done && check()? {
        *done = true;
    }
    Ok(())
}

pub(super) fn is_verified(key: &VerificationKey) -> bool {
    let slot = slot_for(schema_slots(), key);
    *slot.lock().unwrap_or_else(|poison| poison.into_inner())
}

pub(super) fn verify_once(
    key: VerificationKey,
    verify: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    run_once(schema_slots(), &key, || verify().map(|()| true))
}

/// Run the page scan once per key per process. The scan reports whether its
/// success may be remembered (it must not be when the file identity changed
/// while it ran).
pub(super) fn verify_integrity_once(
    key: &VerificationKey,
    scan: impl FnOnce() -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
    run_once(integrity_slots(), key, scan)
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
    use super::{VerificationKey, integrity_check_count, verify_integrity_once, verify_once};
    use crate::db::Db;

    /// Integrity is checked once per process for each file identity, schema
    /// version and schema cookie; warm opens do not repeat the page scan.
    #[test]
    fn fast_open_checks_integrity_once_per_file_identity() {
        let _state = crate::testenv::IsolatedState::new();
        let path = crate::db::state_db_path();
        drop(Db::open_at(&path).unwrap()); // bootstrap (full init)
        let before = integrity_check_count();
        for _ in 0..100 {
            drop(Db::open_at(&path).unwrap());
        }
        assert_eq!(
            integrity_check_count(),
            before + 1,
            "100 warm opens of one file run quick_check exactly once"
        );

        let replacement = path.with_file_name("replacement.db");
        std::fs::copy(&path, &replacement).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let before = integrity_check_count();
        drop(Db::open_at(&path).unwrap());
        assert_eq!(
            integrity_check_count(),
            before + 1,
            "a replacement inode is checked again"
        );
    }

    /// The first open of a file whose identity the memo has not seen reports
    /// in-place page corruption even though the schema version and cookie are
    /// unchanged, which is what a new process or a replaced inode looks like.
    #[test]
    fn replaced_inode_with_unchanged_schema_stamps_reports_corruption() {
        use std::io::{Seek, SeekFrom, Write};

        let _state = crate::testenv::IsolatedState::new();
        let path = crate::db::state_db_path();
        drop(Db::open_at(&path).unwrap());
        let conn = Db::open_connection(&path, BUSY).unwrap();
        conn.execute_batch(
            "CREATE TABLE corruption_probe (payload BLOB); \
             INSERT INTO corruption_probe VALUES (zeroblob(20000));",
        )
        .unwrap();
        drop(conn);
        drop(Db::open_at(&path).unwrap());
        drop(Db::open_at(&path).unwrap()); // memoized for this identity
        let conn = Db::open_connection(&path, BUSY).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;")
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

        // Same bytes and schema cookie, different inode, one damaged page.
        let damaged = path.with_file_name("damaged.db");
        std::fs::copy(&path, &damaged).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&damaged)
            .unwrap();
        file.seek(SeekFrom::Start((page_size * (root_page - 1)) as u64))
            .unwrap();
        file.write_all(&[0; 100]).unwrap();
        drop(file);
        std::fs::rename(&damaged, &path).unwrap();

        let error = match Db::open_at(&path) {
            Ok(_) => panic!("corrupt data page was accepted"),
            Err(error) => format!("{error:#}"),
        };
        assert!(error.contains("corrupt"), "unexpected error: {error}");
        assert!(
            error.contains("upgrading-and-uninstalling.md"),
            "missing recovery guidance: {error}"
        );
    }

    /// The memo is keyed by the file actually opened. A state-dir alias that
    /// was retargeted must not reuse the previous target's memo, even when a
    /// stale cached lease path still names the old file.
    #[test]
    fn retargeted_alias_does_not_reuse_the_previous_files_memo() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.db");
        let new = dir.path().join("new.db");
        ready_db(&old);
        ready_db(&new);
        let alias = dir.path().join("alias.db");
        if !crate::testenv::symlink_file(&old, &alias).unwrap() {
            return; // no symlinks for this user on this host
        }
        ready_db(&alias);
        ready_db(&alias); // memoized against old.db
        let before = integrity_check_count();
        ready_db(&alias);
        assert_eq!(integrity_check_count(), before, "alias hits the old memo");

        std::fs::remove_file(&alias).unwrap();
        assert!(crate::testenv::symlink_file(&new, &alias).unwrap());
        let conn = Db::open_connection(&alias, BUSY).unwrap();
        // `old` is the stale shared path a cached lease lookup would return.
        Db::init_with(conn, true, Some(&old), Some(&alias), BUSY).unwrap();
        assert_eq!(
            integrity_check_count(),
            before + 1,
            "the retargeted file is scanned on its first open"
        );
    }

    /// Simultaneous first verifications of one key share a single scan, a
    /// failed scan stays retryable, and unrelated keys do not wait on it.
    #[test]
    fn concurrent_cold_key_scans_once_and_failures_retry() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cold.db");
        ready_db(&path);
        let key = Arc::new(VerificationKey::for_path(&path, 1, 7).unwrap());
        let scans = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (key, scans, start) = (key.clone(), scans.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    verify_integrity_once(&key, || {
                        scans.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(30));
                        Ok(true)
                    })
                    .unwrap();
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(scans.load(Ordering::SeqCst), 1, "one shared scan");

        let failing = VerificationKey::for_path(&path, 1, 8).unwrap();
        assert!(verify_integrity_once(&failing, || anyhow::bail!("corrupt")).is_err());
        let retried = AtomicUsize::new(0);
        verify_integrity_once(&failing, || {
            retried.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })
        .unwrap();
        verify_integrity_once(&failing, || {
            retried.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })
        .unwrap();
        assert_eq!(retried.load(Ordering::SeqCst), 1, "failure retried once");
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
