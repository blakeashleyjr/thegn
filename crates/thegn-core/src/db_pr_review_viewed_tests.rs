#[test]
fn pr_file_viewed_round_trips_and_is_scoped_by_worktree_and_pr() {
    let db = crate::db::Db::open_memory().expect("open in-memory state DB");

    db.put_pr_file_viewed("/worktrees/one", 17, "src/lib.rs")
        .expect("mark first file viewed");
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
    assert!(db
        .get_pr_files_viewed("/worktrees/one", 17)
        .expect("read after clearing PR")
        .is_empty());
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
