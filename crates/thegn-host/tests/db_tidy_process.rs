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
