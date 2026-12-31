//! Automatic backup of the state database before a forward schema migration.
//!
//! The migrator is forward-only: once `user_version` is stamped higher, an older
//! build refuses the file. A timestamped SQLite online backup next to the
//! database makes a bad migration (or a rollback to the previous release) recoverable.
//! If that copy cannot be written and verified, the migration is refused unless
//! `THEGN_MIGRATE_WITHOUT_BACKUP=1` is set.
//! Automatic rotation retains the just-published copy plus the two newest
//! remaining copies by stamp. Restore steps live in
//! `docs/help/upgrading-and-uninstalling.md`.

use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::{Path, PathBuf};

/// How many pre-migration backups are retained next to the database.
pub const KEEP: usize = 3;

const PREFIX: &str = "thegn.db.pre-migrate-";
const SUFFIX: &str = ".bak";

/// Escape hatch for [`MigrationBackupError`]: set to `1`/`true`/`yes` to migrate
/// even though no rollback copy could be written.
pub const MIGRATE_WITHOUT_BACKUP_ENV: &str = "THEGN_MIGRATE_WITHOUT_BACKUP";

/// A forward migration was refused, before any schema change, because its
/// rollback copy could not be written and verified.
#[derive(Debug)]
pub struct MigrationBackupError {
    database: PathBuf,
    observed: i64,
    required: i64,
    cause: anyhow::Error,
}

impl std::fmt::Display for MigrationBackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "refusing to migrate state database {} from schema v{} to v{} because its backup failed: {:#}. The database was not migrated. Free disk space or fix the cause, then retry. To migrate without a rollback copy, set {MIGRATE_WITHOUT_BACKUP_ENV}=1",
            self.database.display(),
            self.observed,
            self.required,
            self.cause
        )
    }
}

impl std::error::Error for MigrationBackupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

