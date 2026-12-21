#[test]
fn pr_file_viewed_round_trips_and_is_scoped_by_worktree_and_pr() {
    let db = crate::db::Db::open_memory().expect("open in-memory state DB");

    db.put_pr_file_viewed("/worktrees/one", 17, "src/lib.rs")
        .expect("mark first file viewed");
    db.put_pr_file_viewed("/worktrees/one", 17, "src/lib.rs")
        .expect("upsert first file viewed");
    db.put_pr_file_viewed("/worktrees/one", 17, "src/main.rs")
        .expect("mark second file viewed");
    db.put_pr_file_viewed("/worktrees/two", 17, "src/other.rs")
        .expect("mark file in another worktree");
    db.put_pr_file_viewed("/worktrees/one", 18, "src/different.rs")
        .expect("mark file in another PR");

    assert_eq!(
        db.get_pr_files_viewed("/worktrees/one", 17)
            .expect("read viewed files"),
        vec!["src/lib.rs", "src/main.rs"]
    );
    assert_eq!(
        db.get_pr_files_viewed("/worktrees/two", 17)
            .expect("read other worktree"),
        vec!["src/other.rs"]
    );
    assert_eq!(
        db.get_pr_files_viewed("/worktrees/one", 18)
            .expect("read other PR"),
        vec!["src/different.rs"]
    );

    db.clear_pr_file_viewed("/worktrees/one", 17, Some("src/lib.rs"))
        .expect("clear one file");
    assert_eq!(
        db.get_pr_files_viewed("/worktrees/one", 17)
            .expect("read after clearing one file"),
        vec!["src/main.rs"]
    );
    db.clear_pr_file_viewed("/worktrees/one", 17, None)
        .expect("clear PR state");
    assert!(
        db.get_pr_files_viewed("/worktrees/one", 17)
            .expect("read after clearing PR")
            .is_empty()
    );
    assert_eq!(
        db.get_pr_files_viewed("/worktrees/two", 17)
            .expect("other worktree remains after clearing PR"),
        vec!["src/other.rs"]
    );
    assert_eq!(
        db.get_pr_files_viewed("/worktrees/one", 18)
            .expect("other PR remains after clearing PR"),
        vec!["src/different.rs"]
    );
}

#[test]
fn v124_file_database_migrates_pr_file_views_and_preserves_existing_rows() {
    let temp = tempfile::tempdir().expect("create temp directory");
    let path = temp.path().join("state.sqlite");
    {
        let db = crate::db::Db::open_at(&path).expect("create current state DB");
        db.conn()
            .execute_batch(
                "CREATE TABLE preserved_state(value TEXT NOT NULL);
                 INSERT INTO preserved_state(value) VALUES ('kept');
                 DROP TABLE pr_file_views;
                 PRAGMA user_version=124;",
            )
            .expect("prepare a v124 database");
    }

    let db = crate::db::Db::open_at(&path).expect("upgrade v124 state DB");
    let version: i64 = db
        .conn()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read upgraded schema version");
    let preserved: String = db
        .conn()
        .query_row("SELECT value FROM preserved_state", [], |row| row.get(0))
        .expect("read existing row");

    assert_eq!(version, crate::db::SCHEMA_VERSION);
    assert_eq!(preserved, "kept");
    assert!(
        db.get_pr_files_viewed("/worktrees/one", 17)
            .expect("read new viewed-state table")
            .is_empty()
    );
}

#[test]
fn current_schema_open_rejects_incompatible_pr_file_views_key() {
    let temp = tempfile::tempdir().expect("create temp directory");
    let path = temp.path().join("state.sqlite");
    drop(crate::db::Db::open_at(&path).expect("create current state DB"));
    {
        let conn = rusqlite::Connection::open(&path).expect("open state DB directly");
        conn.execute_batch(
            "DROP TABLE pr_file_views;
             CREATE TABLE pr_file_views (
               worktree TEXT NOT NULL,
               pr_number INTEGER NOT NULL,
               file_path TEXT NOT NULL,
               viewed_at INTEGER NOT NULL,
               PRIMARY KEY (worktree, pr_number)
             );",
        )
        .expect("install malformed current-schema table");
    }

    assert!(
        crate::db::Db::open_at(&path).is_err(),
        "a current-schema database with the wrong composite key must be refused"
    );
}

#[test]
fn additive_pr_file_views_migration_creates_empty_table() {
    let db = crate::db::Db::open_memory().expect("open in-memory state DB");
    db.conn()
        .execute_batch("DROP TABLE pr_file_views")
        .expect("remove the migrated table");

    crate::db_migrate::additive_schema(db.conn()).expect("apply additive schema");

    let count: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM pr_file_views", [], |row| row.get(0))
        .expect("query newly migrated table");
    assert_eq!(count, 0);
}
