#![expect(
    clippy::disallowed_methods,
    reason = "process integration tests invoke and reap isolated CLI children"
)]

use std::process::Command;

fn isolated_command(state_home: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("THEGN_") {
            command.env_remove(key);
        }
    }
    command
        .env("XDG_STATE_HOME", state_home)
        .env("THEGN_NO_MIGRATE", "1");
    command
}

#[test]
fn tidy_empty_preview_does_not_create_a_database_or_sidecars() {
    let temp = tempfile::tempdir().unwrap();
    let state_home = temp.path().join("state-home");
    let output = isolated_command(&state_home)
        .args(["db", "tidy", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "thegn db tidy failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["applied"], false);
    assert_eq!(report["worktrees"], serde_json::json!([]));
    assert_eq!(report["backups"], serde_json::json!([]));
    let state_dir = state_home.join("thegn");
    assert!(!state_dir.join("thegn.db").exists());
    assert!(!state_dir.join("thegn.db-wal").exists());
    assert!(!state_dir.join("thegn.db-shm").exists());
}

#[test]
fn tidy_preview_preserves_rows_that_startup_pruning_would_remove() {
    let temp = tempfile::tempdir().unwrap();
    let state_home = temp.path().join("state-home");
    let db_path = state_home.join("thegn/thegn.db");
    drop(thegn_core::db::Db::open_at(&db_path).unwrap());
    let writer = rusqlite::Connection::open(&db_path).unwrap();
    writer
        .execute(
            "INSERT INTO notifications(kind, issue_id, message, created_at_ms, read, worktree_path)
             VALUES('fixture', 'fixture', 'old read row', 1, 1, '')",
            [],
        )
        .unwrap();
    drop(writer);

    let output = isolated_command(&state_home)
        .args(["db", "tidy", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "thegn db tidy failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reader = rusqlite::Connection::open(&db_path).unwrap();
    let rows: i64 = reader
        .query_row(
            "SELECT count(*) FROM notifications WHERE issue_id='fixture'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1, "preview ran startup pruning");
}

#[test]
fn tidy_json_previews_from_immutable_snapshot_when_wal_has_no_shm() {
    let temp = tempfile::tempdir().unwrap();
    let state_home = temp.path().join("state-home");
    let db_path = state_home.join("thegn/thegn.db");
    drop(thegn_core::db::Db::open_at(&db_path).unwrap());
    let writer = rusqlite::Connection::open(&db_path).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(writer);
    let shm_path = db_path.with_extension("db-shm");
    if shm_path.exists() {
        std::fs::remove_file(&shm_path).unwrap();
    }
    std::fs::write(db_path.with_extension("db-wal"), b"non-empty WAL").unwrap();

    let output = isolated_command(&state_home)
        .args(["db", "tidy", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "thegn db tidy failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["applied"], false);
    assert_eq!(report["worktrees"], serde_json::json!([]));
    assert!(!shm_path.exists(), "immutable preview creates no SHM file");
}

#[cfg(unix)]
#[test]
fn tidy_json_keeps_native_backup_names_and_newest_subsecond_copy() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::time::{Duration, SystemTime};

    let temp = tempfile::tempdir().unwrap();
    let state_home = temp.path().join("state-home");
    let state_dir = state_home.join("thegn");
    std::fs::create_dir_all(&state_dir).unwrap();
    let old_name = OsString::from_vec(b"thegn.db.pre-migrate-\xff.bak".to_vec());
    let newer_name = OsString::from("thegn.db.pre-migrate-\u{fffd}.bak");
    assert_eq!(old_name.to_string_lossy(), newer_name.to_string_lossy());
    let old_path = state_dir.join(old_name);
    let newer_path = state_dir.join(newer_name);
    std::fs::write(&old_path, b"old").unwrap();
    std::fs::write(&newer_path, b"newer").unwrap();
    let same_second = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for (path, nanos) in [(&old_path, 100), (&newer_path, 200)] {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(
            same_second + Duration::from_nanos(nanos),
        ))
        .unwrap();
    }

    let output = isolated_command(&state_home)
        .args(["db", "tidy", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["backups"].as_array().unwrap().len(), 1);
    assert_eq!(report["backups"][0]["bytes"], 3);
    assert_eq!(report["backups"][0]["name"], "thegn.db.pre-migrate-�.bak");
}

#[cfg(unix)]
#[test]
fn tidy_json_refuses_immutable_snapshot_without_worktree_schema() {
    let temp = tempfile::tempdir().unwrap();
    let state_home = temp.path().join("state-home");
    let db_path = state_home.join("thegn/thegn.db");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let writer = rusqlite::Connection::open(&db_path).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE checkpointed(value TEXT);
             PRAGMA wal_checkpoint(TRUNCATE);
             CREATE TABLE worktrees(worktree TEXT, repo_path TEXT, location TEXT);",
        )
        .unwrap();
    let wal_path = db_path.with_extension("db-wal");
    assert!(std::fs::metadata(&wal_path).unwrap().len() > 0);
    let shm_path = db_path.with_extension("db-shm");
    if shm_path.exists() {
        std::fs::remove_file(&shm_path).unwrap();
    }

    let output = isolated_command(&state_home)
        .args(["db", "tidy", "--json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("checkpointed state database has no worktree schema"),
        "{stderr}"
    );
    assert!(stderr.contains("open thegn once to recover"), "{stderr}");
    assert!(!shm_path.exists(), "refusal does not create an SHM file");
    drop(writer);
}

#[cfg(unix)]
#[test]
fn config_edit_refuses_non_utf8_path_before_seeding_or_editor_launch() {
    use std::os::unix::ffi::OsStrExt;

    let temp = tempfile::tempdir().unwrap();
    let state_home = temp.path().join("state-home");
    let config_path = temp
        .path()
        .join(std::ffi::OsStr::from_bytes(b"config-\xff.toml"));
    let editor_marker = temp.path().join("editor-launched");
    let editor_stub = temp.path().join("stub-editor.sh");
    std::fs::write(
        &editor_stub,
        format!("#!/bin/sh\ntouch '{}'\n", editor_marker.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&editor_stub, std::fs::Permissions::from_mode(0o700)).unwrap();

    let output = isolated_command(&state_home)
        .arg("--config")
        .arg(&config_path)
        .args(["config", "edit"])
        .env("VISUAL", &editor_stub)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("config path"), "{stderr}");
    assert!(stderr.contains("not valid UTF-8"), "{stderr}");
    assert!(!config_path.exists(), "refused config was not seeded");
    assert!(!editor_marker.exists(), "editor was not launched");
}

#[test]

fn vacuum_preview_preserves_expired_rows_that_writable_startup_would_prune() {
    let temp = tempfile::tempdir().unwrap();
    let state_home = temp.path().join("state-home");
    let db_path = state_home.join("thegn/thegn.db");
    drop(thegn_core::db::Db::open_at(&db_path).unwrap());
    let writer = rusqlite::Connection::open(&db_path).unwrap();
    writer
        .execute(
            "INSERT INTO notifications(kind, issue_id, message, created_at_ms, read, worktree_path)
             VALUES('fixture', 'vacuum-preview', 'old read row', 1, 1, '')",
            [],
        )
        .unwrap();
    drop(writer);

    let output = isolated_command(&state_home)
        .args(["db", "vacuum", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "thegn db vacuum preview failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reader = rusqlite::Connection::open(&db_path).unwrap();
    let rows: i64 = reader
        .query_row(
            "SELECT count(*) FROM notifications WHERE issue_id='vacuum-preview'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1, "vacuum preview ran writable startup pruning");
}

#[test]
fn vacuum_reports_startup_pruned_notifications_once() {
    let temp = tempfile::tempdir().unwrap();
    let state_home = temp.path().join("state-home");
    let db_path = state_home.join("thegn/thegn.db");
    drop(thegn_core::db::Db::open_at(&db_path).unwrap());
    let writer = rusqlite::Connection::open(&db_path).unwrap();
    writer
        .execute(
            "INSERT INTO notifications(kind, issue_id, message, created_at_ms, read, worktree_path)
             VALUES('fixture', 'vacuum-startup', 'old read row', 1, 1, '')",
            [],
        )
        .unwrap();
    drop(writer);

    let output = isolated_command(&state_home)
        .args(["db", "vacuum", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "thegn db vacuum failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["pruned_notifications"], 1);
    let reader = rusqlite::Connection::open(&db_path).unwrap();
    let rows: i64 = reader
        .query_row(
            "SELECT count(*) FROM notifications WHERE issue_id='vacuum-startup'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn vacuum_reports_skipped_startup_prune_notifications_once() {
    use std::process::Stdio;
    use std::time::Duration;

    let temp = tempfile::tempdir().unwrap();
    let state_home = temp.path().join("state-home");
    let db_path = state_home.join("thegn/thegn.db");
    drop(thegn_core::db::Db::open_at(&db_path).unwrap());
    let writer = rusqlite::Connection::open(&db_path).unwrap();
    writer
        .execute(
            "INSERT INTO notifications(kind, issue_id, message, created_at_ms, read, worktree_path)
             VALUES('fixture', 'vacuum-skipped', 'old read row', 1, 1, '')",
            [],
        )
        .unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();

    let child = isolated_command(&state_home)
        .args(["db", "vacuum", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Hold the write lock across the child's startup prune, then release it
    // before the manual vacuum's busy timeout so the manual prune deletes the
    // row itself. The report must count that deletion once.
    std::thread::sleep(Duration::from_millis(1500));
    writer.execute_batch("ROLLBACK").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "thegn db vacuum failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["pruned_notifications"], 1);
    let reader = rusqlite::Connection::open(&db_path).unwrap();
    let rows: i64 = reader
        .query_row(
            "SELECT count(*) FROM notifications WHERE issue_id='vacuum-skipped'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn tidy_apply_waiting_on_maintenance_lease_leaves_state_unchanged() {
    use std::time::Duration;

    let temp = tempfile::tempdir().unwrap();
    let state_home = temp.path().join("state-home");
    let state_dir = state_home.join("thegn");
    std::fs::create_dir_all(state_dir.join("locks")).unwrap();
    let db_path = state_dir.join("thegn.db");
    let db = thegn_core::db::Db::open_at(&db_path).unwrap();
    let missing = temp
        .path()
        .join("gone/worktree")
        .to_string_lossy()
        .into_owned();
    drop(db);
    let writer = rusqlite::Connection::open(&db_path).unwrap();
    writer
        .execute(
            "INSERT INTO worktrees(worktree, repo_path) VALUES(?1, '')",
            [&missing],
        )
        .unwrap();
    drop(writer);
    let backup = state_dir.join("thegn.db.pre-migrate-old.bak");
    std::fs::write(&backup, b"old backup").unwrap();
    let newest_backup = state_dir.join("thegn.db.pre-migrate-newest.bak");
    std::fs::write(&newest_backup, b"newest backup").unwrap();
    for (path, seconds) in [(&backup, 1_700_000_000), (&newest_backup, 1_700_000_001)] {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)),
        )
        .unwrap();
    }

    let lock_path = state_dir.join("locks/db-maintain.lock");
    let holder = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&lock_path)
        .unwrap();
    holder.lock().unwrap();
    let mut child = isolated_command(&state_home)
        .args(["db", "tidy", "--apply", "--json"])
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(750));
    let still_waiting = child.try_wait().unwrap().is_none();
    let reader = rusqlite::Connection::open(&db_path).unwrap();
    let rows: i64 = reader
        .query_row(
            "SELECT count(*) FROM worktrees WHERE worktree=?1",
            [&missing],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1);
    assert!(backup.exists());
    assert!(newest_backup.exists());
    if still_waiting {
        child.kill().unwrap();
    }
    child.wait().unwrap();
    assert!(still_waiting, "apply ignored the held lease");
}