/// Read the [`MIGRATE_WITHOUT_BACKUP_ENV`] escape hatch.
fn migrate_without_backup_allowed() -> bool {
    matches!(
        std::env::var(MIGRATE_WITHOUT_BACKUP_ENV).as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

/// Back up `db_file` before it migrates from `from_version` to `to_version`.
/// An error means the caller must not change the schema. With
/// [`MIGRATE_WITHOUT_BACKUP_ENV`] set, a failed backup only warns.
pub(crate) fn require_backup_before_migration(
    conn: &Connection,
    db_file: &Path,
    from_version: i64,
    to_version: i64,
) -> Result<()> {
    match backup_before_migration(conn, db_file, from_version, chrono::Utc::now()) {
        Ok(backup) => tracing::info!(
            target: "thegn::db",
            from = from_version,
            to = to_version,
            backup = %backup.display(),
            "backed up the state database before migrating"
        ),
        Err(cause) if migrate_without_backup_allowed() => tracing::warn!(
            target: "thegn::db",
            error = %format!("{cause:#}"),
            database = %db_file.display(),
            override_env = MIGRATE_WITHOUT_BACKUP_ENV,
            "could not back up the state database before migrating; continuing without a rollback copy"
        ),
        Err(cause) => {
            return Err(MigrationBackupError {
                database: db_file.to_path_buf(),
                observed: from_version,
                required: to_version,
                cause,
            }
            .into());
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FAIL_WRITES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `body` with every backup write on this thread failing part-way.
#[cfg(test)]
pub(crate) fn with_failing_writer<T>(body: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            FAIL_WRITES.set(false);
        }
    }
    FAIL_WRITES.set(true);
    let _reset = Reset;
    body()
}

/// `thegn.db.pre-migrate-<UTC stamp>-v<from>.bak`. The stamp is fixed-width
/// (`%Y%m%dT%H%M%SZ`), so names sort chronologically as plain strings.
pub fn backup_file_name(stamp: &str, from_version: i64) -> String {
    format!("{PREFIX}{stamp}-v{from_version}{SUFFIX}")
}

/// Whether `name` is one of this module's backup files.
pub fn is_backup_name(name: &str) -> bool {
    name.starts_with(PREFIX) && name.ends_with(SUFFIX)
}

/// The backup names to delete so only the newest `keep` remain. Names that are
/// not backups are never returned.
pub fn rotation_victims(names: &[String], keep: usize) -> Vec<String> {
    let mut backups: Vec<&String> = names.iter().filter(|n| is_backup_name(n)).collect();
    backups.sort();
    let excess = backups.len().saturating_sub(keep);
    backups.into_iter().take(excess).cloned().collect()
}

/// Delete all but the newest `keep` backups in `dir`. Best-effort per file.
pub fn rotate(dir: &Path, keep: usize) -> Result<Vec<PathBuf>> {
    rotate_sparing(dir, keep, None)
}

/// `rotate`, but `spare` (a backup file name) is never deleted and counts
/// toward `keep`. Names sort by their stamp, so a backup written after the
/// clock stepped back would otherwise sort oldest and be removed at once.
fn rotate_sparing(dir: &Path, keep: usize, spare: Option<&str>) -> Result<Vec<PathBuf>> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .with_context(|| format!("list {}", dir.display()))?
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    let mut keep = keep;
    if let Some(spare) = spare
        && let Some(index) = names.iter().position(|name| name == spare)
    {
        names.swap_remove(index);
        keep = keep.saturating_sub(1);
    }
    let mut removed = Vec::new();
    for name in rotation_victims(&names, keep) {
        let path = dir.join(&name);
        match std::fs::remove_file(&path) {
            Ok(()) => removed.push(path),
            Err(error) => {
                tracing::debug!(%error, path = %path.display(), "could not remove old state backup")
            }
        }
    }
    Ok(removed)
}

/// Write a verified copy of the database behind `conn` (schema `from_version`)
/// next to `db_file`, then rotate. Returns the backup path. An existing backup
/// with the same stamp and version is reused rather than overwritten.
pub fn backup_before_migration(
    conn: &Connection,
    db_file: &Path,
    from_version: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<PathBuf> {
    backup_before_migration_with_housekeeping(
        conn,
        db_file,
        from_version,
        now,
        |conn, temporary| {
            #[cfg(test)]
            if FAIL_WRITES.get() {
                std::fs::write(temporary, b"partial output")?;
                anyhow::bail!("injected backup write failure");
            }
            conn.backup("main", temporary, rusqlite::backup::NO_PROGRESS)
                .with_context(|| format!("write backup {}", temporary.display()))?;
            Ok(())
        },
        |path: &Path| std::fs::remove_dir_all(path),
        |dir: &Path, keep: usize, spare: Option<&str>| rotate_sparing(dir, keep, spare).map(|_| ()),
    )
}

#[cfg(test)]
fn backup_before_migration_with(
    conn: &Connection,
    db_file: &Path,
    from_version: i64,
    now: chrono::DateTime<chrono::Utc>,
    write: impl FnOnce(&Connection, &Path) -> Result<()>,
) -> Result<PathBuf> {
    backup_before_migration_with_housekeeping(
        conn,
        db_file,
        from_version,
        now,
        write,
        |path: &Path| std::fs::remove_dir_all(path),
        |dir: &Path, keep: usize, spare: Option<&str>| rotate_sparing(dir, keep, spare).map(|_| ()),
    )
}

fn backup_before_migration_with_housekeeping(
    conn: &Connection,
    db_file: &Path,
    from_version: i64,
    now: chrono::DateTime<chrono::Utc>,
    write: impl FnOnce(&Connection, &Path) -> Result<()>,
    cleanup: impl Fn(&Path) -> std::io::Result<()>,
    rotate: impl Fn(&Path, usize, Option<&str>) -> Result<()>,
) -> Result<PathBuf> {
    let dir = db_file
        .parent()
        .ok_or_else(|| anyhow::anyhow!("database {} has no parent directory", db_file.display()))?;
    let stamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    let dest = dir.join(backup_file_name(&stamp, from_version));
    if dest.exists() {
        if verify(&dest, from_version).is_ok() {
            return Ok(dest);
        }
        std::fs::remove_file(&dest)
            .with_context(|| format!("remove invalid existing backup {}", dest.display()))?;
    }
    let temporary_dir = temporary_backup_dir(dir, &stamp, from_version)?;
    let temporary = temporary_dir.join("backup.db");
    let result = (|| {
        write(conn, &temporary)?;
        crate::fsperm::restrict_to_owner(&temporary)
            .with_context(|| format!("restrict backup {} to its owner", temporary.display()))?;
        verify(&temporary, from_version)?;
        std::fs::rename(&temporary, &dest)
            .with_context(|| format!("publish verified backup {}", dest.display()))?;
        Ok(())
    })();
    if let Err(error) = result {
        if let Err(cleanup_error) = std::fs::remove_file(&temporary)
            && cleanup_error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(%cleanup_error, path = %temporary.display(), "could not remove a failed database backup");
        }
        if let Err(cleanup_error) = std::fs::remove_dir_all(&temporary_dir) {
            tracing::debug!(%cleanup_error, path = %temporary_dir.display(), "could not remove a failed database backup directory");
        }
        return Err(error);
    }
    // The verified backup is published: housekeeping failures below must not
    // turn it into a reported "could not back up".
    if let Err(cleanup_error) = cleanup(&temporary_dir) {
        tracing::warn!(%cleanup_error, path = %temporary_dir.display(), "could not remove a temporary database backup directory");
    }
    let dest_name = backup_file_name(&stamp, from_version);
    if let Err(error) = rotate(dir, KEEP, Some(&dest_name)) {
        tracing::warn!(%error, "could not rotate old state database backups");
    }
    Ok(dest)
}

fn temporary_backup_dir(dir: &Path, stamp: &str, from_version: i64) -> Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..16 {
        let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(
            ".{PREFIX}{stamp}-v{from_version}-{}-{nonce}.tmp",
            std::process::id()
        ));
        match crate::fsperm::create_owner_only_dir_exclusive(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("create temporary backup directory {}", path.display())
                });
            }
        }
    }
    anyhow::bail!(
        "could not allocate a unique temporary backup directory in {}",
        dir.display()
    )
}

fn verify(dest: &Path, expected_version: i64) -> Result<()> {
    let copy = Connection::open_with_flags(dest, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open backup {}", dest.display()))?;
    let check: String = copy.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if check != "ok" {
        anyhow::bail!("backup {} failed quick_check: {check}", dest.display());
    }
    let actual: i64 = copy.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if actual != expected_version {
        anyhow::bail!(
            "backup {} has user_version {actual}, expected {expected_version}",
            dest.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn names(stamps: &[&str]) -> Vec<String> {
        stamps.iter().map(|s| backup_file_name(s, 80)).collect()
    }

    #[test]
    fn rotation_keeps_the_newest_and_ignores_other_files() {
        let mut all = names(&[
            "20261101T000000Z",
            "20261103T000000Z",
            "20261102T000000Z",
            "20261105T000000Z",
            "20261104T000000Z",
        ]);
        all.push("thegn.db".into());
        all.push("thegn.db-wal".into());
        let victims = rotation_victims(&all, 3);
        assert_eq!(victims, names(&["20261101T000000Z", "20261102T000000Z"]));
        assert!(rotation_victims(&names(&["20261101T000000Z"]), 3).is_empty());
    }

    #[test]
    fn backup_is_verified_named_and_rotated_to_three() {
        let dir = tempfile::tempdir().unwrap();
        let db_file = dir.path().join("thegn.db");
        let conn = Connection::open(&db_file).unwrap();
        conn.execute_batch(
            "CREATE TABLE t(x); INSERT INTO t VALUES (7); PRAGMA user_version = 41;",
        )
        .unwrap();
        let mut last = PathBuf::new();
        for day in 1..=5u32 {
            let now = chrono::Utc
                .with_ymd_and_hms(2026, 11, day, 12, 0, 0)
                .unwrap();
            last = backup_before_migration(&conn, &db_file, 41, now).unwrap();
        }
        let mut present: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| is_backup_name(n))
            .collect();
        present.sort();
        assert_eq!(present.len(), KEEP);
        assert_eq!(
            present.last().unwrap(),
            &backup_file_name("20261105T120000Z", 41)
        );
        let copy = Connection::open(&last).unwrap();
        let (x, version): (i64, i64) = (
            copy.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap(),
            copy.query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap(),
        );
        assert_eq!((x, version), (7, 41));
    }

    #[test]
    fn backup_preserves_path_for_utf16le_databases() {
        let dir = tempfile::tempdir().unwrap();
        let db_file = dir.path().join("thegn.db");
        let conn = Connection::open(&db_file).unwrap();
        conn.execute_batch(
            "PRAGMA encoding = 'UTF-16le';
             CREATE TABLE t(x);
             INSERT INTO t VALUES (53);
             PRAGMA user_version = 7;",
        )
        .unwrap();
        let encoding: String = conn
            .query_row("PRAGMA encoding", [], |row| row.get(0))
            .unwrap();
        assert_eq!(encoding, "UTF-16le");
        let now = chrono::Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();

        let backup = backup_before_migration(&conn, &db_file, 7, now).unwrap();

        assert_eq!(
            backup,
            dir.path().join(backup_file_name("20261101T000000Z", 7))
        );
        assert!(backup.is_file());
        let copy = Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
        assert_eq!(
            copy.query_row("SELECT x FROM t", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            53
        );
        assert_eq!(
            copy.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            7
        );
    }

    #[test]
    fn same_second_backup_is_reused_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let db_file = dir.path().join("thegn.db");
        let conn = Connection::open(&db_file).unwrap();
        conn.execute_batch("CREATE TABLE t(x); PRAGMA user_version = 3;")
            .unwrap();
        let now = chrono::Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
        let first = backup_before_migration(&conn, &db_file, 3, now).unwrap();
        let second = backup_before_migration(&conn, &db_file, 3, now).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn invalid_same_second_backup_is_replaced_by_a_verified_copy() {
        let dir = tempfile::tempdir().unwrap();
        let db_file = dir.path().join("thegn.db");
        let conn = Connection::open(&db_file).unwrap();
        conn.execute_batch(
            "CREATE TABLE t(x); INSERT INTO t VALUES (19); PRAGMA user_version = 3;",
        )
        .unwrap();
        let now = chrono::Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
        let destination = dir.path().join(backup_file_name("20261101T000000Z", 3));
        std::fs::write(&destination, b"incomplete backup").unwrap();

        let backup = backup_before_migration(&conn, &db_file, 3, now).unwrap();
        assert_eq!(backup, destination);
        verify(&backup, 3).unwrap();
        let copy = Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
        assert_eq!(
            copy.query_row("SELECT x FROM t", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            19
        );
    }

    #[test]
    fn failed_backup_write_is_cleaned_before_a_restorable_retry() {
        let dir = tempfile::tempdir().unwrap();
        let db_file = dir.path().join("thegn.db");
        let conn = Connection::open(&db_file).unwrap();
        conn.execute_batch(
            "CREATE TABLE t(x); INSERT INTO t VALUES (23); PRAGMA user_version = 3;",
        )
        .unwrap();
        let now = chrono::Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();

        let error = backup_before_migration_with(&conn, &db_file, 3, now, |_, temporary| {
            std::fs::write(temporary, b"partial output")?;
            anyhow::bail!("injected backup write failure")
        })
        .unwrap_err();
        assert!(error.to_string().contains("injected backup write failure"));
        let published = dir.path().join(backup_file_name("20261101T000000Z", 3));
        assert!(
            !published.exists(),
            "failed output must not get the final name"
        );

        let backup = backup_before_migration(&conn, &db_file, 3, now).unwrap();
        verify(&backup, 3).unwrap();
        let copy = Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
        assert_eq!(
            copy.query_row("SELECT x FROM t", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            23
        );
    }

    #[test]
    fn published_backup_removes_nonempty_temporary_directory() {
        let dir = tempfile::tempdir().unwrap();
        let db_file = dir.path().join("thegn.db");
        let conn = Connection::open(&db_file).unwrap();
        conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (6); PRAGMA user_version = 6;")
            .unwrap();
        let now = chrono::Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
        let backup = backup_before_migration_with(&conn, &db_file, 6, now, |conn, temporary| {
            // A stray sibling keeps the temporary directory non-empty.
            std::fs::write(temporary.with_file_name("stray"), b"x")?;
            let text = temporary.to_str().unwrap();
            conn.execute("VACUUM INTO ?1", [text])?;
            Ok(())
        })
        .expect("a published, verified backup must be reported as written");
        verify(&backup, 6).unwrap();
        let leftovers = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.unwrap().file_name().into_string().ok())
            .filter(|n| n.ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0, "the temporary directory is still removed");
    }

    #[test]
    fn backup_written_after_a_clock_step_back_survives_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let db_file = dir.path().join("thegn.db");
        let conn = Connection::open(&db_file).unwrap();
        conn.execute_batch("CREATE TABLE t(x); PRAGMA user_version = 4;")
            .unwrap();
        // Backups stamped by a clock that ran ahead (or a later restore of the
        // directory) sort after anything written once the clock is corrected.
        for day in 1..=KEEP as u32 {
            let ahead = chrono::Utc.with_ymd_and_hms(2030, 1, day, 0, 0, 0).unwrap();
            backup_before_migration(&conn, &db_file, 4, ahead).unwrap();
        }
        let now = chrono::Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
        let backup = backup_before_migration(&conn, &db_file, 4, now).unwrap();
        assert!(
            backup.exists(),
            "the backup just written must not be rotated away"
        );
        verify(&backup, 4).unwrap();
        let mut present = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.unwrap().file_name().into_string().ok())
            .filter(|n| is_backup_name(n))
            .collect::<Vec<_>>();
        present.sort();
        assert_eq!(
            present,
            vec!["20261101T000000Z", "20300102T000000Z", "20300103T000000Z",]
                .into_iter()
                .map(|stamp| backup_file_name(stamp, 4))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn published_backup_is_returned_when_cleanup_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db_file = dir.path().join("thegn.db");
        let conn = Connection::open(&db_file).unwrap();
        conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (6); PRAGMA user_version = 6;")
            .unwrap();
        let now = chrono::Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
        let backup = backup_before_migration_with_housekeeping(
            &conn,
            &db_file,
            6,
            now,
            |conn, temporary| {
                let text = temporary.to_str().unwrap();
                conn.execute("VACUUM INTO ?1", [text])?;
                Ok(())
            },
            |_| Err(std::io::Error::other("injected cleanup failure")),
            |dir, keep, spare| rotate_sparing(dir, keep, spare).map(|_| ()),
        )
        .unwrap();
        verify(&backup, 6).unwrap();
        let copy = Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
        assert_eq!(
            copy.query_row("SELECT x FROM t", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            6
        );
    }

    #[test]
    fn published_backup_is_returned_when_rotation_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db_file = dir.path().join("thegn.db");
        let conn = Connection::open(&db_file).unwrap();
        conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (6); PRAGMA user_version = 6;")
            .unwrap();
        let now = chrono::Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
        let backup = backup_before_migration_with_housekeeping(
            &conn,
            &db_file,
            6,
            now,
            |conn, temporary| {
                let text = temporary.to_str().unwrap();
                conn.execute("VACUUM INTO ?1", [text])?;
                Ok(())
            },
            |path: &Path| std::fs::remove_dir_all(path),
            |_, _, _| anyhow::bail!("injected rotation failure"),
        )
        .unwrap();
        verify(&backup, 6).unwrap();
        let copy = Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
        assert_eq!(
            copy.query_row("SELECT x FROM t", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            6
        );
    }
}
