use super::*;
// Relocated domain methods now live behind store-seam traits (`db_*.rs`).
use crate::store::{
    AccountStore, CacheStore, NotificationStore, PoolStore, SemanticStore, WorkspaceStore,
    WorktreeAuxStore,
};
use rusqlite::params;

#[test]
fn peer_connection_shares_the_in_memory_state_store() {
    let db = Db::open_memory().unwrap();
    db.set_ui_state("parity_degraded", "/wt/p", "x").unwrap();

    let peer = db.open_peer().unwrap();

    assert_eq!(
        peer.get_ui_state("parity_degraded", "/wt/p").unwrap(),
        Some("x".into())
    );
}

#[test]
fn read_only_handle_yields_a_read_only_peer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("read-only-peer.db");
    let writer = Db::open_at(&path).unwrap();
    let reader = Db::open_read_only_wal_at(&path).unwrap().unwrap();

    let peer = reader.open_peer().unwrap();
    let error = peer
        .conn()
        .execute("CREATE TABLE peer_must_not_write(value TEXT)", [])
        .expect_err("a peer of a read-only handle must not gain write access");
    assert!(
        matches!(
            error,
            rusqlite::Error::SqliteFailure(code, _)
                if code.code == rusqlite::ErrorCode::ReadOnly
        ),
        "expected a read-only refusal, got {error}"
    );
    drop(writer);
}

#[test]
fn immutable_read_only_handle_keeps_an_immutable_peer_without_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("immutable-peer.db");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE marker(value TEXT NOT NULL);
             INSERT INTO marker(value) VALUES ('checkpointed');
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    drop(writer);
    let wal = wal_sidecar(&path);
    let shm = shm_sidecar(&path);
    for sidecar in [&wal, &shm] {
        if sidecar.exists() {
            std::fs::remove_file(sidecar).unwrap();
        }
    }

    let reader = Db::open_read_only_at(&path).unwrap().unwrap();
    let peer = reader.open_peer().unwrap();
    assert!(peer.conn().is_readonly("main").unwrap());
    assert!(
        !wal.exists(),
        "immutable peer must not create a WAL sidecar"
    );
    assert!(
        !shm.exists(),
        "immutable peer must not create a SHM sidecar"
    );
    let error = peer
        .conn()
        .execute("CREATE TABLE peer_must_not_write(value TEXT)", [])
        .expect_err("a peer of an immutable read-only handle must not gain write access");
    assert!(
        matches!(
            error,
            rusqlite::Error::SqliteFailure(code, _)
                if code.code == rusqlite::ErrorCode::ReadOnly
        ),
        "expected a read-only refusal, got {error}"
    );
    assert!(
        !wal.exists(),
        "immutable peer must not create a WAL sidecar"
    );
    assert!(
        !shm.exists(),
        "immutable peer must not create a SHM sidecar"
    );
    drop(peer);
    drop(reader);
}

#[test]
fn current_version_open_rejects_lanes_without_attempt_uniqueness() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing-lane-key.db");
    drop(Db::open_at(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys=OFF;
         DROP TABLE lanes;
         CREATE TABLE lanes (
           id INTEGER PRIMARY KEY AUTOINCREMENT, queue TEXT NOT NULL, issue TEXT NOT NULL,
           model TEXT, reviewer TEXT, base TEXT, worktree TEXT, branch TEXT,
           state TEXT NOT NULL CHECK(state IN ('queued','running','done','failed','rejected','interrupted')),
           dispatch_id INTEGER, pgid INTEGER, started_ms INTEGER, ended_ms INTEGER,
           attempt INTEGER NOT NULL DEFAULT 0 CHECK(attempt >= 0), brief_path TEXT,
           priority INTEGER NOT NULL DEFAULT 0, created_ms INTEGER NOT NULL
         );
         CREATE INDEX idx_lanes_queue_state_priority ON lanes(queue, state, priority DESC, id ASC);",
    )
    .unwrap();
    drop(conn);
    let error = match Db::open_at(&path) {
        Ok(_) => panic!("current schema without lane attempt key must be refused"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("UNIQUE(queue, issue, attempt)"));
}

#[test]
fn v124_upgrade_rejects_lanes_without_attempt_uniqueness() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing-lane-key-v124.db");
    drop(Db::open_at(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys=OFF;
         DROP TABLE lanes;
         CREATE TABLE lanes (
           id INTEGER PRIMARY KEY AUTOINCREMENT, queue TEXT NOT NULL, issue TEXT NOT NULL,
           model TEXT, reviewer TEXT, base TEXT, worktree TEXT, branch TEXT,
           state TEXT NOT NULL CHECK(state IN ('queued','running','done','failed','rejected','interrupted')),
           dispatch_id INTEGER, pgid INTEGER, started_ms INTEGER, ended_ms INTEGER,
           attempt INTEGER NOT NULL DEFAULT 0 CHECK(attempt >= 0), brief_path TEXT,
           priority INTEGER NOT NULL DEFAULT 0, created_ms INTEGER NOT NULL
         );
         CREATE INDEX idx_lanes_queue_state_priority ON lanes(queue, state, priority DESC, id ASC);
         PRAGMA user_version=124;",
    )
    .unwrap();
    drop(conn);
    let error = match Db::open_at(&path) {
        Ok(_) => panic!("v124 upgrade without lane attempt key must be refused"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("UNIQUE(queue, issue, attempt)"));
}

/// A native-client dev build numbered its allow-topics / idempotency
/// migrations 142 and 143, so its database is stamped v143 with no model-proxy
/// ledger. The open must create the ledger (and so pass the v142/v143 schema
/// verification) instead of trusting the stamp.
#[test]
fn v143_stamp_without_model_proxy_ledger_gets_the_ledger_on_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native-client-v143.db");
    drop(Db::open_at(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys=OFF;
         DROP TABLE model_proxy_compat_links;
         DROP TABLE model_proxy_receipt_adjustments;
         DROP TABLE model_proxy_attempt_holds_v139;
         DROP TABLE model_proxy_scope_balances_v139;
         DROP TABLE model_proxy_scope_memberships;
         DROP TABLE model_proxy_scope_balances;
         DROP TABLE model_proxy_scope_allocations;
         DROP TABLE model_proxy_holds;
         DROP TABLE model_proxy_receipts;
         DROP TABLE model_proxy_attempts;
         DROP TABLE model_proxy_ledger_requests;
         PRAGMA user_version=143;",
    )
    .unwrap();
    assert!(!crate::db_model_proxy::ledger_tables_present(&conn).unwrap());
    drop(conn);

    drop(Db::open_at(&path).expect("a v143-stamped DB without the ledger opens"));
    let conn = rusqlite::Connection::open(&path).unwrap();
    assert!(crate::db_model_proxy::ledger_tables_present(&conn).unwrap());
    crate::db_model_proxy::verify_v142_schema(&conn).unwrap();
    crate::db_model_proxy::verify_v143_schema(&conn).unwrap();
    assert_eq!(stored_user_version(&path), SCHEMA_VERSION);
}

static BACKGROUND_WORKER_NAMES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn record_background_worker_name() {
    if let Some(name) = std::thread::current().name() {
        BACKGROUND_WORKER_NAMES
            .lock()
            .unwrap()
            .push(name.to_string());
    }
}

#[test]
fn semantic_sweep_enters_the_installed_background_worker_hook() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.db");
    set_background_worker_hook(record_background_worker_name);
    let _db = Db::open_at(&path).unwrap();

    spawn_semantic_sweep(path)
        .unwrap()
        .join()
        .expect("semantic sweep worker joins");

    assert!(
        BACKGROUND_WORKER_NAMES
            .lock()
            .unwrap()
            .iter()
            .any(|name| name == "thegn-sem-prune"),
        "the host hook must run on the named semantic prune thread"
    );
}

#[test]
fn semantic_sweep_should_start_only_when_enabled_and_a_database_was_opened() {
    let cases = [
        (false, None, false),
        (false, Some(std::path::Path::new("state.db")), false),
        (true, None, false),
        (true, Some(std::path::Path::new("state.db")), true),
    ];

    for (enabled, path, expected) in cases {
        assert_eq!(
            semantic_sweep_should_start(enabled, path),
            expected,
            "enabled={enabled}, path_present={}",
            path.is_some()
        );
    }
}

#[test]
fn semantic_sweep_is_not_enabled_by_default() {
    assert!(!SEMANTIC_SWEEP_ENABLED.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn semantic_sweep_pages_until_all_missing_file_rows_are_removed() {
    use crate::semantic::EntityKind;
    use crate::store::SemEntityRow;

    let db = Db::open_memory().unwrap();
    for index in 0..3 {
        db.upsert_entity(&SemEntityRow {
            id: format!("sweep-missing-{index}"),
            file: format!("/__thegn_missing_semantic_sweep_test__/file-{index}.rs"),
            name: format!("missing_{index}"),
            kind: EntityKind::Function,
            start_line: 1,
            end_line: 1,
            source_hash: "test".to_string(),
        })
        .unwrap();
    }

    assert_eq!(sweep_missing_semantic_files(&db, 1).unwrap(), 3);
    let remaining: i64 = db
        .conn()
        .query_row("SELECT count(*) FROM sem_entity", [], |row| row.get(0))
        .unwrap();
    assert_eq!(remaining, 0);
}

#[test]
fn semantic_sweep_returns_prune_errors_to_its_caller() {
    let db = Db::open_memory().unwrap();
    db.conn().execute("DROP TABLE sem_entity", []).unwrap();

    assert!(sweep_missing_semantic_files(&db, 1).is_err());
}

#[test]
fn remote_enqueue_compare_and_write_is_one_registry_transaction() {
    let db = Db::open_memory().unwrap();
    db.put_worktree(
        "repo-feature",
        "/repos/project",
        "/remote/feature",
        "feature",
        Some("provider-location-v1"),
        None,
    )
    .unwrap();

    assert!(
        !db.enqueue_merge_if_worktree_matches(
            "/remote/feature",
            "feature",
            "/repos/project",
            "provider-location-stale",
            "main",
        )
        .unwrap()
    );
    assert!(db.list_merge_queue().unwrap().is_empty());

    assert!(
        db.enqueue_merge_if_worktree_matches(
            "/remote/feature",
            "feature",
            "/repos/project",
            "provider-location-v1",
            "main",
        )
        .unwrap()
    );
    let rows = db.list_merge_queue().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].location, "provider-location-v1");
}

/// An EXISTING database (`observed > 0`) is the contended case the policy is for.
const UPGRADE: i64 = 62;

#[test]
fn migration_authority_is_fail_closed_for_clients_and_pins() {
    use crate::config::MigrationAuthority;

    assert_eq!(
        migration_refusal(
            MigrationAuthority::Controller,
            MigrationActor::Client,
            true,
            UPGRADE
        ),
        Some("ordinary CLI processes are not database migration controllers")
    );
    assert_eq!(
        migration_refusal(
            MigrationAuthority::Controller,
            MigrationActor::Controller,
            false,
            UPGRADE
        ),
        Some("this executable is not the configured migration executable")
    );
    assert_eq!(
        migration_refusal(
            MigrationAuthority::Disabled,
            MigrationActor::Controller,
            true,
            UPGRADE
        ),
        Some("automatic database migrations are disabled")
    );
    assert_eq!(
        migration_refusal(
            MigrationAuthority::Controller,
            MigrationActor::Controller,
            true,
            UPGRADE
        ),
        None
    );
    assert_eq!(
        migration_refusal(
            MigrationAuthority::Any,
            MigrationActor::Client,
            true,
            UPGRADE
        ),
        None
    );
}

#[test]
fn creating_a_fresh_database_is_not_advancing_one() {
    use crate::config::MigrationAuthority;

    // At user_version 0 there is nothing on disk for another process to hold a
    // stale view of, and no controller has been elected yet — so applying the
    // authority to bootstrap would make a fresh install unusable by every
    // ordinary CLI, and every isolated test that spawns one. A client may
    // create; only UPGRADES are contended.
    assert_eq!(
        migration_refusal(
            MigrationAuthority::Controller,
            MigrationActor::Client,
            true,
            0
        ),
        None
    );
    // Even a pin does not block bootstrap: the pin exists to elect one upgrader
    // among several, which is meaningless when there is nothing to upgrade.
    assert_eq!(
        migration_refusal(
            MigrationAuthority::Controller,
            MigrationActor::Client,
            false,
            0
        ),
        None
    );
    // `disabled` is the one authority that still means what it says.
    assert_eq!(
        migration_refusal(
            MigrationAuthority::Disabled,
            MigrationActor::Controller,
            true,
            0
        ),
        Some("automatic database migrations are disabled")
    );
}

const MIGRATION_POLICY_CHILD_CASE: &str = "THEGN_TEST_MIGRATION_POLICY_CHILD_CASE";
const MIGRATION_POLICY_CHILD_DONE: &str = "migration-policy-child.done";
const COMPATIBILITY_LEASE_CHILD: &str = "THEGN_TEST_COMPATIBILITY_LEASE_CHILD";
const COMPATIBILITY_LEASE_CHILD_DONE: &str = "compatibility-lease-child.done";

fn stored_user_version(path: &std::path::Path) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap()
}

/// Build a structurally current DB and then rewind only its version stamp. The
/// resulting file exercises a real migration without coupling this regression
/// to the historical shape of any one migration rung.
fn seed_stale_database(path: &std::path::Path) {
    let staging = path.with_extension("staging.db");
    drop(Db::open_at(&staging).unwrap());
    let conn = Connection::open(&staging).unwrap();
    conn.pragma_update(None, "user_version", SCHEMA_VERSION - 1)
        .unwrap();
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(conn);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::rename(staging, path).unwrap();
}

#[cfg(unix)]
#[test]
fn file_backed_migration_backs_up_through_a_non_utf8_path() {
    use std::os::unix::ffi::OsStrExt;

    let root = tempfile::tempdir().unwrap();
    let dir = root
        .path()
        .join(std::ffi::OsStr::from_bytes(b"state-\xff\xfe"));
    std::fs::create_dir(&dir).unwrap();
    assert!(dir.to_str().is_none(), "fixture must be non-UTF-8");
    let path = dir.join("thegn.db");
    seed_stale_database(&path);
    let seed = Connection::open(&path).unwrap();
    seed.execute_batch(
        "CREATE TABLE backup_probe(value TEXT);
         INSERT INTO backup_probe VALUES ('before-migration');",
    )
    .unwrap();
    seed.pragma_update(None, "user_version", SCHEMA_VERSION - 1)
        .unwrap();
    seed.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(seed);

    drop(Db::open_at(&path).unwrap());

    assert_eq!(stored_user_version(&path), SCHEMA_VERSION);
    let backup = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|candidate| {
            candidate
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(crate::db_backup::is_backup_name)
        })
        .expect("production migration must publish its pre-migration backup");
    let copy =
        Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(
        copy.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        SCHEMA_VERSION - 1
    );
    assert_eq!(
        copy.query_row("SELECT value FROM backup_probe", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "before-migration"
    );
}

/// Every schema object plus `user_version`, for before/after comparison.
fn stamped_schema(path: &std::path::Path) -> (i64, Vec<(String, String, Option<String>)>) {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare("SELECT type, name, sql FROM sqlite_schema ORDER BY type, name")
        .unwrap();
    let objects = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    (stored_user_version(path), objects)
}

/// A v1 database whose `workspaces` table the v3 step would drop, so any schema
/// change made before the refusal is visible.
fn seed_v1_database(path: &std::path::Path) {
    Connection::open(path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE workspaces(session_name TEXT PRIMARY KEY);
             INSERT INTO workspaces VALUES ('keep-me');
             PRAGMA user_version = 1;",
        )
        .unwrap();
}

#[test]
fn failed_backup_refuses_the_migration_and_leaves_the_schema_unchanged() {
    let _env = crate::testenv::EnvGuard::unset(&[crate::db_backup::MIGRATE_WITHOUT_BACKUP_ENV]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.db");
    seed_v1_database(&path);
    let before = stamped_schema(&path);

    let error = match crate::db_backup::with_failing_writer(|| Db::open_at(&path)) {
        Ok(_) => panic!("a failed backup must refuse the migration"),
        Err(error) => error,
    };

    assert!(
        error
            .downcast_ref::<crate::db_backup::MigrationBackupError>()
            .is_some(),
        "{error:#}"
    );
    let message = error.to_string();
    for expected in [
        path.to_str().unwrap(),
        "injected backup write failure",
        "Free disk space",
        "THEGN_MIGRATE_WITHOUT_BACKUP=1",
    ] {
        assert!(message.contains(expected), "missing {expected}: {message}");
    }
    assert_eq!(stamped_schema(&path), before);
    let row: String = Connection::open(&path)
        .unwrap()
        .query_row("SELECT session_name FROM workspaces", [], |row| row.get(0))
        .unwrap();
    assert_eq!(row, "keep-me");

    // Once the cause is fixed, the same database migrates normally.
    drop(Db::open_at(&path).unwrap());
    assert_eq!(stored_user_version(&path), SCHEMA_VERSION);
}

#[test]
fn override_migrates_without_a_backup_and_warns() {
    #[derive(Clone)]
    struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let _env =
        crate::testenv::EnvGuard::set(&[(crate::db_backup::MIGRATE_WITHOUT_BACKUP_ENV, "1")]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.db");
    seed_v1_database(&path);
    let capture = Capture(Default::default());
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();

    let opened = tracing::subscriber::with_default(subscriber, || {
        crate::db_backup::with_failing_writer(|| Db::open_at(&path))
    });

    drop(opened.unwrap());
    assert_eq!(stored_user_version(&path), SCHEMA_VERSION);
    let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("WARN"), "{log}");
    assert!(log.contains("continuing without a rollback copy"), "{log}");
    assert!(log.contains("injected backup write failure"), "{log}");
}

#[test]
fn new_and_in_memory_databases_open_without_a_backup() {
    let _env = crate::testenv::EnvGuard::unset(&[crate::db_backup::MIGRATE_WITHOUT_BACKUP_ENV]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.db");

    crate::db_backup::with_failing_writer(|| {
        drop(Db::open_at(&path).unwrap());
        drop(Db::open_memory().unwrap());
    });

    assert_eq!(stored_user_version(&path), SCHEMA_VERSION);
    let backups = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
        .filter(|name| crate::db_backup::is_backup_name(name))
        .count();
    assert_eq!(backups, 0);
}

fn assert_uninstalled_policy_refusal(path: &std::path::Path) {
    let before = std::fs::read(path).unwrap();
    let error = match Db::open_at(path) {
        Ok(_) => panic!("canonical migration must fail closed"),
        Err(error) => error,
    };
    let refusal = error
        .downcast_ref::<MigrationAccessError>()
        .expect("migration refusal remains typed");
    assert!(matches!(
        refusal,
        MigrationAccessError::PolicyUninstalled {
            observed,
            required,
            ..
        } if *observed == SCHEMA_VERSION - 1 && *required == SCHEMA_VERSION
    ));
    assert!(
        error
            .to_string()
            .contains("an explicit migration grant is required"),
        "refusal must name the operator action: {error:#}"
    );
    assert_eq!(stored_user_version(path), SCHEMA_VERSION - 1);
    assert_eq!(
        std::fs::read(path).unwrap(),
        before,
        "refusal must happen before any schema write"
    );
}

// This test is invoked in a fresh subprocess by
// `canonical_migration_without_policy_is_file_backed_and_fail_closed`. A
// subprocess is necessary because both XDG_STATE_HOME and the installed
// migration runtime are process-global startup state.
#[test]
fn migration_policy_subprocess_child() {
    let Ok(case) = std::env::var(MIGRATION_POLICY_CHILD_CASE) else {
        return;
    };
    let state_home = std::path::PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap());
    let canonical = db_path();

    match case.as_str() {
        "canonical" => {
            seed_stale_database(&canonical);
            assert_uninstalled_policy_refusal(&canonical);
        }
        "lexical-alias" => {
            seed_stale_database(&canonical);
            let alias = state_home.join("thegn/../thegn/thegn.db");
            assert_uninstalled_policy_refusal(&alias);
        }
        #[cfg(unix)]
        "symlink-alias" => {
            seed_stale_database(&canonical);
            let alias = state_home.join("state-link.db");
            std::os::unix::fs::symlink(&canonical, &alias).unwrap();
            assert_uninstalled_policy_refusal(&alias);
        }
        #[cfg(unix)]
        "hardlink-alias" => {
            seed_stale_database(&canonical);
            let alias = state_home.join("state-hardlink.db");
            std::fs::hard_link(&canonical, &alias).unwrap();
            assert_uninstalled_policy_refusal(&alias);
        }
        "tolerant-api" => {
            seed_stale_database(&canonical);
            let before = std::fs::read(&canonical).unwrap();
            let error = match Db::open_at_allowing_older_build(&canonical) {
                Ok(_) => panic!("the newer-schema override must not grant migration authority"),
                Err(error) => error,
            };
            assert!(error.downcast_ref::<MigrationAccessError>().is_some());
            assert_eq!(stored_user_version(&canonical), SCHEMA_VERSION - 1);
            assert_eq!(std::fs::read(&canonical).unwrap(), before);
        }
        "newer-override-lock-error" => {
            install_migration_policy(
                &crate::config::DatabaseConfig::default(),
                MigrationActor::Controller,
            )
            .unwrap();
            std::fs::create_dir_all(canonical.parent().unwrap()).unwrap();
            {
                let conn = Connection::open(&canonical).unwrap();
                conn.pragma_update(None, "user_version", SCHEMA_VERSION + 5)
                    .unwrap();
            }
            // A directory where the schema lease file belongs makes opening
            // the lease fail with an I/O error on every platform.
            let mut lock = canonical.as_os_str().to_os_string();
            lock.push(".schema.lock");
            std::fs::create_dir_all(&lock).unwrap();

            let error = match Db::open_at_allowing_older_build(&canonical) {
                Ok(_) => panic!("an unopenable schema lease must fail the open"),
                Err(error) => error,
            };
            assert!(
                !matches!(
                    error.downcast_ref::<MigrationAccessError>(),
                    Some(MigrationAccessError::NewerSchema { .. })
                ),
                "the override must not misreport a lease failure as a newer schema: {error:#}"
            );
            let msg = format!("{error:#}");
            assert!(msg.contains("schema lease"), "{msg}");
            assert!(!msg.contains(ALLOW_OLD_BUILD_ENV), "{msg}");

            // Without the override the refusal is still the typed NewerSchema.
            let error = match Db::open_at(&canonical) {
                Ok(_) => panic!("a newer schema must refuse without the override"),
                Err(error) => error,
            };
            assert!(
                matches!(
                    error.downcast_ref::<MigrationAccessError>(),
                    Some(MigrationAccessError::NewerSchema { .. })
                ),
                "{error:#}"
            );
        }
        "bootstrap" => {
            let db = Db::open().expect("a fresh canonical DB may bootstrap without a controller");
            assert_eq!(query_user_version(db.conn()).unwrap(), SCHEMA_VERSION);
            drop(db);
            drop(Db::open().expect("a current canonical DB needs no migration grant"));
            assert_eq!(stored_user_version(&canonical), SCHEMA_VERSION);
        }
        "temporary" => {
            let temporary = state_home.join("isolated/test.db");
            seed_stale_database(&temporary);
            drop(Db::open_at(&temporary).expect("a proven-distinct DB remains frictionless"));
            assert_eq!(stored_user_version(&temporary), SCHEMA_VERSION);
        }
        "concurrent-bootstrap" => {
            install_migration_policy(
                &crate::config::DatabaseConfig::default(),
                MigrationActor::Controller,
            )
            .unwrap();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
            let workers: Vec<_> = (0..2)
                .map(|_| {
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        Db::open()
                    })
                })
                .collect();
            barrier.wait();
            for worker in workers {
                drop(worker.join().unwrap().unwrap());
            }
            assert_eq!(stored_user_version(&canonical), SCHEMA_VERSION);
        }
        "controller" | "client" | "any" | "disabled" | "pin-match" | "pin-mismatch" => {
            use crate::config::{DatabaseConfig, MigrationAuthority};

            seed_stale_database(&canonical);
            let before = std::fs::read(&canonical).unwrap();
            let mut config = DatabaseConfig::default();
            let actor = match case.as_str() {
                "client" => MigrationActor::Client,
                "any" => {
                    config.migration_authority = MigrationAuthority::Any;
                    MigrationActor::Client
                }
                "disabled" => {
                    config.migration_authority = MigrationAuthority::Disabled;
                    MigrationActor::Controller
                }
                "pin-match" => {
                    config.migration_executable = std::fs::canonicalize(
                        crate::util::self_exe_path().expect("test executable has a path"),
                    )
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                    MigrationActor::Controller
                }
                "pin-mismatch" => {
                    let other = state_home.join("different-thegn");
                    std::fs::write(&other, "not this test executable").unwrap();
                    config.migration_executable = std::fs::canonicalize(other)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    MigrationActor::Controller
                }
                _ => MigrationActor::Controller,
            };
            install_migration_policy(&config, actor).unwrap();

            match case.as_str() {
                "controller" | "any" | "pin-match" => {
                    drop(Db::open().expect("the explicit authority permits migration"));
                    assert_eq!(stored_user_version(&canonical), SCHEMA_VERSION);
                }
                "client" | "disabled" | "pin-mismatch" => {
                    let error = match Db::open() {
                        Ok(_) => panic!("the installed policy must refuse this actor"),
                        Err(error) => error,
                    };
                    let expected = match case.as_str() {
                        "client" => "ordinary CLI processes are not database migration controllers",
                        "disabled" => "automatic database migrations are disabled",
                        _ => "this executable is not the configured migration executable",
                    };
                    assert!(error.to_string().contains(expected), "{error:#}");
                    assert_eq!(stored_user_version(&canonical), SCHEMA_VERSION - 1);
                    assert_eq!(std::fs::read(&canonical).unwrap(), before);
                }
                _ => unreachable!(),
            }
        }
        unknown => panic!("unknown migration-policy child case {unknown}"),
    }

    std::fs::write(state_home.join(MIGRATION_POLICY_CHILD_DONE), case).unwrap();
}

#[test]
fn canonical_migration_without_policy_is_file_backed_and_fail_closed() {
    let mut cases = vec![
        "canonical",
        "lexical-alias",
        "tolerant-api",
        "newer-override-lock-error",
        "bootstrap",
        "temporary",
        "concurrent-bootstrap",
        "controller",
        "client",
        "any",
        "disabled",
        "pin-match",
        "pin-mismatch",
    ];
    if cfg!(unix) {
        cases.extend(["symlink-alias", "hardlink-alias"]);
    }

    for case in cases {
        let state_home = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "db::tests::migration_policy_subprocess_child",
                "--nocapture",
            ])
            .env(MIGRATION_POLICY_CHILD_CASE, case)
            .env("XDG_STATE_HOME", state_home.path())
            .env("LOCALAPPDATA", state_home.path())
            .env_remove(ALLOW_OLD_BUILD_ENV)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "migration-policy case {case} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(state_home.path().join(MIGRATION_POLICY_CHILD_DONE)).unwrap(),
            case,
            "the exact child regression must have run"
        );
    }
}

fn db() -> Db {
    Db::open_memory().unwrap()
}

#[test]
fn read_only_open_does_not_create_or_migrate_state_files() {
    let dir = tempfile::tempdir().unwrap();
    let absent = dir.path().join("absent.db");
    assert!(Db::open_read_only_at(&absent).unwrap().is_none());
    assert!(!absent.exists());

    let stale = dir.path().join("stale.db");
    {
        let conn = Connection::open(&stale).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 5;
             CREATE TABLE marker(value TEXT NOT NULL);",
        )
        .unwrap();
    }
    let before = std::fs::read(&stale).unwrap();
    let db = Db::open_read_only_at(&stale).unwrap().unwrap();
    assert!(
        db.conn
            .execute("CREATE TABLE should_not_exist(value TEXT)", [])
            .is_err(),
        "the dry-run connection must reject writes"
    );
    drop(db);

    assert_eq!(std::fs::read(&stale).unwrap(), before);
    for suffix in ["-wal", "-journal", "-shm"] {
        assert!(
            !dir.path().join(format!("stale.db{suffix}")).exists(),
            "read-only open created stale.db{suffix}"
        );
    }

    let wal = dir.path().join("wal.db");
    {
        let conn = Connection::open(&wal).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE marker(value TEXT NOT NULL);
             INSERT INTO marker(value) VALUES ('kept');
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    }
    let before = std::fs::read(&wal).unwrap();
    let db = Db::open_read_only_at(&wal).unwrap().unwrap();
    let value: String = db
        .conn
        .query_row("SELECT value FROM marker", [], |row| row.get(0))
        .unwrap();
    assert_eq!(value, "kept");
    drop(db);
    assert_eq!(std::fs::read(&wal).unwrap(), before);
    for suffix in ["-wal", "-journal", "-shm"] {
        assert!(
            !dir.path().join(format!("wal.db{suffix}")).exists(),
            "immutable read-only open created wal.db{suffix}"
        );
    }
}

fn compatible_v66_fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.db");
    {
        let db = Db::open_at(&path).unwrap();
        db.put_workspace("/repo", "repo", "git").unwrap();
        db.put_worktree(
            "repo/home",
            "/repo",
            "/repo",
            "main",
            Some(r#"{"kind":"ssh","host":"builder"}"#),
            None,
        )
        .unwrap();
    }
    // Materialize the actual v66 boundary: v67 consists only of these two
    // unrelated CI cache tables, while every declared land capability remains.
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TABLE ci_log_cache;
         DROP TABLE ci_autofix_dedupe;
         PRAGMA user_version = 66;
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .unwrap();
    drop(conn);
    (dir, path)
}

fn table_exists(path: &std::path::Path, table: &str) -> bool {
    let conn = Connection::open(path).unwrap();
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn compatibility_catalog_declares_read_and_write_requirements() {
    let mut names = std::collections::HashSet::new();
    for operation in SchemaOperation::ALL {
        assert!(
            names.insert(operation.name()),
            "operation names must be unique"
        );
        assert!(operation.minimum_read_schema() > 0);
        assert!(operation.minimum_read_schema() < SCHEMA_VERSION);
        match operation.access() {
            SchemaRequirementAccess::Read => {
                assert_eq!(operation.minimum_write_schema(), None)
            }
            SchemaRequirementAccess::ReadWrite => assert!(
                operation.minimum_write_schema().is_some_and(|v| v > 0),
                "write operations must declare a writable floor"
            ),
        }
        assert!(
            !operation.required_features().is_empty(),
            "a catalog entry cannot receive a handle without declaring features"
        );
    }
    // There is intentionally no string/open-by-version API: the closed enum is
    // the only way to request a compatibility handle, so undeclared access is
    // rejected by the type system rather than a fallible naming convention.
    assert_eq!(names.len(), SchemaOperation::ALL.len());
}

#[test]
fn compatible_read_op_uses_v66_read_only_and_never_migrates() {
    let (dir, path) = compatible_v66_fixture();
    let absent = dir.path().join("absent.db");
    assert!(
        Db::open_compatible_at(&absent, SchemaOperation::LandRemoteTargetGuard)
            .unwrap()
            .is_none()
    );
    assert!(
        !absent.exists(),
        "compatibility access must never bootstrap"
    );

    let db = Db::open_compatible_at(&path, SchemaOperation::LandRemoteTargetGuard)
        .unwrap()
        .expect("v66 supports the land guard");
    assert_eq!(
        db.db().location_for("/repo").unwrap().as_deref(),
        Some(r#"{"kind":"ssh","host":"builder"}"#)
    );
    assert!(
        db.db()
            .conn()
            .execute("UPDATE worktrees SET location=NULL", [])
            .is_err(),
        "the guard handle must be physically read-only"
    );
    drop(db);
    assert_eq!(stored_user_version(&path), 66);
    assert!(
        !table_exists(&path, "ci_log_cache"),
        "opening v66 must not install the v67 schema"
    );
}

#[test]
fn compatible_write_op_updates_declared_v66_shape_without_migrating() {
    let (_dir, path) = compatible_v66_fixture();
    let db = Db::open_compatible_at(&path, SchemaOperation::LandLifecycleBookkeeping)
        .unwrap()
        .expect("v66 supports land lifecycle writes");
    let folder = db
        .db()
        .ensure_folder("/repo", "Merged", "repo", "repo")
        .unwrap();
    db.db().set_worktree_folder("/repo", Some(folder)).unwrap();
    assert_eq!(
        db.db()
            .worktrees()
            .unwrap()
            .into_iter()
            .find(|row| row.worktree == "/repo")
            .unwrap()
            .folder_id,
        Some(folder)
    );
    drop(db);
    assert_eq!(stored_user_version(&path), 66);
    assert!(!table_exists(&path, "ci_autofix_dedupe"));
}

#[test]
fn incompatible_version_is_typed_and_refused_before_operation_sql() {
    let (_dir, path) = compatible_v66_fixture();
    let conn = Connection::open(&path).unwrap();
    conn.pragma_update(None, "user_version", 65).unwrap();
    conn.execute("CREATE TABLE compatibility_marker(value TEXT)", [])
        .unwrap();
    drop(conn);
    let before = std::fs::read(&path).unwrap();

    let error = match Db::open_compatible_at(&path, SchemaOperation::LandLifecycleBookkeeping) {
        Ok(_) => panic!("v65 must not receive a v66 lifecycle handle"),
        Err(error) => error,
    };
    assert!(matches!(
        error.downcast_ref::<SchemaCompatibilityError>(),
        Some(SchemaCompatibilityError::InsufficientVersion {
            operation: "land.lifecycle_bookkeeping",
            access: SchemaRequirementAccess::ReadWrite,
            required: 66,
            observed: 65,
        })
    ));
    assert_eq!(stored_user_version(&path), 65);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn missing_declared_column_is_typed_before_guard_sql() {
    let (_dir, path) = compatible_v66_fixture();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TABLE worktrees;
         CREATE TABLE worktrees(worktree TEXT PRIMARY KEY);
         PRAGMA user_version = 66;
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .unwrap();
    drop(conn);
    let before = std::fs::read(&path).unwrap();

    let error = match Db::open_compatible_at(&path, SchemaOperation::LandRemoteTargetGuard) {
        Ok(_) => panic!("a stamped-but-missing feature must not receive a handle"),
        Err(error) => error,
    };
    assert!(matches!(
        error.downcast_ref::<SchemaCompatibilityError>(),
        Some(SchemaCompatibilityError::MissingCapability {
            operation: "land.remote_target_guard",
            required,
            observed_schema: 66,
        }) if required == "worktrees.location"
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn compatibility_handle_and_controller_lease_exclude_each_other() {
    if std::env::var_os(COMPATIBILITY_LEASE_CHILD).is_some() {
        compatibility_handle_and_controller_lease_exclude_each_other_inner();
        let state_home = std::path::PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap());
        std::fs::write(state_home.join(COMPATIBILITY_LEASE_CHILD_DONE), "ok").unwrap();
        return;
    }

    // This test must not hold a flock while a sibling libtest thread forks an
    // exact child: the fork-to-exec window can transiently retain the lock.
    let state_home = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "db::tests::compatibility_handle_and_controller_lease_exclude_each_other",
            "--nocapture",
        ])
        .env(COMPATIBILITY_LEASE_CHILD, "1")
        .env("XDG_STATE_HOME", state_home.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "compatibility lease child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(state_home.path().join(COMPATIBILITY_LEASE_CHILD_DONE)).unwrap(),
        "ok",
        "the exact compatibility lease child must have run"
    );
}

fn compatibility_handle_and_controller_lease_exclude_each_other_inner() {
    let (_dir, path) = compatible_v66_fixture();
    let lock = open_schema_lock(&path.canonicalize().unwrap()).unwrap();
    try_exclusive_lock(&lock, &path).unwrap();
    let error = match Db::open_compatible_at(&path, SchemaOperation::LandRemoteTargetGuard) {
        Ok(_) => panic!("compatibility access must not pass an active migration"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("migration is currently in progress")
    );
    lock.unlock().unwrap();

    let db = Db::open_compatible_at(&path, SchemaOperation::LandLifecycleBookkeeping)
        .unwrap()
        .expect("compatible handle");
    assert!(
        try_exclusive_lock(&lock, &path).is_err(),
        "a controller cannot migrate under a compatible operation"
    );
    drop(db);
    try_exclusive_lock(&lock, &path).unwrap();
    lock.unlock().unwrap();
    assert_eq!(stored_user_version(&path), 66);
    assert!(!table_exists(&path, "ci_log_cache"));
}

#[test]
fn wal_aware_read_only_open_sees_uncheckpointed_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.db");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE marker(value TEXT NOT NULL);
             PRAGMA wal_checkpoint(TRUNCATE);
             INSERT INTO marker(value) VALUES ('in-wal');",
        )
        .unwrap();

    let reader = Db::open_read_only_wal_at(&path).unwrap().unwrap();
    let value: String = reader
        .conn
        .query_row("SELECT value FROM marker", [], |row| row.get(0))
        .unwrap();
    assert_eq!(value, "in-wal");
}

#[test]
fn read_only_current_sees_rows_held_only_in_the_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.db");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE marker(value TEXT NOT NULL);
             PRAGMA wal_checkpoint(TRUNCATE);
             INSERT INTO marker(value) VALUES ('in-wal');",
        )
        .unwrap();
    let before_bytes = std::fs::read(&path).unwrap();
    let before_entries = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<std::collections::BTreeSet<_>>();

    let reader = Db::open_read_only_current_at(&path).unwrap().unwrap();
    let value: String = reader
        .conn
        .query_row("SELECT value FROM marker", [], |row| row.get(0))
        .unwrap();
    let after_entries = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<std::collections::BTreeSet<_>>();

    assert_eq!(value, "in-wal");
    assert_eq!(std::fs::read(&path).unwrap(), before_bytes);
    assert_eq!(after_entries, before_entries);
    drop(reader);
    drop(writer);
}

#[test]
fn read_only_current_refuses_a_wal_without_its_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.db");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE marker(value TEXT);
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    drop(writer);
    let shm = shm_sidecar(&path);
    if shm.exists() {
        std::fs::remove_file(&shm).unwrap();
    }
    std::fs::write(wal_sidecar(&path), b"not empty").unwrap();

    let result = Db::open_read_only_current_at(&path);
    assert!(matches!(
        result,
        Err(error)
            if matches!(
                error.downcast_ref::<ReadOnlyOpenError>(),
                Some(ReadOnlyOpenError::WalWithoutIndex { path: refused }) if refused == &path
            ) && error.to_string().contains("write-ahead log")
    ));
}

#[test]
fn read_only_current_keeps_the_immutable_view_without_a_wal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("checkpointed.db");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE marker(value TEXT);
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    drop(writer);
    let wal = wal_sidecar(&path);
    let shm = shm_sidecar(&path);
    let journal = PathBuf::from(format!("{}-journal", path.display()));
    for sidecar in [&wal, &shm, &journal] {
        if sidecar.exists() {
            std::fs::remove_file(sidecar).unwrap();
        }
    }

    assert!(Db::open_read_only_current_at(&path).unwrap().is_some());
    assert!(!wal.exists());
    assert!(!shm.exists());
    assert!(!journal.exists());
}

#[test]
fn read_only_current_missing_file_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.db");

    assert!(Db::open_read_only_current_at(&path).unwrap().is_none());
    assert!(!path.exists());
}

#[test]
fn read_only_open_distinguishes_absence_from_a_non_file_path() {
    let dir = tempfile::tempdir().unwrap();
    let absent = dir.path().join("absent.db");
    assert!(Db::open_read_only_current_at(&absent).unwrap().is_none());

    let wrong_type = dir.path().join("thegn.db");
    std::fs::create_dir(&wrong_type).unwrap();
    let error = match Db::open_read_only_current_at(&wrong_type) {
        Ok(_) => panic!("a directory at the database path must be rejected"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("not a regular file"));
    assert!(Db::open_read_only_at(&wrong_type).is_err());
}

#[test]
fn explicit_db_open_restricts_created_state_to_owner() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("profile/state/thegn");
    let path = state.join("thegn.db");
    drop(Db::open_at(&path).unwrap());

    if let Some(mode) = crate::fsperm::mode_bits(&state).unwrap() {
        assert_eq!(mode, 0o700);
    }
    if let Some(mode) = crate::fsperm::mode_bits(&path).unwrap() {
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn tolerant_explicit_db_open_restricts_created_state_to_owner() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("profile/state/thegn");
    std::fs::create_dir_all(&state).unwrap();
    let path = state.join("thegn.db");
    #[cfg(unix)]
    {
        crate::fsperm::set_mode_for_test(&state, 0o755).unwrap();
        std::fs::write(&path, b"").unwrap();
        crate::fsperm::set_mode_for_test(&path, 0o644).unwrap();
    }
    drop(Db::open_at_allowing_older_build(&path).unwrap());

    if let Some(mode) = crate::fsperm::mode_bits(&state).unwrap() {
        assert_eq!(mode, 0o700);
    }
    if let Some(mode) = crate::fsperm::mode_bits(&path).unwrap() {
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn explicit_db_open_restricts_wal_and_shm_to_owner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile/state/thegn/thegn.db");
    let writer = Db::open_at(&path).unwrap();
    writer.set_ui_state("test", "key", "value").unwrap();
    let wal = wal_sidecar(&path);
    let shm = shm_sidecar(&path);
    #[cfg(unix)]
    {
        assert!(wal.exists(), "live WAL sidecar must exist");
        assert!(shm.exists(), "live SHM sidecar must exist");
        for file in [&path, &wal, &shm] {
            crate::fsperm::set_mode_for_test(file, 0o644).unwrap();
        }
    }

    let db = Db::open_at(&path).unwrap();
    db.set_ui_state("test", "key", "value-2").unwrap();
    #[cfg(unix)]
    {
        assert!(wal.exists(), "live WAL sidecar must exist");
        assert!(shm.exists(), "live SHM sidecar must exist");
    }
    for (label, file) in [
        ("database", path.clone()),
        ("wal", wal.clone()),
        ("shm", shm.clone()),
    ] {
        if let Some(mode) = crate::fsperm::mode_bits(&file).unwrap() {
            assert_eq!(mode, 0o600, "{label} mode");
        }
    }
    drop(db);
    drop(writer);
}

#[test]
fn existing_write_and_compatible_opens_tighten_wide_database_files() {
    let (_dir, path) = compatible_v66_fixture();
    #[cfg(unix)]
    crate::fsperm::set_mode_for_test(&path, 0o644).unwrap();
    let existing = Db::open_existing_write_at(&path).unwrap().unwrap();
    if let Some(mode) = crate::fsperm::mode_bits(&path).unwrap() {
        assert_eq!(mode, 0o600, "existing write open database mode");
    }
    drop(existing);
    #[cfg(unix)]
    crate::fsperm::set_mode_for_test(&path, 0o644).unwrap();
    let compatible = Db::open_compatible_at(&path, SchemaOperation::LandLifecycleBookkeeping)
        .unwrap()
        .unwrap();
    if let Some(mode) = crate::fsperm::mode_bits(&path).unwrap() {
        assert_eq!(mode, 0o600, "read-write compatible open database mode");
    }
    drop(compatible);
}

#[test]
fn schema_lock_is_owner_only() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("thegn.db");
    let lock_path = schema_lock_path(&database);
    #[cfg(unix)]
    {
        std::fs::write(&lock_path, b"").unwrap();
        crate::fsperm::set_mode_for_test(&lock_path, 0o644).unwrap();
    }
    let lock = open_schema_lock(&database).unwrap();

    if let Some(mode) = crate::fsperm::mode_bits(&lock_path).unwrap() {
        assert_eq!(mode, 0o600);
    }
    drop(lock);
}

#[cfg(unix)]
#[test]
fn schema_lock_refuses_a_planted_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("thegn.db");
    let victim = dir.path().join("victim");
    std::fs::write(&victim, b"keep").unwrap();
    std::os::unix::fs::symlink(&victim, schema_lock_path(&database)).unwrap();

    let error = open_schema_lock(&database).unwrap_err();
    assert!(error.to_string().contains("schema lease"), "{error:#}");
    assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
}

#[test]
fn pool_spare_lifecycle_claim_and_target() {
    let db = db();
    assert!(db.pool_spares_for("/repo", "sprites").unwrap().is_empty());

    // Mint two spares (provisioning), then mark them ready.
    db.insert_pool_spare("repo-pool-1", "/repo", "sprites")
        .unwrap();
    db.insert_pool_spare("repo-pool-2", "/repo", "sprites")
        .unwrap();
    assert_eq!(db.pool_spares_for("/repo", "sprites").unwrap().len(), 2);
    db.set_pool_spare_ready("repo-pool-1", Some("cp-1"), "lock-abc")
        .unwrap();
    db.set_pool_spare_ready("repo-pool-2", Some("cp-2"), "lock-abc")
        .unwrap();

    // A worktree claims a ready spare: atomic mark + bind.
    db.put_worktree("tab", "/repo", "/wt/x", "tg/x", None, None)
        .unwrap();
    let claimed = db.claim_pool_spare("/repo", "sprites", "/wt/x").unwrap();
    let (name, cp) = claimed.expect("a ready spare is claimed");
    assert!(name.starts_with("repo-pool-"));
    assert!(cp.is_some(), "checkpoint id carried through");
    assert_eq!(
        db.worktree_provider_sandbox("/wt/x").unwrap().as_deref(),
        Some(name.as_str()),
        "worktree bound to the claimed spare"
    );
    // The claimed spare is no longer 'ready'; one ready spare remains.
    let ready = db
        .pool_spares_for("/repo", "sprites")
        .unwrap()
        .into_iter()
        .filter(|s| s.state == "ready")
        .count();
    assert_eq!(ready, 1);

    // Runtime target override round-trips (and clamps ≥ 0).
    assert!(db.pool_target("/repo", "sprites").unwrap().is_none());
    db.set_pool_target("/repo", "sprites", 3).unwrap();
    assert_eq!(db.pool_target("/repo", "sprites").unwrap(), Some(3));
    db.set_pool_target("/repo", "sprites", -5).unwrap();
    assert_eq!(db.pool_target("/repo", "sprites").unwrap(), Some(0));

    // Delete drops the row.
    db.delete_pool_spare(&name).unwrap();
    assert_eq!(db.pool_spares_for("/repo", "sprites").unwrap().len(), 1);
}

#[test]
fn shares_upsert_list_and_delete() {
    let db = db();
    assert!(db.list_shares().unwrap().is_empty());

    // Insert two shares on one worktree, plus one with no URL yet.
    db.upsert_share("/wt/a", 3000, 1, "bore", Some("http://bore.pub:1"), "up")
        .unwrap();
    db.upsert_share("/wt/a", 8080, 2, "bore", None, "starting")
        .unwrap();
    let rows = db.list_shares().unwrap();
    assert_eq!(rows.len(), 2);

    // Upsert updates state + url in place (no duplicate row). THE-341: only
    // the generation that owns the row may write it.
    db.upsert_share("/wt/a", 8080, 2, "bore", Some("http://bore.pub:2"), "up")
        .unwrap();
    let rows = db.list_shares().unwrap();
    assert_eq!(rows.len(), 2);
    let updated = rows
        .iter()
        .find(|r| r.local_port == 8080)
        .expect("port 8080");
    assert_eq!(updated.public_url.as_deref(), Some("http://bore.pub:2"));
    assert_eq!(updated.state, "up");
    assert_eq!(updated.provider, "bore");
    assert_eq!(updated.generation, 2);

    db.delete_share("/wt/a", 3000).unwrap();
    let rows = db.list_shares().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].local_port, 8080);
}

#[test]
fn share_insert_if_absent_does_not_replace_an_existing_owner() {
    let db = db();
    assert!(
        db.insert_share_if_absent("/wt/a", 3000, 7, "bore", None, "starting")
            .unwrap()
    );

    assert!(
        !db.insert_share_if_absent("/wt/a", 3000, 8, "tailscale", None, "starting")
            .unwrap()
    );

    let rows = db.list_shares().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].generation, 7);
    assert_eq!(rows[0].provider, "bore");
    assert_eq!(rows[0].state, "starting");
}

#[test]
fn share_delete_is_fenced_on_generation() {
    let db = db();
    db.upsert_share("/wt/a", 3000, 7, "bore", Some("https://share.test"), "up")
        .unwrap();
    assert!(!db.delete_share_generation("/wt/a", 3000, 6).unwrap());
    assert_eq!(db.list_shares().unwrap()[0].generation, 7);
    assert!(db.delete_share_generation("/wt/a", 3000, 7).unwrap());
    assert!(db.list_shares().unwrap().is_empty());

    db.upsert_share("/wt/a", 3000, 7, "bore", None, "up")
        .unwrap();
    // THE-341: another generation cannot claim a live key until the owner
    // generation's row is gone.
    assert!(
        db.upsert_share("/wt/a", 3000, 9, "tailscale", None, "up")
            .is_err()
    );
    assert!(db.delete_share_generation("/wt/a", 3000, 7).unwrap());
    db.upsert_share("/wt/a", 3000, 9, "tailscale", None, "up")
        .unwrap();
    let maxish = u64::MAX - 3;
    db.upsert_share("/wt/b", 3000, maxish, "bore", None, "up")
        .unwrap();
    let rows = db.list_shares().unwrap();
    assert_eq!(
        rows.iter()
            .find(|row| row.worktree == "/wt/a")
            .unwrap()
            .generation,
        9
    );
    let authoritative = rows.iter().find(|row| row.worktree == "/wt/a").unwrap();
    assert_eq!(authoritative.provider, "tailscale");
    assert_eq!(authoritative.public_url, None);
    assert_eq!(
        rows.iter()
            .find(|row| row.worktree == "/wt/b")
            .unwrap()
            .generation,
        maxish
    );

    db.conn()
        .execute(
            "INSERT INTO shares(worktree,local_port,provider,public_url,state,created_at,generation)
             VALUES('/wt/legacy',3000,'bore',NULL,'up',1,0)",
            [],
        )
        .unwrap();
    // THE-341: a stale generation cannot delete the legacy (generation 0) row.
    assert!(!db.delete_share_generation("/wt/legacy", 3000, 888).unwrap());
    assert!(db.delete_share_generation("/wt/legacy", 3000, 0).unwrap());

    assert!(!db.rebind_share_generation("/wt/a", 3000, 7, 11).unwrap());
    assert_eq!(
        db.list_shares()
            .unwrap()
            .iter()
            .find(|row| row.worktree == "/wt/a")
            .unwrap()
            .generation,
        9
    );
    assert!(db.rebind_share_generation("/wt/a", 3000, 9, 11).unwrap());
    assert_eq!(
        db.list_shares()
            .unwrap()
            .iter()
            .find(|row| row.worktree == "/wt/a")
            .unwrap()
            .generation,
        11
    );
}

#[test]
fn share_owner_is_fenced_on_generation_and_cleared_on_takeover() {
    let db = db();
    let owner = crate::models::ShareOwner {
        pid: 4242,
        start_ticks: 99,
    };
    db.upsert_share("/wt/owner", 3000, 7, "bore", None, "starting")
        .unwrap();
    assert!(!db.set_share_owner("/wt/owner", 3000, 6, owner).unwrap());
    assert_eq!(db.list_shares().unwrap()[0].owner, None);
    assert!(db.set_share_owner("/wt/owner", 3000, 7, owner).unwrap());
    db.upsert_share("/wt/owner", 3000, 7, "bore", Some("https://x.test"), "up")
        .unwrap();
    assert_eq!(db.list_shares().unwrap()[0].owner, Some(owner));
    assert!(
        db.rebind_share_generation("/wt/owner", 3000, 7, 11)
            .unwrap()
    );
    assert_eq!(db.list_shares().unwrap()[0].owner, None);
    assert!(db.set_share_owner("/wt/owner", 3000, 11, owner).unwrap());
    // THE-341: a takeover first retires the owning generation's row.
    assert!(
        db.upsert_share("/wt/owner", 3000, 12, "frp", None, "starting")
            .is_err()
    );
    assert!(db.delete_share_generation("/wt/owner", 3000, 11).unwrap());
    db.upsert_share("/wt/owner", 3000, 12, "frp", None, "starting")
        .unwrap();
    assert_eq!(db.list_shares().unwrap()[0].owner, None);
    db.conn()
        .execute(
            "UPDATE shares SET owner_pid=0, owner_start_ticks=99 WHERE worktree='/wt/owner'",
            [],
        )
        .unwrap();
    assert_eq!(db.list_shares().unwrap()[0].owner, None);
}

#[test]
fn forwards_upsert_list_and_delete() {
    let db = db();
    assert!(db.list_forwards().unwrap().is_empty());

    // Two forwards on one worktree: one keeps its port, one was remapped.
    db.upsert_forward("/wt/a", 3000, 3000, "http://127.0.0.1:3000")
        .unwrap();
    db.upsert_forward("/wt/a", 8080, 8001, "http://127.0.0.1:8001")
        .unwrap();
    assert_eq!(db.list_forwards().unwrap().len(), 2);

    // Upsert updates the host port + url in place (conflict re-remap).
    db.upsert_forward("/wt/a", 8080, 8002, "http://127.0.0.1:8002")
        .unwrap();
    let rows = db.list_forwards().unwrap();
    assert_eq!(rows.len(), 2);
    let updated = rows
        .iter()
        .find(|r| r.container_port == 8080)
        .expect("port 8080");
    assert_eq!(updated.host_port, 8002);
    assert_eq!(updated.url, "http://127.0.0.1:8002");

    db.delete_forward("/wt/a", 3000).unwrap();
    let rows = db.list_forwards().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].container_port, 8080);
}

#[test]
fn merge_queue_enqueue_update_list_and_remove() {
    let db = db();
    assert!(db.list_merge_queue().unwrap().is_empty());

    db.enqueue_merge("/wt/a", "feat-a", "main").unwrap();
    db.enqueue_merge("/wt/b", "feat-b", "main").unwrap();
    let q = db.list_merge_queue().unwrap();
    assert_eq!(q.len(), 2);
    // Oldest-queued first, all start `queued` with empty result/conflict.
    assert_eq!(q[0].worktree, "/wt/a");
    assert_eq!(q[0].status, "queued");
    assert!(q[0].result_oid.is_none() && q[0].conflict_paths.is_none());

    // Land one (records the merge-commit oid); defer the other (paths).
    db.update_merge_status("/wt/a", "landed", Some("deadbeef"), None, None)
        .unwrap();
    db.update_merge_status(
        "/wt/b",
        "deferred",
        None,
        Some("src/x.rs\nCargo.toml"),
        None,
    )
    .unwrap();
    let by = |wt: &str| -> MergeQueueRow {
        db.list_merge_queue()
            .unwrap()
            .into_iter()
            .find(|r| r.worktree == wt)
            .unwrap()
    };
    let a = by("/wt/a");
    assert_eq!(a.status, "landed");
    assert_eq!(a.result_oid.as_deref(), Some("deadbeef"));
    let b = by("/wt/b");
    assert_eq!(b.status, "deferred");
    assert_eq!(b.conflict_paths.as_deref(), Some("src/x.rs\nCargo.toml"));

    // COALESCE keeps the prior result_oid when a later update passes None.
    db.update_merge_status("/wt/a", "verifying", None, None, None)
        .unwrap();
    assert_eq!(by("/wt/a").result_oid.as_deref(), Some("deadbeef"));

    // Re-enqueue resets a deferred branch to a clean `queued` row.
    db.enqueue_merge("/wt/b", "feat-b", "main").unwrap();
    let b = by("/wt/b");
    assert_eq!(b.status, "queued");
    assert!(b.conflict_paths.is_none() && b.error_detail.is_none());

    db.remove_merge_entry("/wt/a").unwrap();
    let q = db.list_merge_queue().unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].worktree, "/wt/b");
}

#[test]
fn pr_ci_rerun_reservation_is_atomic_and_head_changes_rearm_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pr-rerun.db");
    {
        let db = Db::open_at(&path).unwrap();
        db.enqueue_pr("/repo", 7, None, "feat", "main", "github")
            .unwrap();
    }

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let path = path.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let db = Db::open_at(&path).unwrap();
                barrier.wait();
                db.reserve_pr_ci_rerun("/repo#7", None, "head-a").unwrap()
            })
        })
        .collect();
    let reservations = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .filter(|reserved| *reserved)
        .count();
    assert_eq!(
        reservations, 1,
        "only one concurrent worker reserves the head"
    );

    let db = Db::open_at(&path).unwrap();
    assert!(
        !db.reserve_pr_ci_rerun("/repo#7", Some("head-a"), "head-a")
            .unwrap()
    );
    db.update_pr_status("/repo#7", "blocked_ci", None, None, Some("head-b"))
        .unwrap();
    let row = db.list_pr_queue().unwrap().remove(0);
    assert_eq!(
        row.ci_rerun_head, None,
        "observing a new head clears the old reservation"
    );
    assert!(
        db.reserve_pr_ci_rerun("/repo#7", Some("head-b"), "head-b")
            .unwrap()
    );
    db.update_pr_status("/repo#7", "needs_human", None, Some("manual hold"), None)
        .unwrap();
    assert!(
        !db.update_pr_status_if_unsettled("/repo#7", "merging", None, None, Some("head-b"))
            .unwrap(),
        "a settled hold must refuse the merge admission write"
    );
    assert!(
        !db.reserve_pr_ci_rerun("/repo#7", Some("head-b"), "head-c")
            .unwrap(),
        "a settled hold must refuse a rerun reservation"
    );
    let row = db.list_pr_queue().unwrap().remove(0);
    assert_eq!(row.status, "needs_human");
    assert_eq!(row.detail.as_deref(), Some("manual hold"));
}

#[test]
fn pr_agent_refusal_is_durable_and_cleared_by_a_new_head_or_an_admission() {
    use crate::pr_queue::{AgentAdmissionRefusal, PrAgentAdmission, PrAgentAdmit};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pr-refusal.db");
    let refusal = AgentAdmissionRefusal::RowState("agent_running".into());
    {
        let db = Db::open_at(&path).unwrap();
        db.enqueue_pr("/repo", 7, Some("/wt"), "feat", "main", "github")
            .unwrap();
        db.update_pr_status(
            "/repo#7",
            "blocked_ci",
            Some("ci"),
            Some("checks red"),
            Some("head-a"),
        )
        .unwrap();
        assert!(
            db.record_pr_agent_refusal("/repo#7", Some("head-a"), Some("head-a"), &refusal)
                .unwrap()
        );
    }

    // A refusal is state, not an event: reopening the database keeps it.
    let db = Db::open_at(&path).unwrap();
    let by = |key: &str| -> crate::db::PrQueueRow {
        db.list_pr_queue()
            .unwrap()
            .into_iter()
            .find(|row| row.key == key)
            .unwrap()
    };
    let row = by("/repo#7");
    assert_eq!(row.admission_refusal, Some(refusal.clone()));
    assert_eq!(row.admission_refusal_head.as_deref(), Some("head-a"));
    assert_eq!(row.detail, Some(refusal.to_string()));

    // The write is fenced on the head the caller observed, so a stale pass
    // cannot overwrite a newer observation.
    assert!(
        !db.record_pr_agent_refusal(
            "/repo#7",
            Some("head-0"),
            Some("head-a"),
            &AgentAdmissionRefusal::Disabled
        )
        .unwrap()
    );
    assert_eq!(by("/repo#7").admission_refusal, Some(refusal.clone()));

    // Observing the same head again keeps the reason (that pass did not move
    // the branch), but a new head clears it: the reason described the old one.
    db.update_pr_status("/repo#7", "blocked_ci", None, None, Some("head-a"))
        .unwrap();
    assert_eq!(by("/repo#7").admission_refusal, Some(refusal.clone()));
    db.update_pr_status("/repo#7", "blocked_ci", None, None, Some("head-b"))
        .unwrap();
    let moved = by("/repo#7");
    assert_eq!(moved.admission_refusal, None);
    assert_eq!(moved.admission_refusal_head, None);

    // A successful admission is the other clear: the row is now an agent's, so
    // the last refusal is spent.
    assert!(
        db.record_pr_agent_refusal("/repo#7", Some("head-b"), Some("head-b"), &refusal)
            .unwrap()
    );
    let row = by("/repo#7");
    assert_eq!(row.admission_refusal, Some(refusal.clone()));
    let lease_until_ms = crate::util::now_ms() + 60_000;
    let admitted = db
        .admit_pr_agent(&PrAgentAdmit {
            key: row.key.as_str(),
            expected_attempts: row.agent_attempts,
            expected_checkout_gen: row.checkout_gen,
            max_attempts: 3,
            head: "head-b",
            blocker: "ci",
            detail: "PR driver",
            lease_until_ms,
            owner_hint: Some("PR driver"),
            ci_candidate: None,
        })
        .unwrap();
    assert!(matches!(admitted, PrAgentAdmission::Admitted(_)));
    let admitted_row = by("/repo#7");
    assert_eq!(admitted_row.admission_refusal, None);
    assert_eq!(admitted_row.admission_refusal_head, None);
}

#[test]
fn pr_queue_enqueue_update_list_and_remove() {
    let db = db();
    assert!(db.list_pr_queue().unwrap().is_empty());

    db.enqueue_bound_pr(
        "/repo",
        7,
        Some("/wt/a"),
        "feat-a",
        "main",
        "github",
        "https://github.com/me/repo/pull/7",
    )
    .unwrap();
    // Same number in a DIFFERENT repo is a distinct row.
    db.enqueue_pr("/other", 7, None, "feat-x", "main", "github")
        .unwrap();
    let q = db.list_pr_queue().unwrap();
    assert_eq!(q.len(), 2);

    let by = |key: &str| -> PrQueueRow {
        db.list_pr_queue()
            .unwrap()
            .into_iter()
            .find(|r| r.key == key)
            .unwrap()
    };
    let identity =
        crate::forge::model::repo_identity_from_pr_url("https://github.com/me/repo/pull/7")
            .unwrap();
    let k = PrQueueRow::make_key("/repo", "github", Some(&identity), 7);
    assert_eq!(k, "/repo#github:github.com/me/repo#7");
    let a = by(&k);
    assert_eq!(a.status, "watching");
    assert_eq!(a.number, 7);
    assert_eq!(a.worktree.as_deref(), Some("/wt/a"));
    assert_eq!(
        a.pr_url.as_deref(),
        Some("https://github.com/me/repo/pull/7")
    );
    assert_eq!(a.base_branch, "main");
    assert!(a.blocker.is_none() && a.last_head_oid.is_none());
    assert_eq!(a.agent_attempts, 0);
    // A PR with no local checkout is representable.
    assert_eq!(by("/other#7").worktree, None);

    db.update_pr_status(
        &k,
        "blocked_ci",
        Some("ci"),
        Some("clippy failed"),
        Some("abc"),
    )
    .unwrap();
    let a = by(&k);
    assert_eq!(a.status, "blocked_ci");
    assert_eq!(a.blocker.as_deref(), Some("ci"));
    assert_eq!(a.last_head_oid.as_deref(), Some("abc"));

    // COALESCE: a status-only update must not clobber the last known head —
    // that value is what `foreign_push` compares against, so losing it would
    // make a teammate's push invisible.
    db.update_pr_status(&k, "agent_running", None, None, None)
        .unwrap();
    let a = by(&k);
    assert_eq!(a.status, "agent_running");
    assert_eq!(a.last_head_oid.as_deref(), Some("abc"));
    assert_eq!(a.blocker.as_deref(), Some("ci"));

    db.set_pr_agent_attempts(&k, 2).unwrap();
    assert_eq!(by(&k).agent_attempts, 2);

    db.enqueue_bound_pr(
        "/repo",
        7,
        Some("/wt/a"),
        "feat-a",
        "main",
        "github",
        "https://github.com/me/repo/pull/7",
    )
    .unwrap();
    let reset = by(&k);
    assert_eq!(reset.status, "watching");
    assert_eq!(reset.agent_attempts, 0);
    assert!(reset.blocker.is_none() && reset.detail.is_none());
    assert_eq!(
        reset.worktree.as_deref(),
        Some("/wt/a"),
        "worktree survives"
    );

    db.enqueue_pr("/legacy", 8, Some("/wt/legacy"), "legacy", "main", "github")
        .unwrap();
    let legacy_key = PrQueueRow::make_key("/legacy", "github", None, 8);
    db.set_pr_agent_attempts(&legacy_key, 2).unwrap();
    db.update_pr_status(&legacy_key, "blocked_ci", Some("ci"), Some("failed"), None)
        .unwrap();
    db.enqueue_pr("/legacy", 8, None, "legacy", "main", "github")
        .unwrap();
    let legacy = db
        .list_pr_queue()
        .unwrap()
        .into_iter()
        .find(|row| row.key == legacy_key)
        .unwrap();
    assert_eq!(
        legacy.worktree.as_deref(),
        Some("/wt/legacy"),
        "COALESCE preserves worktree"
    );
    assert_eq!(legacy.status, "watching");
    assert_eq!(legacy.agent_attempts, 0);
    assert!(legacy.blocker.is_none() && legacy.detail.is_none());

    assert!(
        db.enqueue_bound_pr(
            "/repo",
            7,
            Some("/wt/b"),
            "feat-a",
            "main",
            "github",
            "https://github.com/me/repo/pull/7",
        )
        .is_err(),
        "checkout changes require explicit rebind"
    );

    assert_eq!(
        db.remove_pr_entry(&k).unwrap(),
        crate::store::PrRemoval::Removed
    );
    assert_eq!(db.list_pr_queue().unwrap().len(), 2);
}

#[test]
fn bound_enqueue_projects_and_explicit_rebind_generation() {
    let db = db();
    db.enqueue_bound_pr(
        "/repo",
        7,
        Some("/wt/a"),
        "feat",
        "main",
        "github",
        "https://github.com/acme/one/pull/7",
    )
    .unwrap();
    db.enqueue_bound_pr(
        "/repo",
        7,
        Some("/wt/b"),
        "feat",
        "main",
        "github",
        "https://github.com/acme/two/pull/7",
    )
    .unwrap();
    let before = db.list_pr_queue().unwrap();
    assert_eq!(
        before.len(),
        2,
        "same number in two projects has distinct authority keys"
    );
    let first = before
        .iter()
        .find(|row| row.project.as_deref() == Some("acme/one"))
        .unwrap();
    let first_key = first.key.clone();
    db.set_pr_agent_attempts(&first_key, 2).unwrap();
    assert!(
        db.enqueue_bound_pr(
            "/repo",
            7,
            Some("/wt/changed"),
            "feat",
            "main",
            "github",
            "https://github.com/acme/one/pull/7"
        )
        .is_err()
    );
    let new_key = db
        .rebind_pr(
            &first_key,
            &PrRebind {
                worktree: Some("/wt/changed".into()),
                branch: "feat".into(),
                base_branch: "main".into(),
                forge: "github".into(),
                pr_url: "https://github.com/acme/one/pull/7".into(),
            },
        )
        .unwrap();
    let row = db
        .list_pr_queue()
        .unwrap()
        .into_iter()
        .find(|row| row.key == new_key)
        .unwrap();
    assert_eq!(row.checkout_gen, 1);
    assert_eq!(
        row.agent_attempts, 2,
        "rebind does not refill the agent budget"
    );
    assert!(
        db.rebind_pr(
            &new_key,
            &PrRebind {
                worktree: Some("/wt/changed".into()),
                branch: "feat".into(),
                base_branch: "main".into(),
                forge: "github".into(),
                pr_url: "https://github.com/acme/two/pull/7".into(),
            }
        )
        .is_err(),
        "an existing identity cannot be stolen by rebind"
    );
}

#[test]
fn clear_pr_queue_is_scoped_to_one_repo() {
    let db = db();
    db.enqueue_pr("/repo", 1, None, "a", "main", "github")
        .unwrap();
    db.enqueue_pr("/repo", 2, None, "b", "main", "github")
        .unwrap();
    db.enqueue_pr("/other", 3, None, "c", "main", "github")
        .unwrap();

    let cleared = db.clear_pr_queue("/repo").unwrap();
    assert_eq!(cleared.removed, 2);
    assert!(cleared.kept_running.is_empty());
    let left = db.list_pr_queue().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].repo_root, "/other");
    // Clearing an empty repo is a no-op, not an error.
    let cleared = db.clear_pr_queue("/repo").unwrap();
    assert_eq!(cleared.removed, 0);
    assert!(cleared.kept_running.is_empty());
}

#[test]
fn get_all_issue_cache_returns_every_provider_for_a_repo() {
    let db = db();
    assert!(db.get_all_issue_cache("/repo").unwrap().is_empty());
    db.put_issue_cache("/repo", "linear", "", "[1]").unwrap();
    db.put_issue_cache("/repo", "jira", "", "[2]").unwrap();
    db.put_issue_cache("/other", "github", "", "[3]").unwrap();
    let mut got = db.get_all_issue_cache("/repo").unwrap();
    got.sort();
    assert_eq!(
        got,
        vec![
            ("jira".to_string(), "[2]".to_string()),
            ("linear".to_string(), "[1]".to_string()),
        ]
    );
    // A different repo's providers are not mixed in.
    assert_eq!(db.get_all_issue_cache("/other").unwrap().len(), 1);
    // Two accounts of the same provider cache independently and both surface.
    db.put_issue_cache("/repo", "linear", "work", "[9]")
        .unwrap();
    assert_eq!(db.get_all_issue_cache("/repo").unwrap().len(), 3);
}

#[test]
fn accounts_crud_roundtrips() {
    let db = db();
    assert!(db.account_dir("codex", "work").unwrap().is_none());
    assert!(db.list_accounts("codex").unwrap().is_empty());

    db.put_account("codex", "work", "/creds/work", true, 10)
        .unwrap();
    db.put_account("codex", "personal", "/creds/personal", false, 5)
        .unwrap();
    assert_eq!(
        db.account_dir("codex", "work").unwrap().as_deref(),
        Some("/creds/work")
    );

    // last_used DESC ordering: touch personal so it floats above work.
    db.touch_account("codex", "personal", 99).unwrap();
    let names: Vec<String> = db
        .list_accounts("codex")
        .unwrap()
        .into_iter()
        .map(|(n, _, _)| n)
        .collect();
    assert_eq!(names, vec!["personal".to_string(), "work".to_string()]);
    // managed flag survives the round-trip.
    let managed: Vec<bool> = db
        .list_accounts("codex")
        .unwrap()
        .into_iter()
        .map(|(_, _, m)| m)
        .collect();
    assert_eq!(managed, vec![false, true]);

    // put is an upsert on (provider, name).
    db.put_account("codex", "work", "/creds/work2", true, 20)
        .unwrap();
    assert_eq!(
        db.account_dir("codex", "work").unwrap().as_deref(),
        Some("/creds/work2")
    );

    db.del_account("codex", "work").unwrap();
    assert!(db.account_dir("codex", "work").unwrap().is_none());
    assert_eq!(db.list_accounts("codex").unwrap().len(), 1);
}

#[test]
fn list_accounts_fails_closed_on_an_undecodable_row() {
    let db = db();
    db.put_account("codex", "work", "/creds/work", true, 10)
        .unwrap();
    db.put_account("codex", "bad", "/creds/bad", true, 10)
        .unwrap();
    // A hand edit stores `dir` as a BLOB: `account_dir` errors on it, and the
    // list fails closed (THE-509-S2) rather than hiding an unreadable owner.
    db.conn()
        .execute(
            "UPDATE accounts SET dir=X'FF00' WHERE provider='codex' AND name='bad'",
            [],
        )
        .unwrap();
    assert!(db.account_dir("codex", "bad").is_err());
    assert!(db.list_accounts("codex").is_err());
}

#[test]
fn commit_cache_roundtrips_json_and_timestamp() {
    let db = db();
    assert!(db.get_commit_cache("/wt").unwrap().is_none());
    db.put_commit_cache("/wt", r#"[{"short":"abc1234"}]"#)
        .unwrap();
    let (json, fetched_at) = db.get_commit_cache("/wt").unwrap().unwrap();
    assert_eq!(json, r#"[{"short":"abc1234"}]"#);
    assert!(fetched_at > 0);
}

#[test]
fn transaction_commits_on_ok_and_passes_value_through() {
    let db = db();
    let n = db
        .transaction(|db| {
            db.touch_repo("/r/a", "a")?;
            db.touch_repo("/r/b", "b")?;
            Ok(42)
        })
        .unwrap();
    assert_eq!(n, 42);
    assert_eq!(db.recent_repos(10).unwrap().len(), 2);
}

#[test]
fn transaction_rolls_back_on_err() {
    let db = db();
    let res: Result<()> = db.transaction(|db| {
        db.touch_repo("/r/a", "a")?;
        anyhow::bail!("boom")
    });
    assert!(res.is_err());
    // The insert before the error must not be visible.
    assert!(db.recent_repos(10).unwrap().is_empty());
}

#[test]
fn tab_groups_roundtrip_ordered_by_ordinal() {
    use crate::models::{GroupTabRow, TabGroupRow};
    let db = db();
    let sess = "s1";
    let mk = |name: &str, ord: i64| TabGroupRow {
        name: name.into(),
        kind: "branch".into(),
        worktree: format!("/wt/{name}"),
        ordinal: ord,
        active_tab: 0,
    };
    let mktab = |group: &str, ord: i64| GroupTabRow {
        group_name: group.into(),
        ordinal: ord,
        title: (ord + 1).to_string(),
        pane_tree: r#"{"leaf":0}"#.into(),
        focused_pane: 0,
        pane_cwds: String::new(),
        pane_cmds: String::new(),
        pane_sessions: String::new(),
        scrollback_snapshot: String::new(),
    };
    // Insert out of order; expect ordinal ordering back.
    db.put_tab_group(sess, &mk("app/feat", 1)).unwrap();
    db.put_tab_group(sess, &mk("app/home", 0)).unwrap();
    db.put_group_tab(sess, &mktab("app/feat", 0)).unwrap();
    db.put_group_tab(sess, &mktab("app/feat", 1)).unwrap();
    db.put_group_tab(sess, &mktab("app/home", 0)).unwrap();
    let groups = db.groups_for_session(sess).unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].name, "app/home");
    assert_eq!(groups[1].name, "app/feat");
    let tabs = db.group_tabs_for_session(sess).unwrap();
    assert_eq!(tabs.len(), 3);

    // Upsert replaces in place (no duplicate row).
    db.put_tab_group(sess, &mk("app/feat", 5)).unwrap();
    let groups = db.groups_for_session(sess).unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(
        groups
            .iter()
            .find(|g| g.name == "app/feat")
            .unwrap()
            .ordinal,
        5
    );

    // Delete removes the group and its tabs; other session is untouched.
    db.put_tab_group("other", &mk("x/home", 0)).unwrap();
    db.put_group_tab("other", &mktab("x/home", 0)).unwrap();
    db.delete_tab_group(sess, "app/feat").unwrap();
    assert_eq!(db.groups_for_session(sess).unwrap().len(), 1);
    assert_eq!(db.group_tabs_for_session(sess).unwrap().len(), 1);
    assert_eq!(db.groups_for_session("other").unwrap().len(), 1);

    // clear_session_layout wipes one session only.
    db.clear_session_layout(sess).unwrap();
    assert!(db.groups_for_session(sess).unwrap().is_empty());
    assert!(db.group_tabs_for_session(sess).unwrap().is_empty());
    assert_eq!(db.groups_for_session("other").unwrap().len(), 1);
}

#[test]
fn group_tab_pane_cwds_column_roundtrips() {
    use crate::models::GroupTabRow;
    let db = db();
    let sess = "s-cwd";
    db.put_group_tab(
        sess,
        &GroupTabRow {
            group_name: "app/home".into(),
            ordinal: 0,
            title: "1".into(),
            pane_tree: r#"{"leaf":0}"#.into(),
            focused_pane: 0,
            pane_cwds: r#"{"0":"/home/u/repo"}"#.into(),
            pane_cmds: r#"{"0":{"argv":["nvim"],"cwd":"/home/u/repo"}}"#.into(),
            pane_sessions: r#"{"0":{"provider":"sprites","id":"dev","session":"s-9"}}"#.into(),
            scrollback_snapshot: r#"{"0":"$ echo hi\nhi"}"#.into(),
        },
    )
    .unwrap();
    let tabs = db.group_tabs_for_session(sess).unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].pane_cwds, r#"{"0":"/home/u/repo"}"#);
    assert_eq!(
        tabs[0].pane_cmds,
        r#"{"0":{"argv":["nvim"],"cwd":"/home/u/repo"}}"#
    );
    assert_eq!(
        tabs[0].pane_sessions,
        r#"{"0":{"provider":"sprites","id":"dev","session":"s-9"}}"#
    );
    assert_eq!(tabs[0].scrollback_snapshot, r#"{"0":"$ echo hi\nhi"}"#);

    // An upsert overwrites the cwd + cmd + session maps (no stale merge).
    db.put_group_tab(
        sess,
        &GroupTabRow {
            group_name: "app/home".into(),
            ordinal: 0,
            title: "1".into(),
            pane_tree: r#"{"leaf":0}"#.into(),
            focused_pane: 0,
            pane_cwds: String::new(),
            pane_cmds: String::new(),
            pane_sessions: String::new(),
            scrollback_snapshot: String::new(),
        },
    )
    .unwrap();
    let back = db.group_tabs_for_session(sess).unwrap();
    assert_eq!(back[0].pane_cwds, "");
    assert_eq!(back[0].pane_cmds, "");
    assert_eq!(back[0].pane_sessions, "");
    assert_eq!(back[0].scrollback_snapshot, "");
}

#[test]
fn active_workspace_pointer_roundtrips() {
    let db = db();
    assert_eq!(db.active_workspace().unwrap(), None);
    db.set_active_workspace("/home/u/repo-a").unwrap();
    assert_eq!(
        db.active_workspace().unwrap().as_deref(),
        Some("/home/u/repo-a")
    );
    // Pointer is a single global slot: a later switch overwrites it.
    db.set_active_workspace("/home/u/repo-b").unwrap();
    assert_eq!(
        db.active_workspace().unwrap().as_deref(),
        Some("/home/u/repo-b")
    );
}

#[test]
fn split_page_suffix_cases() {
    assert_eq!(split_page_suffix("app/feat"), ("app/feat", None));
    assert_eq!(split_page_suffix("app/feat ·2"), ("app/feat", Some(2)));
    assert_eq!(split_page_suffix("app/feat ·x"), ("app/feat ·x", None));
    assert_eq!(split_page_suffix(" ·2"), (" ·2", None));
}

/// Build a legacy v5 DB file by hand (raw SQL, no Db API), then open it via
/// `Db::open_at` and assert the v6 transform.
#[test]
fn migrates_v5_tab_layout_into_groups() {
    let dir = std::env::temp_dir().join(format!("tg-db-mig-{}", std::process::id()));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.sqlite");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"
            PRAGMA user_version = 5;
            CREATE TABLE tab_layout (
              session_name TEXT, tab_name TEXT, kind TEXT, worktree TEXT,
              pane_tree TEXT, ordinal INTEGER, focused_pane INTEGER,
              PRIMARY KEY (session_name, tab_name));
            CREATE TABLE session_state (
              session_name TEXT PRIMARY KEY, active_tab TEXT, updated_at INTEGER);
            INSERT INTO tab_layout VALUES
              ('/r', 'app/home',    'home',     '/r',        '{"leaf":0}', 0, 0),
              ('/r', 'app/feat',    'worktree', '/wt/feat',  '{"leaf":1}', 1, 1),
              ('/r', 'app/feat ·2', 'worktree', '/wt/feat',  '{"leaf":2}', 2, 2),
              ('/r', 'scratch',     'extra',    '',          '{"leaf":3}', 3, 0),
              ('/q', 'q/home',      'home',     '/q',        '{"leaf":0}', 0, 0);
            INSERT INTO session_state VALUES ('/r', 'app/feat ·2', 1);
            "#,
        )
        .unwrap();
    }
    let db = Db::open_at(&path).unwrap();

    // Legacy table is gone; groups exist per base name.
    let groups = db.groups_for_session("/r").unwrap();
    assert_eq!(
        groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
        vec!["app/home", "app/feat", "scratch"]
    );
    let feat = groups.iter().find(|g| g.name == "app/feat").unwrap();
    assert_eq!(feat.kind, "branch");
    assert_eq!(feat.worktree, "/wt/feat");
    assert_eq!(feat.active_tab, 1, "active page ·2 became tab index 1");
    assert_eq!(groups[0].kind, "home");

    let tabs = db.group_tabs_for_session("/r").unwrap();
    let feat_tabs: Vec<_> = tabs.iter().filter(|t| t.group_name == "app/feat").collect();
    assert_eq!(feat_tabs.len(), 2);
    assert_eq!(feat_tabs[0].title, "1");
    assert_eq!(feat_tabs[0].pane_tree, r#"{"leaf":1}"#);
    assert_eq!(feat_tabs[1].pane_tree, r#"{"leaf":2}"#);
    assert_eq!(feat_tabs[1].focused_pane, 2);

    // The session's active marker now names the group.
    assert_eq!(db.active_tab("/r").unwrap().as_deref(), Some("app/feat"));
    // The untouched session migrated too.
    assert_eq!(db.groups_for_session("/q").unwrap().len(), 1);

    // Re-open: migration is idempotent (legacy table is gone).
    drop(db);
    let db = Db::open_at(&path).unwrap();
    assert_eq!(db.groups_for_session("/r").unwrap().len(), 3);
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn active_tab_persists_per_session() {
    let db = db();
    assert_eq!(db.active_tab("s").unwrap(), None);
    db.set_active_tab("s", "app/feat", 100).unwrap();
    assert_eq!(db.active_tab("s").unwrap().as_deref(), Some("app/feat"));
    // Upsert moves it.
    db.set_active_tab("s", "app/home", 200).unwrap();
    assert_eq!(db.active_tab("s").unwrap().as_deref(), Some("app/home"));
}

#[test]
fn pin_state_persists_without_clobbering_active_tab() {
    let db = db();
    assert_eq!(db.pin_state("s").unwrap(), None);
    // active_tab and pin_state coexist in the same row, set independently.
    db.set_active_tab("s", "app/home", 10).unwrap();
    db.set_pin_state("s", r#"[{"name":"mail","placement":"float"}]"#, 20)
        .unwrap();
    assert_eq!(db.active_tab("s").unwrap().as_deref(), Some("app/home"));
    assert_eq!(
        db.pin_state("s").unwrap().as_deref(),
        Some(r#"[{"name":"mail","placement":"float"}]"#)
    );
    // Updating pin_state leaves active_tab intact.
    db.set_pin_state("s", "[]", 30).unwrap();
    assert_eq!(db.active_tab("s").unwrap().as_deref(), Some("app/home"));
    assert_eq!(db.pin_state("s").unwrap().as_deref(), Some("[]"));
}

#[test]
fn palette_usage_accumulates_and_reports() {
    let db = db();
    assert!(db.palette_usage().unwrap().is_empty());
    // First bump inserts; subsequent bumps increment the count in place.
    db.bump_palette_usage("new-worktree").unwrap();
    db.bump_palette_usage("new-worktree").unwrap();
    db.bump_palette_usage("diff").unwrap();
    let usage = db.palette_usage().unwrap();
    assert_eq!(usage.len(), 2, "one row per distinct key");
    let by_key: std::collections::HashMap<_, _> = usage
        .iter()
        .map(|(k, c, l)| (k.as_str(), (*c, *l)))
        .collect();
    assert_eq!(
        by_key["new-worktree"].0, 2,
        "repeated bump increments count"
    );
    assert_eq!(by_key["diff"].0, 1);
    // last_used is stamped (non-zero) on every key.
    assert!(by_key["new-worktree"].1 > 0 && by_key["diff"].1 > 0);
}

#[test]
fn repos_recents_order_by_seq() {
    let db = db();
    db.touch_repo("/a", "a").unwrap();
    db.touch_repo("/b", "b").unwrap();
    db.touch_repo("/a", "a").unwrap(); // re-open bumps seq
    let recents = db.recent_repos(10).unwrap();
    assert_eq!(recents, vec!["/a".to_string(), "/b".to_string()]);
    assert!(db.recent_repos(1).unwrap().len() == 1);
    // A negative limit is not SQLite's "unlimited" (THE-3308).
    assert!(db.recent_repos(-1).unwrap().is_empty());
    assert!(db.is_known_repo("/a").unwrap());
    assert!(!db.is_known_repo("/nope").unwrap());
    assert!(db.known_repos().unwrap().contains(&"/b".to_string()));
}

#[test]
fn workspaces_roundtrip() {
    let db = db();
    db.put_workspace("/repo", "repo", "repo").unwrap();
    db.put_workspace("/repo", "repo2", "repo").unwrap(); // upsert renames
    let ws = db.workspaces().unwrap();
    assert_eq!(ws.len(), 1);
    assert_eq!(ws[0].repo_path, "/repo");
    assert_eq!(ws[0].name, "repo2");
    assert_eq!(ws[0].kind, "repo");
    assert!(db.is_known_repo("/repo").unwrap());
}

#[test]
fn del_workspace_forgets_workspace_and_its_worktrees() {
    let db = db();
    db.put_workspace("/repo", "repo", "repo").unwrap();
    db.put_worktree("repo/main", "/repo", "/repo", "main", None, None)
        .unwrap();
    db.put_worktree("repo/feat", "/repo", "/repo/wt-feat", "feat", None, None)
        .unwrap();
    // A second, unrelated workspace must survive the removal.
    db.put_workspace("/other", "other", "repo").unwrap();
    db.put_worktree("other/main", "/other", "/other", "main", None, None)
        .unwrap();
    let slug = db.slug_for_repo("/repo", "repo").unwrap();

    db.del_worktrees_for_repo("/repo").unwrap();
    db.del_workspace("/repo").unwrap();
    db.del_repo_slug("/repo").unwrap();

    let ws = db.workspaces().unwrap();
    assert_eq!(ws.len(), 1);
    assert_eq!(ws[0].repo_path, "/other");
    assert!(!db.is_known_repo("/repo").unwrap());
    // The other repo's worktree row is untouched; the removed repo's are gone.
    let wts = db.worktrees().unwrap();
    assert!(wts.iter().all(|w| w.repo_root != "/repo"));
    assert!(wts.iter().any(|w| w.repo_root == "/other"));
    // A reopened repo re-derives a fresh slug rather than a stale one.
    assert_eq!(slug, "repo");
}

#[test]
fn workspace_kind_is_insert_only() {
    let db = db();
    db.put_workspace("/d", "d", "dir").unwrap();
    // A later refresh passing "repo" must not downgrade an existing dir.
    db.put_workspace("/d", "d", "repo").unwrap();
    assert_eq!(db.workspaces().unwrap()[0].kind, "dir");
}

#[test]
fn workspace_position_default_is_insert_order() {
    let db = db();
    // Inserted a, b, c — `workspaces()` returns them in that insert order
    // (the appending MAX+1 position), independent of last_active.
    db.put_workspace("/a", "a", "repo").unwrap();
    db.put_workspace("/b", "b", "repo").unwrap();
    db.put_workspace("/c", "c", "repo").unwrap();
    let order: Vec<String> = db
        .workspaces()
        .unwrap()
        .into_iter()
        .map(|w| w.repo_path)
        .collect();
    assert_eq!(order, vec!["/a", "/b", "/c"]);

    // Re-registering an existing workspace (upsert) keeps its position — a
    // metadata refresh must never reshuffle the sidebar.
    db.put_workspace("/a", "a-renamed", "repo").unwrap();
    let order: Vec<String> = db
        .workspaces()
        .unwrap()
        .into_iter()
        .map(|w| w.repo_path)
        .collect();
    assert_eq!(
        order,
        vec!["/a", "/b", "/c"],
        "upsert must preserve position"
    );
}

#[test]
fn swap_workspace_positions_reorders() {
    let db = db();
    db.put_workspace("/a", "a", "repo").unwrap();
    db.put_workspace("/b", "b", "repo").unwrap();
    db.put_workspace("/c", "c", "repo").unwrap();

    // Swap the first two: order becomes b, a, c.
    db.swap_workspace_positions("/a", "/b").unwrap();
    let order: Vec<String> = db
        .workspaces()
        .unwrap()
        .into_iter()
        .map(|w| w.repo_path)
        .collect();
    assert_eq!(order, vec!["/b", "/a", "/c"]);

    // set_workspace_position is the persist-side primitive; floating c to a
    // fresh min puts it first.
    db.set_workspace_position("/c", -1).unwrap();
    let first = db
        .workspaces()
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .repo_path;
    assert_eq!(first, "/c");
}

#[test]
fn set_workspace_order_writes_exact_sequence_even_from_null_positions() {
    // The sidebar reorder persists the whole on-screen order (not a two-position
    // swap): `db.workspaces()` must then return that exact sequence, so the
    // Shift+Alt nav ring — rebuilt from `workspaces()` on hydration — walks the
    // order the user arranged. This must hold even when rows start with NULL /
    // tied positions (migrate_brand / db_zones inserts), the case where a
    // swap+normalize could seed a different tiebreak order than the tree shows.
    let db = db();
    for p in ["/a", "/b", "/c"] {
        db.conn()
            .execute("INSERT INTO workspaces (repo_path) VALUES (?1)", params![p])
            .unwrap();
    }
    let order = |db: &Db| -> Vec<String> {
        db.workspaces()
            .unwrap()
            .into_iter()
            .map(|w| w.repo_path)
            .collect()
    };

    let arranged = vec!["/c".to_string(), "/a".to_string(), "/b".to_string()];
    db.set_workspace_order(&arranged).unwrap();
    assert_eq!(
        order(&db),
        arranged,
        "reload matches the arranged order verbatim"
    );

    // A second arrangement over the now-contiguous positions round-trips too.
    let arranged2 = vec!["/b".to_string(), "/c".to_string(), "/a".to_string()];
    db.set_workspace_order(&arranged2).unwrap();
    assert_eq!(order(&db), arranged2);
}

#[test]
fn set_worktree_order_writes_exact_sequence_even_from_null_positions() {
    // The worktree analogue of `set_workspace_order`: the sidebar's manual
    // reorder persists the workspace's whole on-screen order (loose run first,
    // then each folder's run), so `worktrees()` reloads that exact sequence
    // rather than a normalize/tiebreak of two swapped positions.
    let db = db();
    for (tab, wt) in [
        ("app/home", "/wt/home"),
        ("app/a", "/wt/a"),
        ("app/b", "/wt/b"),
    ] {
        db.put_worktree(tab, "/repo/app", wt, "br", None, None)
            .unwrap();
    }
    // Wipe the insert-time positions: NULLs are the case a swap+normalize
    // could reseed in a different order than the tree is showing.
    db.conn()
        .execute("UPDATE worktrees SET position = NULL", [])
        .unwrap();

    let order = |db: &Db| -> Vec<String> {
        db.worktrees()
            .unwrap()
            .into_iter()
            .map(|w| w.worktree)
            .collect()
    };

    let arranged = vec![
        "/wt/b".to_string(),
        "/wt/home".to_string(),
        "/wt/a".to_string(),
    ];
    db.set_worktree_order(&arranged).unwrap();
    assert_eq!(
        order(&db),
        arranged,
        "reload matches the arranged order verbatim"
    );

    // A second arrangement over the now-contiguous positions round-trips too.
    let arranged2 = vec![
        "/wt/a".to_string(),
        "/wt/b".to_string(),
        "/wt/home".to_string(),
    ];
    db.set_worktree_order(&arranged2).unwrap();
    assert_eq!(order(&db), arranged2);
}

#[test]
fn set_folder_order_renumbers_only_its_own_workspace() {
    // `folders.position` had no mutator at all before manual folder ordering:
    // it was assigned MAX+1 at creation and never written again.
    let db = db();
    // `folders.repo_path` is a FK onto `workspaces`.
    db.put_workspace("/x/app", "app", "repo").unwrap();
    db.put_workspace("/x/lib", "lib", "repo").unwrap();
    let a1 = db.create_folder("/x/app", "One").unwrap();
    let a2 = db.create_folder("/x/app", "Two").unwrap();
    let a3 = db.create_folder("/x/app", "Three").unwrap();
    let b1 = db.create_folder("/x/lib", "Only").unwrap();

    let names = |db: &Db, repo: &str| -> Vec<String> {
        db.folders_for_workspace(repo)
            .unwrap()
            .into_iter()
            .map(|f| f.name)
            .collect()
    };
    assert_eq!(names(&db, "/x/app"), ["One", "Two", "Three"]);

    db.set_folder_order("/x/app", &[a3, a1, a2]).unwrap();
    assert_eq!(names(&db, "/x/app"), ["Three", "One", "Two"]);

    // A foreign id can't renumber another workspace's folders: the `repo_path`
    // predicate drops it, and /x/lib is untouched.
    db.set_folder_order("/x/app", &[b1, a1]).unwrap();
    assert_eq!(names(&db, "/x/lib"), ["Only"]);
    assert_eq!(
        db.folders_for_workspace("/x/lib").unwrap()[0].folder_id,
        b1,
        "the other workspace's folder kept its identity and position"
    );
}

#[test]
fn swap_workspace_positions_heals_null_and_duplicate_positions() {
    // Regression: some insert paths (migrate_brand, db_zones) create workspace
    // rows without a `position` (NULL), and ties in the backfill can leave
    // duplicates. `swap_workspace_positions` used to silently no-op when either
    // side was NULL or the two positions were equal, so a sidebar reorder never
    // reached the DB — and the nav ring, rebuilt from `db.workspaces()` order on
    // the next hydration, kept walking the original order. It must instead
    // normalize to contiguous distinct positions and actually swap.
    let db = db();
    // Insert bypassing `put_workspace`, mirroring migrate_brand.rs — no position.
    for p in ["/a", "/b", "/c"] {
        db.conn()
            .execute("INSERT INTO workspaces (repo_path) VALUES (?1)", params![p])
            .unwrap();
    }
    let order = |db: &Db| -> Vec<String> {
        db.workspaces()
            .unwrap()
            .into_iter()
            .map(|w| w.repo_path)
            .collect()
    };
    let before = order(&db);

    // Swapping two NULL-position rows must reorder them, not no-op.
    db.swap_workspace_positions(&before[0], &before[1]).unwrap();
    let after = order(&db);
    assert_eq!(
        after,
        vec![before[1].clone(), before[0].clone(), before[2].clone()],
        "NULL-position workspaces must still swap"
    );

    // And the persisted positions are now contiguous + distinct, so subsequent
    // swaps keep working.
    db.swap_workspace_positions(&after[1], &after[2]).unwrap();
    assert_eq!(
        order(&db),
        vec![after[0].clone(), after[2].clone(), after[1].clone()],
        "second swap on healed positions reorders too"
    );

    // Duplicate (equal, non-NULL) positions are the same hazard — a value-swap
    // is a no-op — and must heal + reorder just the same.
    let db = Db::open_memory().unwrap();
    for p in ["/x", "/y", "/z"] {
        db.conn()
            .execute(
                "INSERT INTO workspaces (repo_path, position) VALUES (?1, 0)",
                params![p],
            )
            .unwrap();
    }
    let dup_before = order(&db);
    db.swap_workspace_positions(&dup_before[0], &dup_before[1])
        .unwrap();
    assert_eq!(
        order(&db),
        vec![
            dup_before[1].clone(),
            dup_before[0].clone(),
            dup_before[2].clone()
        ],
        "duplicate-position workspaces must still swap"
    );
}

#[test]
fn swap_worktree_positions_heals_null_and_duplicate_positions() {
    // Worktree parity with the workspace swap: the same NULL/duplicate hazard
    // (v8-added column, inserts that miss it) must not make a manual reorder
    // silently no-op.
    let db = db();
    db.put_workspace("/repo", "repo", "repo").unwrap();
    for wt in ["/wt/a", "/wt/b", "/wt/c"] {
        db.put_worktree("repo/x", "/repo", wt, "x", None, None)
            .unwrap();
    }
    // Blank the positions to the legacy NULL state a manual reorder used to
    // fail to persist against.
    db.conn()
        .execute("UPDATE worktrees SET position = NULL", [])
        .unwrap();
    let order = |db: &Db| -> Vec<String> {
        db.worktrees()
            .unwrap()
            .into_iter()
            .map(|w| w.worktree)
            .collect()
    };
    let before = order(&db);
    db.swap_worktree_positions(&before[0], &before[1]).unwrap();
    assert_eq!(
        order(&db),
        vec![before[1].clone(), before[0].clone(), before[2].clone()],
        "NULL-position worktrees must still swap"
    );
}

#[test]
fn migrates_workspaces_position_from_recency() {
    // A pre-v16 `workspaces` table (no `position` column): the migration
    // ALTERs the column in and backfills it so the most-recently-active
    // workspace sorts first — preserving the old recency order on the first
    // launch after upgrade.
    let dir = std::env::temp_dir().join(format!("tg-db-ws-mig-{}", std::process::id()));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.sqlite");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"
            PRAGMA user_version = 15;
            CREATE TABLE workspaces (
              repo_path TEXT PRIMARY KEY, name TEXT,
              created_at INTEGER, last_active INTEGER);
            INSERT INTO workspaces(repo_path,name,created_at,last_active) VALUES
              ('/old',    'old',    1, 100),
              ('/newest', 'newest', 1, 300),
              ('/mid',    'mid',    1, 200);
            "#,
        )
        .unwrap();
    }
    let db = Db::open_at(&path).unwrap();
    let order: Vec<String> = db
        .workspaces()
        .unwrap()
        .into_iter()
        .map(|w| w.repo_path)
        .collect();
    assert_eq!(
        order,
        vec!["/newest", "/mid", "/old"],
        "backfill must rank position 0 = most-recently-active"
    );
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn registers_roundtrip_on_fresh_db() {
    let db = Db::open_memory().unwrap();
    assert!(db.all_registers().unwrap().is_empty());
    db.put_register('a', "hello").unwrap();
    db.put_register('1', "world").unwrap();
    db.put_register('a', "hello again").unwrap(); // upsert
    let mut got = db.all_registers().unwrap();
    got.sort();
    assert_eq!(
        got,
        vec![('1', "world".to_string()), ('a', "hello again".to_string())]
    );
}

#[test]
fn migrates_registers_additive_from_v26() {
    // A pre-v27 DB (no `registers` table): opening it creates the table
    // additively without touching existing data.
    let dir = std::env::temp_dir().join(format!("tg-db-reg-mig-{}", std::process::id()));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.sqlite");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"
            PRAGMA user_version = 26;
            CREATE TABLE repos (path TEXT PRIMARY KEY, name TEXT);
            INSERT INTO repos(path,name) VALUES ('/keep','keep');
            "#,
        )
        .unwrap();
    }
    let db = Db::open_at(&path).unwrap();
    // Existing data survives …
    let kept: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM repos WHERE path='/keep'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(kept, 1);
    // … and the new registers table is usable.
    db.put_register('z', "migrated").unwrap();
    assert_eq!(
        db.all_registers().unwrap(),
        vec![('z', "migrated".to_string())]
    );
    let ver: i64 = db
        .conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, SCHEMA_VERSION);
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slug_reuse_and_collision_suffix() {
    let db = db();
    // First repo takes the bare base.
    assert_eq!(db.slug_for_repo("/x/app", "app").unwrap(), "app");
    // Same repo reuses its slug.
    assert_eq!(db.slug_for_repo("/x/app", "app").unwrap(), "app");
    // Different repo, same basename → suffixed.
    assert_eq!(db.slug_for_repo("/y/app", "app").unwrap(), "app-2");
    assert_eq!(db.slug_for_repo("/z/app", "app").unwrap(), "app-3");
}

#[test]
fn pr_branch_cache_roundtrip_and_upsert() {
    let db = db();
    assert!(db.get_pr_branch_cache("/repo").unwrap().is_none());
    db.put_pr_branch_cache("/repo", "[{\"number\":1}]").unwrap();
    let (json, at) = db.get_pr_branch_cache("/repo").unwrap().unwrap();
    assert_eq!(json, "[{\"number\":1}]");
    assert!(at > 0);
    db.put_pr_branch_cache("/repo", "[]").unwrap();
    assert_eq!(db.get_pr_branch_cache("/repo").unwrap().unwrap().0, "[]");
}

#[test]
fn worktree_disk_roundtrip_upsert_bulk_and_delete() {
    let db = db();
    assert!(db.get_worktree_disk("/wt/a").unwrap().is_none());
    assert!(db.all_worktree_disk().unwrap().is_empty());

    db.put_worktree_disk("/wt/a", 5_000, 4_200).unwrap();
    db.put_worktree_disk("/wt/b", 1_000, 900).unwrap();
    let (size, target, at) = db.get_worktree_disk("/wt/a").unwrap().unwrap();
    assert_eq!((size, target), (5_000, 4_200));
    assert!(at > 0);

    // Upsert overwrites in place.
    db.put_worktree_disk("/wt/a", 9_000, 8_000).unwrap();
    assert_eq!(db.get_worktree_disk("/wt/a").unwrap().unwrap().0, 9_000);

    let all = db.all_worktree_disk().unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all.get("/wt/a"), Some(&(9_000, 8_000)));
    assert_eq!(all.get("/wt/b"), Some(&(1_000, 900)));

    db.delete_worktree_disk("/wt/a").unwrap();
    assert!(db.get_worktree_disk("/wt/a").unwrap().is_none());
    assert_eq!(db.all_worktree_disk().unwrap().len(), 1);
}

#[test]
fn worktree_disk_unchanged_sizes_still_refresh_the_measurement_stamp() {
    // The disk lane re-stamps a quiet row from cache with the same sizes so the
    // scheduler treats it as fresh; a no-op write left it due for ever.
    let db = db();
    db.put_worktree_disk("/wt/a", 5_000, 4_200).unwrap();
    db.conn()
        .execute(
            "UPDATE worktree_disk SET fetched_at=1 WHERE worktree='/wt/a'",
            [],
        )
        .unwrap();
    db.put_worktree_disk("/wt/a", 5_000, 4_200).unwrap();
    let (size, target, at) = db.get_worktree_disk("/wt/a").unwrap().unwrap();
    assert_eq!((size, target), (5_000, 4_200));
    assert!(
        at > 1,
        "an unchanged re-measure must move fetched_at forward"
    );
    assert_eq!(
        db.all_worktree_disk_stamps().unwrap().get("/wt/a"),
        Some(&at)
    );
}

#[test]
fn open_pr_counts_by_branch_counts_only_open_prs() {
    let db = db();
    // No cache yet → empty map.
    assert!(db.get_open_pr_counts_by_branch("/repo").unwrap().is_empty());

    // Two open PRs on `feat`, one merged on `feat`, one open on `fix`.
    let json = r#"[
        {"number":1,"headRefName":"feat","state":"OPEN","url":"u1","isDraft":false},
        {"number":2,"headRefName":"feat","state":"OPEN","url":"u2","isDraft":false},
        {"number":3,"headRefName":"feat","state":"MERGED","url":"u3","isDraft":false},
        {"number":4,"headRefName":"fix","state":"OPEN","url":"u4","isDraft":false}
    ]"#;
    db.put_pr_branch_cache("/repo", json).unwrap();
    let counts = db.get_open_pr_counts_by_branch("/repo").unwrap();
    assert_eq!(counts.get("feat"), Some(&2), "two OPEN PRs on feat");
    assert_eq!(counts.get("fix"), Some(&1), "one OPEN PR on fix");
    assert_eq!(counts.len(), 2, "merged/closed PRs are excluded");
}

#[test]
fn open_pr_counts_by_branch_handles_garbled_cache() {
    let db = db();
    db.put_pr_branch_cache("/repo", "not json").unwrap();
    assert!(db.get_open_pr_counts_by_branch("/repo").unwrap().is_empty());
}

#[test]
fn open_pr_numbers_by_branch_names_only_unambiguous_branches() {
    let db = db();
    // No cache yet → empty map.
    assert!(
        db.get_open_pr_numbers_by_branch("/repo")
            .unwrap()
            .is_empty()
    );

    // `feat` has TWO open PRs (ambiguous → omitted); `fix` has one open PR
    // (#4); `done` has only a merged PR (not open → omitted).
    let json = r#"[
        {"number":1,"headRefName":"feat","state":"OPEN","url":"u1","isDraft":false},
        {"number":2,"headRefName":"feat","state":"OPEN","url":"u2","isDraft":false},
        {"number":3,"headRefName":"done","state":"MERGED","url":"u3","isDraft":false},
        {"number":4,"headRefName":"fix","state":"OPEN","url":"u4","isDraft":false}
    ]"#;
    db.put_pr_branch_cache("/repo", json).unwrap();
    let nums = db.get_open_pr_numbers_by_branch("/repo").unwrap();
    assert_eq!(nums.get("fix"), Some(&4));
    assert_eq!(nums.len(), 1, "ambiguous + non-open branches are omitted");
}

#[test]
fn undo_marks_record_dedupe_and_cap() {
    let db = db();
    assert!(db.undo_marks("/wt").unwrap().is_empty());
    db.add_undo_mark("/wt", "aaa").unwrap();
    db.add_undo_mark("/wt", "bbb").unwrap();
    db.add_undo_mark("/wt", "aaa").unwrap(); // refresh, not duplicate
    let marks = db.undo_marks("/wt").unwrap();
    assert_eq!(marks.len(), 2);
    // Other worktrees are isolated.
    assert!(db.undo_marks("/other").unwrap().is_empty());
    // Cap: 110 inserts keep only the freshest 100.
    for i in 0..110 {
        db.add_undo_mark("/cap", &format!("sha{i:03}")).unwrap();
    }
    assert_eq!(db.undo_marks("/cap").unwrap().len(), 100);
}

#[test]
fn undo_mark_prune_keeps_the_new_mark_when_the_newest_second_is_crowded() {
    let db = db();
    let ts = util::now() + 3600;
    for i in 0..120 {
        db.conn()
            .execute(
                "INSERT INTO undo_marks(worktree,sha,ts) VALUES('/crowd',?1,?2)",
                params![format!("a{i:03}"), ts],
            )
            .unwrap();
    }
    // Pin the new mark into the same (crowded) second as the existing ones.
    db.conn()
        .execute_batch(&format!(
            "CREATE TEMP TRIGGER pin_undo_ts AFTER INSERT ON undo_marks \
             BEGIN UPDATE undo_marks SET ts={ts} WHERE rowid=NEW.rowid; END;"
        ))
        .unwrap();
    db.add_undo_mark("/crowd", "zzz-new").unwrap();
    let marks = db.undo_marks("/crowd").unwrap();
    assert_eq!(marks.len(), 100);
    assert!(
        marks.contains(&"zzz-new".to_string()),
        "the mark just recorded must survive its own prune"
    );
    assert_eq!(marks[0], "zzz-new", "newest mark reads first");
}

#[test]
fn refreshing_an_old_undo_mark_in_a_crowded_second_keeps_it_after_pruning() {
    let db = db();
    let ts = util::now() + 3600;
    db.conn()
        .execute(
            "INSERT INTO undo_marks(worktree,sha,ts) VALUES('/refresh-crowd','refresh-me',?1)",
            [ts - 1],
        )
        .unwrap();
    for i in 0..120 {
        db.conn()
            .execute(
                "INSERT INTO undo_marks(worktree,sha,ts) VALUES('/refresh-crowd',?1,?2)",
                params![format!("crowd{i:03}"), ts],
            )
            .unwrap();
    }
    db.conn()
        .execute_batch(&format!(
            "CREATE TEMP TRIGGER pin_undo_ts_after_insert AFTER INSERT ON undo_marks \
             BEGIN UPDATE undo_marks SET ts={ts} WHERE rowid=NEW.rowid; END;
             CREATE TEMP TRIGGER pin_undo_ts_after_update AFTER UPDATE OF ts ON undo_marks \
             BEGIN UPDATE undo_marks SET ts={ts} WHERE rowid=NEW.rowid; END;"
        ))
        .unwrap();

    db.add_undo_mark("/refresh-crowd", "refresh-me").unwrap();

    let marks = db.undo_marks("/refresh-crowd").unwrap();
    assert_eq!(marks.len(), 100);
    assert!(
        marks.contains(&"refresh-me".to_string()),
        "refreshing an old mark must give it a fresh rowid before pruning"
    );
}

#[test]
fn pr_and_diff_caches() {
    let db = db();
    assert!(db.get_pr_cache("/wt").unwrap().is_none());
    db.put_pr_cache("/wt", "br", "{\"k\":1}").unwrap();
    let (json, at) = db.get_pr_cache("/wt").unwrap().unwrap();
    assert_eq!(json, "{\"k\":1}");
    assert!(at > 0);
    db.put_pr_cache("/wt", "br", "{\"k\":2}").unwrap(); // upsert
    assert_eq!(db.get_pr_cache("/wt").unwrap().unwrap().0, "{\"k\":2}");

    assert!(db.get_diff_cache("/wt").unwrap().is_none());
    db.put_diff_cache("/wt", "M\tfile.rs").unwrap();
    assert_eq!(db.get_diff_cache("/wt").unwrap().unwrap().0, "M\tfile.rs");

    assert!(db.get_test_cache("/wt").unwrap().is_none());
    db.put_test_cache("/wt", "{\"summary\":\"ok\"}").unwrap();
    assert_eq!(
        db.get_test_cache("/wt").unwrap().unwrap().0,
        "{\"summary\":\"ok\"}"
    );
    db.put_test_cache("/wt", "{\"summary\":\"fail\"}").unwrap();
    assert_eq!(
        db.get_test_cache("/wt").unwrap().unwrap().0,
        "{\"summary\":\"fail\"}"
    );

    // ci cache: miss → insert → upsert.
    assert!(db.get_ci_cache("/wt").unwrap().is_none());
    db.put_ci_cache("/wt", "br", "[{\"id\":\"1\"}]").unwrap();
    let (cj, cat) = db.get_ci_cache("/wt").unwrap().unwrap();
    assert_eq!(cj, "[{\"id\":\"1\"}]");
    assert!(cat > 0);
    db.put_ci_cache("/wt", "br", "[{\"id\":\"2\"}]").unwrap(); // upsert
    assert_eq!(
        db.get_ci_cache("/wt").unwrap().unwrap().0,
        "[{\"id\":\"2\"}]"
    );

    // loc cache: miss → insert → upsert (the report JSON round-trips).
    let loc_json = |db: &Db| db.get_loc_cache_entry("/wt").unwrap().map(|(j, _)| j);
    assert!(loc_json(&db).is_none());
    db.put_loc_cache("/wt", 123, "{\"c\":123}").unwrap();
    assert_eq!(loc_json(&db).as_deref(), Some("{\"c\":123}"));
    db.put_loc_cache("/wt", 456, "{\"c\":456}").unwrap();
    assert_eq!(loc_json(&db).as_deref(), Some("{\"c\":456}"));
}

#[test]
fn worktree_crud() {
    let db = db();
    db.put_worktree("app/feat", "/x/app", "/wt/feat", "tg/feat", None, None)
        .unwrap();
}

#[test]
fn folder_crud() {
    let db = db();
    db.put_workspace("/x/app", "app", "repo").unwrap();

    let f1 = db.create_folder("/x/app", "Features").unwrap();
    let f2 = db.create_folder("/x/app", "Bugs").unwrap();

    let folders = db.folders_for_workspace("/x/app").unwrap();
    assert_eq!(folders.len(), 2);
    assert_eq!(folders[0].name, "Features");
    assert_eq!(folders[0].folder_id, f1);
    assert_eq!(folders[1].name, "Bugs");
    assert_eq!(folders[1].folder_id, f2);
    assert!(folders[0].position < folders[1].position);

    db.rename_folder(f1, "Feat").unwrap();
    let folders2 = db.folders_for_workspace("/x/app").unwrap();
    assert_eq!(folders2[0].name, "Feat");

    db.del_folder(f2).unwrap();
    let folders3 = db.folders_for_workspace("/x/app").unwrap();
    assert_eq!(folders3.len(), 1);
    assert_eq!(folders3[0].folder_id, f1);
}

#[test]
fn ensure_folder_creates_then_reuses() {
    let db = db();

    let a = db
        .ensure_folder("/x/app", "Ready to merge", "app", "repo")
        .unwrap();
    let workspace = db.workspaces().unwrap().pop().unwrap();
    assert_eq!(workspace.repo_path, "/x/app");
    assert_eq!(workspace.name, "app");
    assert_eq!(workspace.kind, "repo");
    // Same name (case/whitespace-insensitive) reuses the row, never dups.
    let b = db
        .ensure_folder("/x/app", "  ready TO merge ", "app", "repo")
        .unwrap();
    assert_eq!(a, b);
    assert_eq!(db.folders_for_workspace("/x/app").unwrap().len(), 1);

    // A different name creates a second folder.
    let c = db.ensure_folder("/x/app", "PRing", "app", "repo").unwrap();
    assert_ne!(a, c);
    assert_eq!(db.folders_for_workspace("/x/app").unwrap().len(), 2);
}

#[test]
fn folder_writes_recheck_names_after_sidebar_hydration() {
    let db = db();
    let first = db
        .ensure_folder_with_outcome("/x/app", "Ready", "app", "repo")
        .unwrap();
    assert!(first.1, "the first persistence call created the folder");

    // Model a competing write after the sidebar hydrated but before its
    // deferred create reaches the database.
    let concurrent = db
        .ensure_folder_with_outcome("/x/app", " READY ", "app", "repo")
        .unwrap();
    assert_eq!(concurrent.0, first.0);
    assert!(!concurrent.1, "the deferred write reports the existing row");

    let other = db.ensure_folder("/x/app", "Done", "app", "repo").unwrap();
    assert!(
        !db.rename_folder_if_available(other, " ready ").unwrap(),
        "the deferred rename refuses a name claimed after hydration"
    );
    assert_eq!(db.folders_for_workspace("/x/app").unwrap().len(), 2);
}

#[test]
fn ensure_folder_refuses_tombstoned_workspace_without_writes() {
    let db = db();
    db.tombstone_workspace("/x/removed").unwrap();

    let error = db
        .ensure_folder("/x/removed", "Merging", "removed", "repo")
        .unwrap_err();
    assert!(
        error
            .downcast_ref::<crate::store::WorkspaceTombstonedError>()
            .is_some()
    );
    assert!(db.workspaces().unwrap().is_empty());
    assert!(db.folders_for_workspace("/x/removed").unwrap().is_empty());
}

#[test]
fn ensure_folder_preserves_existing_workspace_kind_and_position() {
    let db = db();
    db.put_workspace("/x/app", "original", "dir").unwrap();
    db.set_workspace_position("/x/app", 17).unwrap();

    db.ensure_folder("/x/app", "Merging", "app", "repo")
        .unwrap();

    let workspace = db.workspaces().unwrap().pop().unwrap();
    assert_eq!(workspace.kind, "dir");
    let position: i64 = db
        .conn()
        .query_row(
            "SELECT position FROM workspaces WHERE repo_path='/x/app'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(position, 17);
}

#[test]
fn ensure_folder_never_modifies_existing_workspace_and_creates_absent_one() {
    let db = db();
    db.put_workspace("/x/app", "original", "dir").unwrap();
    db.conn()
        .execute(
            "UPDATE workspaces SET last_active=12345 WHERE repo_path='/x/app'",
            [],
        )
        .unwrap();

    db.ensure_folder("/x/app", "Merging", "app", "repo")
        .unwrap();
    let (name, last_active): (String, i64) = db
        .conn()
        .query_row(
            "SELECT name, last_active FROM workspaces WHERE repo_path='/x/app'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(name, "original");
    assert_eq!(last_active, 12345);

    db.ensure_folder("/x/new", "Merging", "new", "repo")
        .unwrap();
    let name: String = db
        .conn()
        .query_row(
            "SELECT name FROM workspaces WHERE repo_path='/x/new'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(name, "new");
}

#[test]
fn set_worktree_folder_round_trips() {
    let db = db();
    db.put_workspace("/x/app", "app", "repo").unwrap();
    db.put_worktree("app/feat", "/x/app", "/wt/feat", "tg/feat", None, None)
        .unwrap();
    let fid = db
        .ensure_folder("/x/app", "Ready to merge", "app", "repo")
        .unwrap();

    db.set_worktree_folder("/wt/feat", Some(fid)).unwrap();
    let row = db
        .worktrees()
        .unwrap()
        .into_iter()
        .find(|w| w.worktree == "/wt/feat")
        .unwrap();
    assert_eq!(row.folder_id, Some(fid));

    // Unfiling clears it.
    db.set_worktree_folder("/wt/feat", None).unwrap();
    let row = db
        .worktrees()
        .unwrap()
        .into_iter()
        .find(|w| w.worktree == "/wt/feat")
        .unwrap();
    assert_eq!(row.folder_id, None);
}

#[test]
fn creation_folder_identity_update_refuses_deleted_folder_without_recreation() {
    let db = db();
    db.put_workspace("/x/app", "app", "repo").unwrap();
    db.put_worktree("app/feat", "/x/app", "/wt/feat", "tg/feat", None, None)
        .unwrap();
    let folder = db
        .ensure_folder("/x/app", "Waiting", "app", "repo")
        .unwrap();
    db.del_folder(folder).unwrap();

    assert!(
        !db.set_worktree_folder_if_identity("/wt/feat", "/x/app", folder, "Waiting")
            .unwrap()
    );
    assert!(db.folders_for_workspace("/x/app").unwrap().is_empty());
    assert_eq!(db.worktrees().unwrap()[0].folder_id, None);
}

#[test]
fn creation_folder_identity_update_accepts_current_name() {
    let db = db();
    db.put_workspace("/x/app", "app", "repo").unwrap();
    db.put_worktree("app/feat", "/x/app", "/wt/feat", "tg/feat", None, None)
        .unwrap();
    let folder = db
        .ensure_folder("/x/app", "Waiting", "app", "repo")
        .unwrap();
    db.rename_folder(folder, "In progress").unwrap();

    assert!(
        db.set_worktree_folder_if_identity("/wt/feat", "/x/app", folder, "In progress")
            .unwrap()
    );
    assert_eq!(db.worktrees().unwrap()[0].folder_id, Some(folder));
    assert_eq!(
        db.folders_for_workspace("/x/app").unwrap()[0].name,
        "In progress"
    );
}

#[test]
fn creation_folder_identity_update_preserves_a_concurrent_user_move() {
    let db = db();
    db.put_workspace("/x/app", "app", "repo").unwrap();
    db.put_worktree("app/feat", "/x/app", "/wt/feat", "tg/feat", None, None)
        .unwrap();
    let waiting = db
        .ensure_folder("/x/app", "Waiting", "app", "repo")
        .unwrap();
    let manual = db.ensure_folder("/x/app", "Manual", "app", "repo").unwrap();
    db.set_worktree_folder("/wt/feat", Some(manual)).unwrap();

    assert!(
        !db.set_worktree_folder_if_identity("/wt/feat", "/x/app", waiting, "Waiting")
            .unwrap()
    );
    assert_eq!(db.worktrees().unwrap()[0].folder_id, Some(manual));
}

#[test]
fn creation_folder_identity_update_refuses_worktree_from_another_repo() {
    let db = db();
    db.put_workspace("/x/app", "app", "repo").unwrap();
    db.put_worktree("other/feat", "/x/other", "/wt/feat", "tg/feat", None, None)
        .unwrap();
    let folder = db
        .ensure_folder("/x/app", "Waiting", "app", "repo")
        .unwrap();

    assert!(
        !db.set_worktree_folder_if_identity("/wt/feat", "/x/app", folder, "Waiting")
            .unwrap()
    );
    assert_eq!(db.worktrees().unwrap()[0].folder_id, None);
}

#[test]
fn intent_and_observed_containment_are_separate_columns() {
    // The pick and what a launch achieved are different facts, and conflating
    // them is what let a bare host shell display as rootless podman. Writing one
    // must never disturb the other: display reads `observed`, re-resolution
    // reads the pick, and a degraded launch must lose neither.
    let db = db();
    db.put_worktree("app/feat", "/x/app", "/wt/feat", "tg/feat", None, None)
        .unwrap();
    db.set_worktree_sandbox("/wt/feat", "podman-rootless")
        .unwrap();
    db.set_worktree_observed("/wt/feat", "host").unwrap();
    assert_eq!(
        db.worktree_sandbox("/wt/feat").unwrap(),
        Some("podman-rootless".into()),
        "the pick survives a degraded launch, so a later one can honour it"
    );
    assert_eq!(
        db.worktree_observed("/wt/feat").unwrap(),
        Some("host".into()),
        "what actually ran is recorded separately"
    );
    let row = &db.worktrees().unwrap()[0];
    assert_eq!(row.sandbox_backend.as_deref(), Some("podman-rootless"));
    assert_eq!(row.observed_backend.as_deref(), Some("host"));
    // A later launch that DOES get the sandbox overwrites only the observation.
    db.set_worktree_observed("/wt/feat", "podman-rootless")
        .unwrap();
    assert_eq!(
        db.worktree_observed("/wt/feat").unwrap(),
        Some("podman-rootless".into())
    );
    assert_eq!(
        db.worktree_sandbox("/wt/feat").unwrap(),
        Some("podman-rootless".into())
    );

    // Same contract for terminals, keyed by name.
    db.put_terminal("snappy-shark", "local", "", None).unwrap();
    db.set_terminal_sandbox("snappy-shark", "docker").unwrap();
    db.set_terminal_observed("snappy-shark", "host").unwrap();
    let t = &db.terminals().unwrap()[0];
    assert_eq!(t.sandbox_backend, "docker", "pick preserved");
    assert_eq!(t.observed_backend, "host", "observation preserved");

    // Never launched = no observation at all, which surfaces render as nothing
    // rather than as a guess.
    db.put_worktree("app/other", "/x/app", "/wt/other", "tg/other", None, None)
        .unwrap();
    db.set_worktree_sandbox("/wt/other", "bwrap").unwrap();
    assert_eq!(db.worktree_observed("/wt/other").unwrap(), None);
}

#[test]
fn worktree_crud2() {
    let db = db();
    db.put_worktree("app/feat", "/x/app", "/wt/feat", "tg/feat", None, None)
        .unwrap();
    db.set_worktree_sandbox("/wt/feat", "podman").unwrap();
    let sb = db.worktree_sandbox("/wt/feat").unwrap();
    assert_eq!(sb, Some("podman".to_string()));

    // metadata round-trips
    let all = db.worktrees().unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].worktree, "/wt/feat");
    assert_eq!(all[0].branch, "tg/feat");
    assert_eq!(all[0].repo_root, "/x/app");
    // tab → worktree mapping uses the recorded session.
    let sess = session();
    assert_eq!(
        db.worktree_for_tab(&sess, "app/feat").unwrap().as_deref(),
        Some("/wt/feat")
    );
    assert_eq!(
        db.repo_root_for("/wt/feat").unwrap().as_deref(),
        Some("/x/app")
    );
    // agent: empty → None, then set → Some.
    assert!(db.worktree_agent("/wt/feat").unwrap().is_none());
    db.set_worktree_agent("/wt/feat", "claude").unwrap();
    assert_eq!(
        db.worktree_agent("/wt/feat").unwrap().as_deref(),
        Some("claude")
    );
    // location: none by default; set via upsert.
    assert!(
        db.location_for("/wt/feat")
            .unwrap()
            .map(|s| s.is_empty())
            .unwrap_or(true)
    );
    db.put_worktree(
        "app/feat",
        "/x/app",
        "/wt/feat-renamed-on-disk",
        "tg/feat",
        Some("{\"host\":\"box\"}"),
        None,
    )
    .unwrap();
    db.del_worktree_for_tab("/x/app", "app/feat").unwrap();
    assert!(
        db.worktrees().unwrap().is_empty(),
        "closing/deleting a worktree group must forget registry rows even if the path changed"
    );

    db.put_worktree("app/other", "/x/app", "/wt/other", "tg/other", None, None)
        .unwrap();
    // delete
    db.del_worktree("/wt/other").unwrap();
    assert!(db.worktrees().unwrap().is_empty());
}

#[test]
fn layouts_crud_roundtrip() {
    let db = db();
    assert!(db.list_layouts().unwrap().is_empty());
    assert!(db.get_layout("dev").unwrap().is_none());

    db.put_layout("dev", "{\"k\":1}").unwrap();
    db.put_layout("review", "{\"k\":2}").unwrap();
    assert_eq!(db.get_layout("dev").unwrap().as_deref(), Some("{\"k\":1}"));
    // Alphabetical listing.
    assert_eq!(db.list_layouts().unwrap(), vec!["dev", "review"]);

    // Upsert replaces the spec in place.
    db.put_layout("dev", "{\"k\":9}").unwrap();
    assert_eq!(db.get_layout("dev").unwrap().as_deref(), Some("{\"k\":9}"));
    assert_eq!(db.list_layouts().unwrap().len(), 2);

    db.delete_layout("dev").unwrap();
    assert_eq!(db.list_layouts().unwrap(), vec!["review"]);
    db.delete_layout("missing").unwrap(); // no-op
}

#[test]
fn rename_worktree_rekeys_path_tab_and_branch() {
    let db = db();
    db.put_worktree("app/old", "/x/app", "/wt/old", "old", None, None)
        .unwrap();
    db.set_worktree_position("/wt/old", 7).unwrap();
    db.rename_worktree("/wt/old", "/wt/new", "app/new", "new")
        .unwrap();
    let rows = db.worktrees().unwrap();
    assert_eq!(rows.len(), 1);
    let w = &rows[0];
    assert_eq!(w.worktree, "/wt/new");
    assert_eq!(w.tab_name, "app/new");
    assert_eq!(w.branch, "new");
    assert_eq!(w.position, 7, "position is preserved across rename");
    // Renaming a missing row is a no-op (no panic, no insert).
    db.rename_worktree("/wt/missing", "/wt/x", "app/x", "x")
        .unwrap();
    assert_eq!(db.worktrees().unwrap().len(), 1);
}

#[test]
fn worktree_position_default_is_newest_first_and_upserts_preserve_order() {
    let db = db();
    // New worktrees are prepended within their workspace, regardless of branch
    // name. The sidebar pins home before this sequence separately.
    db.put_worktree("app/c", "/x/app", "/wt/c", "tg/c", None, None)
        .unwrap();
    db.put_worktree("app/a", "/x/app", "/wt/a", "tg/a", None, None)
        .unwrap();
    db.put_worktree("app/b", "/x/app", "/wt/b", "tg/b", None, None)
        .unwrap();
    let order: Vec<_> = db
        .worktrees()
        .unwrap()
        .into_iter()
        .map(|w| (w.worktree, w.position))
        .collect();
    assert_eq!(
        order,
        vec![
            ("/wt/b".into(), -3),
            ("/wt/a".into(), -2),
            ("/wt/c".into(), -1),
        ]
    );

    let manual_order = vec![
        "/wt/c".to_string(),
        "/wt/a".to_string(),
        "/wt/b".to_string(),
    ];
    db.set_worktree_order(&manual_order).unwrap();

    // An insertion into another workspace must not affect this workspace's
    // positions or order.
    db.put_worktree("other/one", "/x/other", "/wt/other", "one", None, None)
        .unwrap();
    db.put_worktree("app/d", "/x/app", "/wt/d", "tg/d", None, None)
        .unwrap();
    db.set_worktree_env("/wt/early", "python").unwrap();
    db.put_worktree("app/early", "/x/app", "/wt/early", "tg/early", None, None)
        .unwrap();
    let app_order: Vec<_> = db
        .worktrees()
        .unwrap()
        .into_iter()
        .filter(|w| w.repo_root == "/x/app")
        .map(|w| w.worktree)
        .collect();
    assert_eq!(
        app_order,
        vec!["/wt/early", "/wt/d", "/wt/c", "/wt/a", "/wt/b"]
    );
    assert_eq!(
        db.worktree_env("/wt/early").unwrap().as_deref(),
        Some("python")
    );

    // Re-registering an existing worktree (upsert) keeps its position — a
    // metadata refresh must never reshuffle the list.
    db.put_worktree("app/c", "/x/app", "/wt/c", "tg/c-renamed", None, None)
        .unwrap();
    let pos_c = db
        .worktrees()
        .unwrap()
        .into_iter()
        .find(|w| w.worktree == "/wt/c")
        .unwrap()
        .position;
    assert_eq!(pos_c, 0, "upsert must preserve position");
}

#[test]
fn swap_worktree_positions_reorders() {
    let db = db();
    db.put_worktree("app/a", "/x/app", "/wt/a", "tg/a", None, None)
        .unwrap();
    db.put_worktree("app/b", "/x/app", "/wt/b", "tg/b", None, None)
        .unwrap();
    db.put_worktree("app/c", "/x/app", "/wt/c", "tg/c", None, None)
        .unwrap();

    // New worktrees insert newest-first (c, b, a); swapping the last two
    // adjacent rows makes the order c, a, b.
    db.swap_worktree_positions("/wt/a", "/wt/b").unwrap();
    let order: Vec<String> = db
        .worktrees()
        .unwrap()
        .into_iter()
        .map(|w| w.worktree)
        .collect();
    assert_eq!(order, vec!["/wt/c", "/wt/a", "/wt/b"]);

    // set_worktree_position is the persist-side primitive; moving b to the
    // front (a fresh min) floats it above the rest.
    db.set_worktree_position("/wt/b", -100).unwrap();
    let first = db.worktrees().unwrap().into_iter().next().unwrap().worktree;
    assert_eq!(first, "/wt/b");
}

#[test]
fn empty_and_miss_paths() {
    let db = db();
    // Fresh DB: queries return empty / None rather than erroring.
    assert!(db.recent_repos(5).unwrap().is_empty());
    assert!(db.known_repos().unwrap().is_empty());
    assert!(db.workspaces().unwrap().is_empty());
    assert!(db.worktrees().unwrap().is_empty());
    assert!(db.worktree_for_tab("s", "t").unwrap().is_none());
    assert!(db.location_for("/missing").unwrap().is_none());
    assert!(db.repo_root_for("/missing").unwrap().is_none());
    assert!(db.worktree_agent("/missing").unwrap().is_none());
    assert!(!db.is_known_repo("/missing").unwrap());
    // session() honors the env (defaults to "default").
    assert!(!session().is_empty());
}

// Cover the real file-backed open() path (db_path + dir creation + on-disk
// connection + migration) by pointing XDG_STATE_HOME at a temp dir.
#[test]
fn open_on_disk() {
    let dir = std::env::temp_dir().join(format!("tg-db-disk-{}-{:p}", std::process::id(), &0u8));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    // Open at an explicit path rather than mutating the global XDG_STATE_HOME
    // (which other parallel tests read via Db::open()/db_path()).
    let path = dir.join("thegn/thegn.db");
    {
        let db = Db::open_at(&path).unwrap();
        db.touch_repo("/r", "r").unwrap();
        assert_eq!(db.recent_repos(5).unwrap(), vec!["/r".to_string()]);
    }
    // Reopen the persisted file: migration is idempotent, data survives.
    {
        let db = Db::open_at(&path).unwrap();
        assert!(db.is_known_repo("/r").unwrap());
    }
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    // db_path() still derives the default location from XDG_STATE_HOME.
    assert!(db_path().ends_with("thegn/thegn.db"));
}

#[test]
fn db_open_follows_thegn_state_dir_over_xdg_state_home() {
    // Two distinct roots: XDG names the "stable" root (the isolated state home)
    // while the instance-owned THEGN_STATE_DIR names the "dev" root.
    let dev = tempfile::tempdir().unwrap();
    let dev_root = dev.path().join("dev-state");
    let dev_str = dev_root.to_str().unwrap().to_owned();
    let state = crate::testenv::IsolatedState::with_env(&[(
        crate::util::THEGN_STATE_DIR_ENV,
        dev_str.as_str(),
    )]);
    let stable_root = state.root().join("state");
    assert_ne!(stable_root, dev_root);
    assert_eq!(db_path(), dev_root.join("thegn/thegn.db"));
    {
        let db = Db::open().unwrap();
        db.touch_repo("/r", "r").unwrap();
        assert!(db.is_known_repo("/r").unwrap());
    }
    assert!(dev_root.join("thegn/thegn.db").exists());
    assert!(
        !stable_root.join("thegn").exists(),
        "the stable root must not be opened or created"
    );
}

#[test]
fn ui_state_roundtrip_upsert_and_scope_isolation() {
    let db = db();
    // Unset reads as None.
    assert_eq!(db.get_ui_state("s1", "sort_mode").unwrap(), None);

    // Insert, then read back.
    db.set_ui_state("s1", "sort_mode", "name").unwrap();
    assert_eq!(
        db.get_ui_state("s1", "sort_mode").unwrap(),
        Some("name".to_string())
    );

    // Upsert replaces in place (no duplicate row).
    db.set_ui_state("s1", "sort_mode", "recent").unwrap();
    assert_eq!(
        db.get_ui_state("s1", "sort_mode").unwrap(),
        Some("recent".to_string())
    );

    // A different scope with the same key is isolated.
    db.set_ui_state("s2", "sort_mode", "activity").unwrap();
    assert_eq!(
        db.get_ui_state("s1", "sort_mode").unwrap(),
        Some("recent".to_string())
    );

    // Bulk read of a scope returns only that scope's keys.
    db.set_ui_state("s1", "collapse:app", "1").unwrap();
    let mut pairs = db.ui_state_in_scope("s1").unwrap();
    pairs.sort();
    assert_eq!(
        pairs,
        vec![
            ("collapse:app".to_string(), "1".to_string()),
            ("sort_mode".to_string(), "recent".to_string()),
        ]
    );

    // Delete removes just that key.
    db.del_ui_state("s1", "collapse:app").unwrap();
    assert_eq!(db.get_ui_state("s1", "collapse:app").unwrap(), None);
    assert_eq!(
        db.get_ui_state("s1", "sort_mode").unwrap(),
        Some("recent".to_string())
    );
}

#[test]
fn issue_cache_roundtrips_and_updates() {
    let db = db();
    // Cold cache returns None.
    assert!(db.get_issue_cache("/repo", "linear", "").unwrap().is_none());
    // Write and read back.
    db.put_issue_cache("/repo", "linear", "", r#"[{"id":"linear:A-1"}]"#)
        .unwrap();
    let (json, ts) = db.get_issue_cache("/repo", "linear", "").unwrap().unwrap();
    assert_eq!(json, r#"[{"id":"linear:A-1"}]"#);
    assert!(ts > 0);
    // Different provider is independent.
    assert!(db.get_issue_cache("/repo", "github", "").unwrap().is_none());
    // A different account of the same provider is independent.
    assert!(
        db.get_issue_cache("/repo", "linear", "work")
            .unwrap()
            .is_none()
    );
    db.put_issue_cache("/repo", "linear", "work", r#"[{"id":"linear:W-1"}]"#)
        .unwrap();
    assert_eq!(
        db.get_issue_cache("/repo", "linear", "work")
            .unwrap()
            .unwrap()
            .0,
        r#"[{"id":"linear:W-1"}]"#
    );
    // Upsert overwrites the same (provider, account).
    db.put_issue_cache("/repo", "linear", "", r#"[{"id":"linear:A-2"}]"#)
        .unwrap();
    let (json2, _) = db.get_issue_cache("/repo", "linear", "").unwrap().unwrap();
    assert_eq!(json2, r#"[{"id":"linear:A-2"}]"#);
}

#[test]
fn issue_links_crud() {
    let db = db();
    // No links initially.
    assert!(db.linked_issues("/wt/a").unwrap().is_empty());
    // Link two issues.
    db.link_issue("/wt/a", "linear:A-1").unwrap();
    db.link_issue("/wt/a", "github:42").unwrap();
    let links = db.linked_issues("/wt/a").unwrap();
    assert_eq!(links.len(), 2);
    assert!(links.contains(&"linear:A-1".to_string()));
    assert!(links.contains(&"github:42".to_string()));
    // Another worktree is isolated.
    assert!(db.linked_issues("/wt/b").unwrap().is_empty());
    // Unlink removes exactly one.
    db.unlink_issue("/wt/a", "linear:A-1").unwrap();
    let links = db.linked_issues("/wt/a").unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0], "github:42");
    // Linking twice is idempotent (no duplicate).
    db.link_issue("/wt/a", "github:42").unwrap();
    assert_eq!(db.linked_issues("/wt/a").unwrap().len(), 1);
}

#[test]
fn linked_issues_reports_an_undecodable_row_instead_of_dropping_it() {
    let db = db();
    db.link_issue("/wt/a", "linear:A-1").unwrap();
    db.conn()
        .execute(
            "INSERT INTO issue_links(worktree_path,issue_id,linked_at) VALUES('/wt/a',X'FF00',1)",
            [],
        )
        .unwrap();
    assert!(
        db.linked_issues("/wt/a").is_err(),
        "a non-text issue_id must surface as an error, not vanish"
    );
}

#[test]
fn issue_link_ref_records_the_account_and_legacy_links_stay_unbound() {
    use crate::issue::IssueRef;

    let db = db();
    let work = IssueRef::new("linear", "work", "linear:A-1").unwrap();
    db.link_issue_ref("/wt/a", &work).unwrap();
    db.link_issue("/wt/a", "github:42").unwrap();
    db.conn()
        .execute(
            "UPDATE issue_links SET linked_at=CASE issue_id WHEN 'linear:A-1' THEN 2 ELSE 1 END WHERE worktree_path='/wt/a'",
            [],
        )
        .unwrap();
    assert_eq!(
        db.linked_issue_refs("/wt/a").unwrap(),
        vec![
            ("linear:A-1".to_string(), Some(work.clone())),
            ("github:42".to_string(), None),
        ]
    );

    let home = IssueRef::new("linear", "home", "linear:A-1").unwrap();
    db.link_issue_ref("/wt/a", &home).unwrap();
    assert_eq!(db.linked_issue_refs("/wt/a").unwrap().len(), 2);
    db.link_issue("/wt/a", "linear:A-1").unwrap();
    assert_eq!(
        db.linked_issue_refs("/wt/a").unwrap()[0],
        ("linear:A-1".to_string(), Some(home))
    );

    let invalid = IssueRef {
        v: 1,
        provider: "linear".into(),
        account: String::new(),
        id: "linear:A-2".into(),
    };
    assert!(db.link_issue_ref("/wt/a", &invalid).is_err());
    assert_eq!(db.linked_issue_refs("/wt/a").unwrap().len(), 2);
    assert!(
        db.linked_issues("/wt/a")
            .unwrap()
            .contains(&"linear:A-1".to_string())
    );
    db.unlink_issue("/wt/a", "linear:A-1").unwrap();
    assert_eq!(db.linked_issue_refs("/wt/a").unwrap().len(), 1);
}

#[test]
fn issue_link_inventory_includes_main_checkout_and_skips_bad_rows() {
    use crate::issue::IssueRef;

    let db = db();
    db.put_worktree("main", "/repo", "/repo/branch", "feature", None, None)
        .unwrap();
    let main = IssueRef::new("linear", "home", "linear:THE-1").unwrap();
    let sibling = IssueRef::new("linear", "home", "linear:THE-2").unwrap();
    let unrelated = IssueRef::new("linear", "other", "linear:AGE-1").unwrap();
    db.link_issue_ref("/repo", &main).unwrap();
    db.link_issue_ref("/repo/branch", &sibling).unwrap();
    db.link_issue_ref("/other-repo", &unrelated).unwrap();
    db.conn()
        .execute(
            "INSERT INTO issue_links(worktree_path,issue_id,linked_at,provider,account) VALUES('/repo/branch','linear:BAD-1',1,'linear',NULL)",
            [],
        )
        .unwrap();

    let links = db.issue_links_for_repo("/repo", "/repo/branch").unwrap();
    assert!(links.iter().any(|(path, id, link, _)| {
        path == "/repo" && id == "linear:THE-1" && link.as_ref() == Some(&main)
    }));
    assert!(links.iter().any(|(path, id, link, _)| {
        path == "/repo/branch" && id == "linear:THE-2" && link.as_ref() == Some(&sibling)
    }));
    assert!(!links.iter().any(|(_, id, _, _)| id == "linear:AGE-1"));
    assert_eq!(links.len(), 2, "the malformed sibling row is isolated");
}

#[test]
fn issue_link_identity_writes_compare_the_expected_snapshot() {
    use crate::issue::IssueRef;

    let db = db();
    let home = IssueRef::new("linear", "home", "linear:AGE-67").unwrap();
    let work = IssueRef::new("linear", "work", "linear:AGE-67").unwrap();
    let replacement = IssueRef::new("linear", "other", "linear:AGE-67").unwrap();
    db.link_issue_ref("/repo", &home).unwrap();

    assert!(
        !db.replace_issue_link_ref_if_matches("/repo", &home.id, &replacement, Some(&work))
            .unwrap()
    );
    assert_eq!(
        db.linked_issue_refs("/repo").unwrap()[0].1,
        Some(home.clone()),
        "a stale confirmation must not replace the current account"
    );
    assert!(
        db.replace_issue_link_ref_if_matches("/repo", &home.id, &replacement, Some(&home))
            .unwrap()
    );
    assert!(
        !db.unlink_issue_ref_if_matches("/repo", &home.id, Some(&home))
            .unwrap()
    );
    assert!(
        db.unlink_issue_ref_if_matches("/repo", &home.id, Some(&replacement))
            .unwrap()
    );
}

#[test]
fn issue_link_ref_rejects_corrupt_or_incomplete_stored_account() {
    use crate::issue::IssueRef;

    let db = db();
    let issue_ref = IssueRef::new("linear", "work", "linear:A-1").unwrap();
    db.link_issue_ref("/wt/invalid", &issue_ref).unwrap();
    db.conn()
        .execute(
            "UPDATE issue_links SET account='' WHERE worktree_path='/wt/invalid'",
            [],
        )
        .unwrap();
    assert!(db.linked_issue_refs("/wt/invalid").is_err());

    db.link_issue_ref("/wt/half", &issue_ref).unwrap();
    db.conn()
        .execute(
            "UPDATE issue_links SET account=NULL WHERE worktree_path='/wt/half'",
            [],
        )
        .unwrap();
    assert!(db.linked_issue_refs("/wt/half").is_err());

    db.link_issue("/wt/legacy", "linear:A-1").unwrap();
    assert_eq!(
        db.linked_issue_refs("/wt/legacy").unwrap(),
        vec![("linear:A-1".to_string(), None)]
    );
}

#[test]
fn notifications_put_and_read_and_mark_read() {
    let db = db();
    // No notifications initially.
    assert!(db.get_unread_notifications().unwrap().is_empty());
    // Add two notifications.
    db.put_notification("status_changed", "linear:A-1", "A-1 moved to Done", "/wt/x")
        .unwrap();
    db.put_notification("assigned", "linear:A-2", "A-2 assigned to you", "/wt/x")
        .unwrap();
    let unread = db.get_unread_notifications().unwrap();
    assert_eq!(unread.len(), 2);
    // Mark one read by id.
    let first_id = unread[0].id;
    db.mark_notification_read(first_id).unwrap();
    assert_eq!(db.get_unread_notifications().unwrap().len(), 1);
    // Mark all read clears the rest.
    db.mark_all_notifications_read().unwrap();
    assert!(db.get_unread_notifications().unwrap().is_empty());
}

#[test]
fn put_notification_once_dedupes_on_kind_ref_message() {
    let db = db();
    // First emit inserts.
    assert!(
        db.put_notification_once(
            "overdue",
            "linear:A-1",
            "A-1 overdue (was due 2026-08-01)",
            "/wt"
        )
        .unwrap()
    );
    // Identical re-emit is a no-op (the producers re-derive every refresh).
    assert!(
        !db.put_notification_once(
            "overdue",
            "linear:A-1",
            "A-1 overdue (was due 2026-08-01)",
            "/wt"
        )
        .unwrap()
    );
    assert_eq!(db.get_unread_notifications().unwrap().len(), 1);
    // A changed message (moved due date) re-arms…
    assert!(
        db.put_notification_once(
            "overdue",
            "linear:A-1",
            "A-1 overdue (was due 2026-08-15)",
            "/wt"
        )
        .unwrap()
    );
    // …and a different kind with the same ref/message is independent.
    assert!(
        db.put_notification_once(
            "mentioned",
            "linear:A-1",
            "A-1 overdue (was due 2026-08-15)",
            "/wt"
        )
        .unwrap()
    );
    // Dedupe holds even after the row is read (once means once, not once-per-unread).
    db.mark_all_notifications_read().unwrap();
    assert!(
        !db.put_notification_once(
            "overdue",
            "linear:A-1",
            "A-1 overdue (was due 2026-08-15)",
            "/wt"
        )
        .unwrap()
    );
}

#[test]
fn mark_notifications_read_for_worktree_is_scoped_to_that_path() {
    let db = db();
    db.put_notification("test_failed", "", "3 tests failed", "/wt/a")
        .unwrap();
    db.put_notification("test_failed", "", "1 test failed", "/wt/b")
        .unwrap();
    db.mark_notifications_read_for_worktree("/wt/a").unwrap();
    let unread = db.get_unread_notifications().unwrap();
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].worktree_path, "/wt/b");
}

fn count_commits(db: &mut Db) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let commits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&commits);
    db.conn_mut()
        .commit_hook(Some(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            false
        }))
        .unwrap();
    commits
}

#[test]
fn ack_attention_many_acks_and_retires_every_target_in_one_commit() {
    use std::sync::atomic::Ordering;
    let mut db = db();
    for (path, session) in [("/wt/a", "sa"), ("/wt/b", "sb"), ("/wt/c", "sc")] {
        db.put_notification("test_failed", "", "n", path).unwrap();
        db.put_session_attention(&hand(session, path, "b", 100))
            .unwrap();
    }
    let targets = vec![
        ("/wt/a".to_string(), "\"x\"".to_string(), Some(1), 1u64),
        ("/wt/b".to_string(), "\"x\"".to_string(), Some(2), 1u64),
    ];
    let commits = count_commits(&mut db);
    db.ack_attention_many(&targets).unwrap();
    assert_eq!(
        commits.load(Ordering::SeqCst),
        1,
        "the whole batch commits once, not once per row"
    );
    assert_eq!(db.list_attention_acks().unwrap().len(), 2);
    let unread = db.get_unread_notifications().unwrap();
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].worktree_path, "/wt/c");
    let hands: Vec<String> = db
        .list_session_attention()
        .unwrap()
        .into_iter()
        .map(|r| r.session)
        .collect();
    assert_eq!(hands, vec!["sc"], "only the untargeted hand stays up");
}

#[test]
fn mark_notifications_read_many_marks_only_the_given_ids_in_one_commit() {
    use std::sync::atomic::Ordering;
    let mut db = db();
    for (msg, path) in [("a", "/wt/a"), ("b", "/wt/b"), ("c", "/wt/c")] {
        db.put_notification("test_failed", "", msg, path).unwrap();
    }
    let all = db.get_unread_notifications().unwrap();
    assert_eq!(all.len(), 3);
    let keep = all
        .iter()
        .find(|n| n.worktree_path == "/wt/c")
        .map(|n| n.id)
        .unwrap();
    let dismiss: Vec<i64> = all.iter().filter(|n| n.id != keep).map(|n| n.id).collect();
    assert_eq!(dismiss.len(), 2);
    let commits = count_commits(&mut db);
    db.mark_notifications_read_many(&dismiss).unwrap();
    assert_eq!(
        commits.load(Ordering::SeqCst),
        1,
        "the whole batch commits once, not once per id"
    );
    let unread = db.get_unread_notifications().unwrap();
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].id, keep);
}

#[test]
fn prune_notifications_drops_old_read_keeps_unread_and_recent() {
    let db = db();
    let now = crate::util::now();
    let old = now - 60 * 24 * 3600; // 60 days ago (created_at_ms holds seconds)
    // Four rows, inserted directly so we control created_at_ms:
    //   read + old       → pruned
    //   read + recent    → kept (too young)
    //   unread + old     → kept (never prune an unacknowledged alert)
    //   unread + recent  → kept
    let insert = |kind: &str, read: i64, ts: i64| {
        db.conn()
            .execute(
                "INSERT INTO notifications(kind,issue_id,message,created_at_ms,read,worktree_path)
                 VALUES(?1,'x','m',?2,?3,'/wt')",
                params![kind, ts, read],
            )
            .unwrap();
    };
    insert("read_old", 1, old);
    insert("read_recent", 1, now);
    insert("unread_old", 0, old);
    insert("unread_recent", 0, now);

    // Prune read rows older than 30 days: exactly one row removed.
    let removed = db.prune_notifications(30 * 24 * 3600).unwrap();
    assert_eq!(removed, 1, "only the old *read* row is pruned");

    // The old read row is gone; every other row survives.
    assert_eq!(
        db.get_all_notifications(usize::MAX).unwrap().len(),
        3,
        "3 rows remain after pruning the single old read row"
    );
    // Both unread rows survive regardless of age.
    assert_eq!(db.get_unread_notifications().unwrap().len(), 2);
}

#[test]
fn notifications_query_pushes_limit_into_sql() {
    let db = db();
    // Insert five read+unread rows; a capped list must return exactly the cap.
    for i in 0..5 {
        db.put_notification("status_changed", &format!("id-{i}"), "m", "/wt")
            .unwrap();
    }
    // get_all_notifications caps in SQL now — asking for 2 yields 2 (newest first).
    let two = db.get_all_notifications(2).unwrap();
    assert_eq!(two.len(), 2);
    // A cap larger than the row count returns everything.
    assert_eq!(db.get_all_notifications(100).unwrap().len(), 5);
    // The unread feed (usize::MAX) is uncapped.
    assert_eq!(db.get_unread_notifications().unwrap().len(), 5);
}

/// Regression: a limit above `i64::MAX` (reachable from
/// `thegn notify list --limit 9223372036854775808`) was formatted into the
/// SQL as-is; SQLite parses that literal as a REAL and failed the whole list
/// with "datatype mismatch". It now means "no cap", like `usize::MAX`.
#[test]
fn notifications_query_treats_a_limit_above_i64_max_as_uncapped() {
    let db = db();
    for i in 0..3 {
        db.put_notification("status_changed", &format!("id-{i}"), "m", "/wt")
            .unwrap();
    }
    let huge = usize::try_from(i64::MAX).unwrap() + 1;
    assert_eq!(db.get_all_notifications(huge).unwrap().len(), 3);
    assert_eq!(db.get_inbox_notifications(huge).unwrap().len(), 3);
    assert_eq!(
        db.get_all_notifications(usize::try_from(i64::MAX).unwrap())
            .unwrap()
            .len(),
        3
    );
}

/// Regression: `Display` for a `NewerSchema` whose versions are not ordered
/// (the variant is publicly constructible) panicked on an `expect`.
#[test]
fn newer_schema_display_never_panics_on_unordered_versions() {
    let error = MigrationAccessError::NewerSchema {
        observed: 3,
        supported: 7,
    };
    let message = error.to_string();
    assert!(
        message.contains("v3") && message.contains("v7"),
        "{message}"
    );
    let ordered = MigrationAccessError::NewerSchema {
        observed: 8,
        supported: 7,
    };
    assert!(ordered.to_string().contains("Refusing to run"));
}

#[test]
fn notifications_query_reports_undecodable_rows() {
    let db = db();
    db.put_notification("status_changed", "good", "m", "/wt")
        .unwrap();
    db.put_notification("status_changed", "bad", "m", "/wt")
        .unwrap();
    // INTEGER affinity keeps a non-numeric text value as TEXT, so the `read`
    // column of this row no longer decodes as i64.
    db.conn()
        .execute(
            "UPDATE notifications SET read='corrupt' WHERE issue_id='bad'",
            [],
        )
        .unwrap();
    assert!(
        db.get_all_notifications(100).is_err(),
        "a row that fails to decode must surface as an error, not a short inbox"
    );
}

#[test]
fn unread_counts_report_undecodable_rows() {
    let db = db();
    db.put_notification("status_changed", "good", "m", "/wt")
        .unwrap();
    db.put_notification("status_changed", "bad", "m", "/wt")
        .unwrap();
    // A BLOB keeps its storage class under TEXT affinity, so this group's
    // key no longer decodes as a String.
    db.conn()
        .execute(
            "UPDATE notifications SET worktree_path=X'00FF' WHERE issue_id='bad'",
            [],
        )
        .unwrap();
    assert!(
        db.get_unread_counts_by_worktree(&["status_changed"])
            .is_err(),
        "a group that fails to decode must surface as an error, not a short badge map"
    );
}

#[test]
fn notifications_have_supporting_indexes() {
    let db = db();
    let idx: Vec<String> = db
        .conn()
        .prepare("SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='notifications'")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .filter_map(|r| r.ok())
        .collect();
    assert!(
        idx.iter().any(|n| n == "idx_notifications_unread"),
        "unread-count index present: {idx:?}"
    );
    assert!(
        idx.iter().any(|n| n == "idx_notifications_created"),
        "created-at index present: {idx:?}"
    );
}

#[test]
fn agent_dispatch_roundtrip() {
    let db = db();
    // No dispatch for unknown path.
    assert!(db.dispatch_for_worktree("/wt/issue").unwrap().is_none());
    // Insert a dispatch.
    let id = db
        .put_agent_dispatch(crate::issue::NewDispatch::new(
            "linear:A-1",
            "/wt/issue",
            "claude",
        ))
        .unwrap();
    assert!(id > 0);
    // Retrieve by worktree path.
    let found = db.dispatch_for_worktree("/wt/issue").unwrap();
    assert_eq!(found, Some(id));
    // Update status (typed — the roster column can only hold the closed set).
    db.update_dispatch_status(id, crate::issue::AgentDispatchStatus::Running)
        .unwrap();
    assert_eq!(
        db.get_dispatch(id).unwrap().unwrap().status,
        crate::issue::AgentDispatchStatus::Running
    );
    // A different worktree is isolated.
    assert!(db.dispatch_for_worktree("/wt/other").unwrap().is_none());
}

#[test]
fn stamp_dispatch_run_records_the_session_and_artifact() {
    use crate::issue::AgentDispatchStatus as S;
    let db = db();
    // A pipeline row with a parent, so the test can assert the stamp touches
    // only the two run fields.
    let parent = db
        .put_agent_dispatch(crate::issue::NewDispatch {
            issue_id: "linear:THE-76",
            worktree_path: "/wt/76",
            agent_name: "architect",
            stage: Some("architect"),
            parent_id: None,
            session_id: None,
            artifact_path: None,
            chunk_path: None,
        })
        .unwrap();
    let id = db
        .put_agent_dispatch(crate::issue::NewDispatch {
            issue_id: "linear:THE-76",
            worktree_path: "/wt/76",
            agent_name: "claude",
            stage: Some("code"),
            parent_id: Some(parent),
            session_id: None,
            artifact_path: None,
            chunk_path: None,
        })
        .unwrap();

    db.stamp_dispatch_run(id, "sess-abc", ".thegn/pipeline/THE-76/code/2.md")
        .unwrap();
    let row = db.get_dispatch(id).unwrap().unwrap();
    assert_eq!(row.session_id.as_deref(), Some("sess-abc"));
    assert_eq!(
        row.artifact_path.as_deref(),
        Some(".thegn/pipeline/THE-76/code/2.md")
    );
    // The stamp is a FIELD update only: status, stage and lineage are untouched
    // (the caller moves the row to running through the typed status update).
    assert_eq!(row.status, S::Queued);
    assert_eq!(row.stage.as_deref(), Some("code"));
    assert_eq!(row.parent_id, Some(parent));

    // Stamping a non-existent id is a no-op `Ok(())`, not an error: the caller
    // has already read the row to decide what to stamp, so a zero-row UPDATE
    // only means the row vanished between read and stamp — the roster is a
    // cache-side ledger with nothing to surface.
    db.stamp_dispatch_run(99_999, "sess-x", "p.md").unwrap();
    assert!(db.get_dispatch(99_999).unwrap().is_none());
}

#[test]
fn dispatch_note_round_trips_and_dispatch_by_session_resolves_the_row() {
    use crate::store::NotificationStore;
    let db = db();
    let id = db
        .put_agent_dispatch(crate::issue::NewDispatch {
            session_id: Some("sess-retry-1"),
            ..crate::issue::NewDispatch::new("linear:THE-86", "/wt/86", "claude")
        })
        .unwrap();

    // A fresh row has no note; stamping one makes it read back through the
    // typed row (get and list both pass through `map_dispatch`).
    assert_eq!(db.get_dispatch(id).unwrap().unwrap().note, None);
    db.stamp_dispatch_note(id, "transport: connection error. (attempt 1/3)")
        .unwrap();
    assert_eq!(
        db.get_dispatch(id).unwrap().unwrap().note.as_deref(),
        Some("transport: connection error. (attempt 1/3)")
    );
    assert_eq!(
        db.list_dispatches().unwrap()[0].note.as_deref(),
        Some("transport: connection error. (attempt 1/3)")
    );

    // The observer's row resolution: by session id, newest stamp wins.
    assert_eq!(
        db.dispatch_by_session("sess-retry-1").unwrap().unwrap().id,
        id
    );
    assert!(db.dispatch_by_session("sess-never").unwrap().is_none());
    // A relaunch re-stamps the session on the SAME row, so the new session
    // still resolves to it (the retry is one row cycling through attempts).
    db.stamp_dispatch_run(id, "sess-retry-2", ".thegn/pipeline/THE-86/code/1.md")
        .unwrap();
    assert_eq!(
        db.dispatch_by_session("sess-retry-2").unwrap().unwrap().id,
        id
    );
    assert!(db.dispatch_by_session("sess-retry-1").unwrap().is_none());
}

#[test]
fn list_dispatches_returns_the_roster_newest_first_and_typed() {
    use crate::issue::AgentDispatchStatus as S;
    let db = db();
    assert!(db.list_dispatches().unwrap().is_empty());
    let a = db
        .put_agent_dispatch(crate::issue::NewDispatch::new(
            "linear:A-1",
            "/wt/a",
            "claude",
        ))
        .unwrap();
    let b = db
        .put_agent_dispatch(crate::issue::NewDispatch::new(
            "linear:A-2",
            "/wt/b",
            "codex",
        ))
        .unwrap();
    // Terminal outcomes round-trip through the typed reader — this is exactly
    // what the pane-exit handler now writes ("done"/"failed").
    db.update_dispatch_status(a, S::Done).unwrap();
    db.update_dispatch_status(b, S::Failed).unwrap();
    let rows = db.list_dispatches().unwrap();
    assert_eq!(rows.len(), 2);
    // Newest first (b was inserted last).
    assert_eq!(rows[0].id, b);
    assert_eq!(rows[0].status, S::Failed);
    assert_eq!(rows[0].agent_name, "codex");
    assert_eq!(rows[1].id, a);
    assert_eq!(rows[1].status, S::Done);
}

#[test]
fn list_dispatches_tolerates_a_legacy_or_corrupt_status_string() {
    use crate::issue::AgentDispatchStatus as S;
    let db = db();
    let id = db
        .put_agent_dispatch(crate::issue::NewDispatch::new(
            "linear:Z-9",
            "/wt/z",
            "claude",
        ))
        .unwrap();
    // Simulate a row written before the closed set existed (or a corruption):
    // inject a status string no variant recognizes, bypassing the typed writer.
    db.conn()
        .execute(
            "UPDATE agent_dispatches SET status='in_flight_v0' WHERE id=?1",
            rusqlite::params![id],
        )
        .unwrap();
    // The read succeeds and presents the unknown row rather than erroring.
    let rows = db.list_dispatches().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, S::Unknown);
    assert_eq!(db.get_dispatch(id).unwrap().unwrap().status, S::Unknown);
}

#[test]
fn dispatch_dispatched_at_ms_reads_latest_timestamp() {
    let db = db();
    // No dispatch → no timestamp (the age computation falls back to the
    // activity snapshot at restore).
    assert!(db.dispatch_dispatched_at_ms("/wt/issue").unwrap().is_none());
    db.put_agent_dispatch(crate::issue::NewDispatch::new(
        "linear:A-1",
        "/wt/issue",
        "claude",
    ))
    .unwrap();
    let at = db.dispatch_dispatched_at_ms("/wt/issue").unwrap();
    assert!(at.is_some_and(|t| t > 0), "dispatched_at_ms is populated");
    // …and in MILLISECONDS. `t > 0` passed happily while the writer stored
    // seconds, which is how a fresh row came to render as ~20000 days old:
    // pin the magnitude, not just the presence.
    let now_ms = crate::util::now_ms();
    let at = at.expect("just inserted");
    assert!(
        (now_ms - at).abs() < 60_000,
        "a just-inserted row must be less than a minute old in ms          (now_ms {now_ms}, stored {at})"
    );
}

#[test]
fn list_dispatches_normalizes_a_legacy_seconds_timestamp_to_milliseconds() {
    // A row written while `put_agent_dispatch` stored `util::now()` holds
    // SECONDS in a column every reader treats as milliseconds — it rendered as
    // ~20 671 days old. The v58 migration rewrites those in place; this covers
    // the read-side guard, which is what protects a value the migration never
    // sees (a roster over the control API, a DB a newer build wrote).
    let db = db();
    let id = db
        .put_agent_dispatch(crate::issue::NewDispatch::new(
            "linear:T-74",
            "/wt/legacy",
            "claude",
        ))
        .unwrap();
    // Bypass the (now correct) typed writer and inject a seconds stamp.
    let secs = crate::util::now();
    db.conn()
        .execute(
            "UPDATE agent_dispatches SET dispatched_at_ms=?2 WHERE id=?1",
            params![id, secs],
        )
        .unwrap();
    let rows = db.list_dispatches().unwrap();
    assert_eq!(rows.len(), 1);
    let now_ms = crate::util::now_ms();
    assert!(
        (now_ms - rows[0].dispatched_at_ms).abs() < 60_000,
        "a seconds-valued row must read back as a fresh millisecond stamp \
         (now_ms {now_ms}, stored {secs}, read {})",
        rows[0].dispatched_at_ms
    );
    // The same guard rides every mapped read, not just the list.
    let one = db.get_dispatch(id).unwrap().expect("row exists");
    assert_eq!(one.dispatched_at_ms, rows[0].dispatched_at_ms);
}

#[test]
fn dispatch_dispatched_at_ms_normalizes_a_legacy_seconds_timestamp() {
    // The resurrection read is the one column read that does not go through
    // `map_dispatch` — it selects the scalar directly. It gets the same guard,
    // so a seconds stamp (a DB the migration never touched) ages here too as
    // milliseconds and never as a stale-forever signal.
    let db = db();
    db.put_agent_dispatch(crate::issue::NewDispatch::new(
        "linear:T-74",
        "/wt/legacy-scalar",
        "claude",
    ))
    .unwrap();
    let secs = crate::util::now();
    db.conn()
        .execute(
            "UPDATE agent_dispatches SET dispatched_at_ms=?1 WHERE worktree_path=?2",
            params![secs, "/wt/legacy-scalar"],
        )
        .unwrap();
    let read = db
        .dispatch_dispatched_at_ms("/wt/legacy-scalar")
        .unwrap()
        .expect("row exists");
    let now_ms = crate::util::now_ms();
    assert!(
        (now_ms - read).abs() < 60_000,
        "the scalar read must normalize seconds to milliseconds (now_ms {now_ms}, read {read})"
    );
    // An unknown path stays `None` — the guard wraps the value, not the miss.
    assert!(
        db.dispatch_dispatched_at_ms("/wt/absent")
            .unwrap()
            .is_none()
    );
}

#[test]
fn dispatch_info_for_worktree_returns_id_and_issue_id() {
    let db = db();
    // No result for unknown path.
    assert!(db.dispatch_info_for_worktree("/wt/x").unwrap().is_none());
    // Insert dispatch.
    let id = db
        .put_agent_dispatch(crate::issue::NewDispatch::new(
            "linear:B-7",
            "/wt/x",
            "claude",
        ))
        .unwrap();
    // Info returns both id and issue id.
    let info = db.dispatch_info_for_worktree("/wt/x").unwrap();
    assert_eq!(info, Some((id, "linear:B-7".to_string())));
    // Multiple dispatches: most recent wins.
    let id2 = db
        .put_agent_dispatch(crate::issue::NewDispatch::new(
            "linear:B-8",
            "/wt/x",
            "claude",
        ))
        .unwrap();
    let info2 = db.dispatch_info_for_worktree("/wt/x").unwrap();
    assert_eq!(info2, Some((id2, "linear:B-8".to_string())));
}

#[test]
fn dispatch_for_exit_prefers_the_session_id_over_the_worktree() {
    use crate::issue::{AgentDispatchStatus as S, NewDispatch};
    let db = db();
    // Two ACTIVE stages sharing one worktree — the case the old
    // "most recent row for this path" lookup got wrong.
    let architect = db
        .put_agent_dispatch(NewDispatch {
            stage: Some("architect"),
            session_id: Some("sess-arch"),
            ..NewDispatch::new("linear:C-1", "/wt/one", "claude")
        })
        .unwrap();
    let coder = db
        .put_agent_dispatch(NewDispatch {
            stage: Some("code"),
            parent_id: Some(architect),
            session_id: Some("sess-code"),
            ..NewDispatch::new("linear:C-1", "/wt/one", "coder")
        })
        .unwrap();
    db.update_dispatch_status(architect, S::Running).unwrap();
    db.update_dispatch_status(coder, S::Running).unwrap();

    // The ARCHITECT's pane exits. Its session id names its row, even though the
    // coder's row is the more recent one for that worktree.
    assert_eq!(
        exit_row(db.dispatch_for_exit("/wt/one", Some("sess-arch")).unwrap()),
        Some((architect, "linear:C-1".to_string()))
    );
    assert_eq!(
        exit_row(db.dispatch_for_exit("/wt/one", Some("sess-code")).unwrap()),
        Some((coder, "linear:C-1".to_string()))
    );
    // THE-238: a session id nobody recorded is Stale — it fails closed and
    // NEVER falls back to "the newest active row in this worktree" (that is
    // how a replaced run's late exit used to stamp the run that replaced it).
    assert_eq!(
        db.dispatch_for_exit("/wt/one", Some("sess-ghost")).unwrap(),
        crate::issue::ExitAttribution::Stale
    );
    // An empty session id is "no session", not a value to match on — and with
    // two active rows in the worktree an identity-less exit is Ambiguous.
    assert_eq!(
        db.dispatch_for_exit("/wt/one", Some("")).unwrap(),
        crate::issue::ExitAttribution::Ambiguous
    );
}

#[test]
fn stage_exit_with_an_issue_alias_attributes_the_exact_roster_row() {
    use crate::issue::{AgentDispatchStatus as S, ExitAttribution, NewDispatch};
    let db = Db::open_memory().unwrap();
    let architect = db
        .put_agent_dispatch(NewDispatch {
            stage: Some("architect"),
            session_id: Some("sess-architect"),
            ..NewDispatch::new("THE-74", "/wt/alias", "architect")
        })
        .unwrap();
    let coder = db
        .put_agent_dispatch(NewDispatch {
            stage: Some("code"),
            parent_id: Some(architect),
            session_id: Some("sess-code"),
            ..NewDispatch::new("linear:THE-74", "/wt/alias", "coder")
        })
        .unwrap();
    db.update_dispatch_status(architect, S::Running).unwrap();
    db.update_dispatch_status(coder, S::Running).unwrap();

    let ExitAttribution::Exact(run) = db
        .dispatch_for_exit("/wt/alias", Some("sess-code"))
        .unwrap()
    else {
        panic!("stage exit must resolve to its exact row")
    };
    assert_eq!(run.id, coder);
    assert_eq!(run.issue_id, "linear:THE-74");
}

/// The matched run of an exit attribution as `(row id, issue id)`; `None` for
/// every non-matching outcome.
fn exit_row(attribution: crate::issue::ExitAttribution) -> Option<(i64, String)> {
    use crate::issue::ExitAttribution;
    match attribution {
        ExitAttribution::Exact(run) | ExitAttribution::Legacy(run) => Some((run.id, run.issue_id)),
        ExitAttribution::Stale | ExitAttribution::Ambiguous | ExitAttribution::NoRow => None,
    }
}

#[test]
fn dispatch_for_exit_skips_terminal_rows() {
    use crate::issue::{AgentDispatchStatus as S, NewDispatch};
    let db = db();
    let old = db
        .put_agent_dispatch(NewDispatch::new("linear:D-1", "/wt/two", "claude"))
        .unwrap();
    let live = db
        .put_agent_dispatch(NewDispatch::new("linear:D-2", "/wt/two", "claude"))
        .unwrap();
    // The newest row is finished; an older one is still running. A pane exit
    // must stamp the RUNNING row, not re-stamp the finished one.
    db.update_dispatch_status(live, S::Done).unwrap();
    db.update_dispatch_status(old, S::Running).unwrap();
    assert_eq!(
        exit_row(db.dispatch_for_exit("/wt/two", None).unwrap()),
        Some((old, "linear:D-1".to_string()))
    );

    // With every row terminal there is nothing to stamp: a plain shell opened
    // later in an ex-agent worktree is not an agent pane, and must not re-fire
    // "agent finished" for work that ended days ago.
    db.update_dispatch_status(old, S::Abandoned).unwrap();
    assert_eq!(
        db.dispatch_for_exit("/wt/two", None).unwrap(),
        crate::issue::ExitAttribution::NoRow
    );
    // ... whereas the legacy path still resolves it, which is why the exit
    // handler no longer uses that one.
    assert!(db.dispatch_info_for_worktree("/wt/two").unwrap().is_some());

    // An unparseable status is neither active nor terminal — a corrupt row
    // never steals the stamp.
    db.conn()
        .execute(
            "UPDATE agent_dispatches SET status='in_flight_v0' WHERE id=?1",
            rusqlite::params![old],
        )
        .unwrap();
    assert_eq!(
        db.dispatch_for_exit("/wt/two", None).unwrap(),
        crate::issue::ExitAttribution::NoRow
    );
    // And an unknown worktree resolves to nothing at all.
    assert_eq!(
        db.dispatch_for_exit("/wt/nope", None).unwrap(),
        crate::issue::ExitAttribution::NoRow
    );
}

#[test]
fn dispatch_pipeline_columns_default_to_none_and_round_trip() {
    use crate::issue::NewDispatch;
    let db = db();
    let plain = db
        .put_agent_dispatch(NewDispatch::new("linear:E-1", "/wt/three", "claude"))
        .unwrap();
    let row = db.get_dispatch(plain).unwrap().unwrap();
    assert_eq!(
        (
            row.stage.clone(),
            row.parent_id,
            row.session_id.clone(),
            row.artifact_path.clone()
        ),
        (None, None, None, None),
        "a non-pipeline dispatch reads exactly as it did before v56"
    );

    let chunk = db
        .put_agent_dispatch(NewDispatch {
            stage: Some("code"),
            parent_id: Some(plain),
            session_id: Some("sess-1"),
            artifact_path: Some(".thegn/pipeline/architect/1.md"),
            ..NewDispatch::new("linear:E-1", "/wt/three", "coder")
        })
        .unwrap();
    let row = db.get_dispatch(chunk).unwrap().unwrap();
    assert_eq!(row.stage.as_deref(), Some("code"));
    assert_eq!(row.parent_id, Some(plain));
    assert_eq!(row.session_id.as_deref(), Some("sess-1"));
    assert_eq!(
        row.artifact_path.as_deref(),
        Some(".thegn/pipeline/architect/1.md")
    );
    // The list read selects the same columns as the by-id read (they move
    // together, or a board row silently loses its stage).
    let listed = db.list_dispatches().unwrap();
    assert_eq!(listed[0], row);
}

#[test]
fn get_all_notifications_returns_read_and_unread() {
    let db = db();
    // 2 read + 1 unread.
    let id1 = db
        .put_notification("assigned", "linear:A-1", "msg1", "/wt")
        .unwrap();
    let id2 = db
        .put_notification("status_changed", "linear:A-2", "msg2", "/wt")
        .unwrap();
    db.put_notification("test_failed", "/wt", "msg3", "/wt")
        .unwrap();
    db.mark_notification_read(id1).unwrap();
    db.mark_notification_read(id2).unwrap();
    // get_all_notifications returns all 3.
    let all = db.get_all_notifications(100).unwrap();
    assert_eq!(all.len(), 3);
    // get_unread_notifications returns only 1.
    let unread = db.get_unread_notifications().unwrap();
    assert_eq!(unread.len(), 1);
}

#[test]
fn get_all_notifications_respects_limit() {
    let db = db();
    for i in 0..60 {
        db.put_notification("assigned", &format!("ref:{i}"), "msg", "/wt")
            .unwrap();
    }
    let capped = db.get_all_notifications(50).unwrap();
    assert_eq!(capped.len(), 50);
    let all = db.get_all_notifications(100).unwrap();
    assert_eq!(all.len(), 60);
}

#[test]
fn get_inbox_item_notifications_is_not_crowded_out_by_newer_kinds() {
    let db = db();
    db.put_notification("inbox_item", "work:old", "old inbox", "")
        .unwrap();
    for i in 0..20 {
        db.put_notification("agent_done", &format!("ref:{i}"), "msg", "/wt")
            .unwrap();
    }
    // A cap smaller than the newer non-inbox rows still finds the inbox item.
    let rows = db.get_inbox_item_notifications(5).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source_ref, "work:old");
    assert!(
        db.get_all_notifications(5)
            .unwrap()
            .iter()
            .all(|n| n.source_ref != "work:old"),
        "the unfiltered cap is what used to hide it"
    );
}

#[test]
fn update_notification_message_by_source_rearms_only_on_change() {
    let db = db();
    db.put_notification_once("ci_run_failed", "src", "a", "/wt")
        .unwrap();
    db.mark_notification_read_by_source("ci_run_failed", "src", "/wt")
        .unwrap();

    assert_eq!(
        db.update_notification_message_by_source("ci_run_failed", "src", "a", "/wt")
            .unwrap(),
        0
    );
    let row = db.get_all_notifications(10).unwrap();
    assert!(row[0].read);

    assert_eq!(
        db.update_notification_message_by_source("ci_run_failed", "src", "b", "/wt")
            .unwrap(),
        1
    );
    let row = db.get_all_notifications(10).unwrap();
    assert!(!row[0].read);
    assert_eq!(row[0].message, "b");

    assert_eq!(
        db.update_notification_message_by_source("ci_run_failed", "src", "c", "/other")
            .unwrap(),
        0
    );
}

#[test]
fn delete_notification_removes_single_row() {
    let db = db();
    let id = db
        .put_notification("agent_done", "linear:A-1", "done", "/wt")
        .unwrap();
    db.put_notification("agent_done", "linear:A-2", "done", "/wt")
        .unwrap();
    assert_eq!(db.get_all_notifications(10).unwrap().len(), 2);
    db.delete_notification(id).unwrap();
    let remaining = db.get_all_notifications(10).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_ne!(remaining[0].id, id);
}

/// THE-3305: `notify read`/`notify dismiss` must be able to tell "acted on"
/// from "no such id", so the single-row writes report the affected-row count.
#[test]
fn single_notification_writes_report_whether_the_id_existed() {
    let db = db();
    let id = db
        .put_notification("agent_done", "linear:A-1", "done", "/wt")
        .unwrap();
    assert_eq!(db.mark_notification_read(id).unwrap(), 1);
    assert_eq!(db.mark_notification_read(id + 999_999).unwrap(), 0);
    assert_eq!(db.delete_notification(id + 999_999).unwrap(), 0);
    assert_eq!(db.delete_notification(id).unwrap(), 1);
    assert_eq!(db.delete_notification(id).unwrap(), 0);
}

/// THE-3305: `notify dismiss-all` clears the tray in one statement.
#[test]
fn delete_all_notifications_clears_every_row_and_counts_them() {
    let db = db();
    for n in 0..3 {
        db.put_notification("agent_done", &format!("linear:A-{n}"), "done", "/wt")
            .unwrap();
    }
    assert_eq!(db.delete_all_notifications().unwrap(), 3);
    assert!(db.get_all_notifications(10).unwrap().is_empty());
    assert_eq!(db.delete_all_notifications().unwrap(), 0);
}

#[test]
fn get_unread_counts_by_worktree_groups_by_path() {
    let db = db();
    // Create notifications for different worktrees
    db.put_notification("assigned", "ref:1", "msg", "/wt/app")
        .unwrap();
    db.put_notification("mentioned", "ref:2", "msg", "/wt/app")
        .unwrap();
    db.put_notification("status_changed", "ref:3", "msg", "/wt/other")
        .unwrap();
    // Read one to make it not count as unread
    let unread = db.get_unread_notifications().unwrap();
    assert_eq!(unread.len(), 3);
    let app_notification = unread
        .iter()
        .find(|notification| notification.source_ref == "ref:1")
        .expect("the first /wt/app notification remains unread");
    db.mark_notification_read(app_notification.id).unwrap();

    let cfg = crate::config::NotificationsConfig::default();
    let counts = db
        .get_unread_counts_by_worktree(&cfg.counted_unread_kind_names())
        .unwrap();
    // /wt/app has 1 unread, /wt/other has 1 unread
    assert_eq!(counts.get("/wt/app"), Some(&1));
    assert_eq!(counts.get("/wt/other"), Some(&1));
}

#[test]
fn get_alert_counts_by_worktree_filters_by_kind() {
    let db = db();
    // Create various notification types
    db.put_notification("assigned", "ref:1", "msg", "/wt/app")
        .unwrap(); // not an alert
    db.put_notification("test_failed", "ref:2", "tests failed", "/wt/app")
        .unwrap();
    db.put_notification("agent_failed", "ref:3", "agent died", "/wt/app")
        .unwrap();
    db.put_notification("process_failed", "ref:4", "cargo died", "/wt/other")
        .unwrap();
    db.put_notification("log_error", "ref:5", "error log", "/wt/other")
        .unwrap(); // NOT an alert — log errors are quiet Info
    db.put_notification("assigned", "ref:6", "msg", "/wt/other")
        .unwrap(); // not an alert

    let cfg = crate::config::NotificationsConfig::default();
    let counts = db
        .get_alert_counts_by_worktree(&cfg.alert_kind_names())
        .unwrap();
    // /wt/app has 2 alerts (test_failed + agent_failed)
    // /wt/other has 1 alert (process_failed) — the log_error does NOT count.
    assert_eq!(counts.get("/wt/app"), Some(&2));
    assert_eq!(counts.get("/wt/other"), Some(&1));
}

#[test]
fn process_failed_alerts_process_exited_is_info_only() {
    let db = db();
    let cfg = crate::config::NotificationsConfig::default();
    // A clean task completion: Info — inbox-only, counted by neither badge.
    db.put_notification("process_exited", "make", "make finished", "/wt/app")
        .unwrap();
    // A failure: Alert — counted by both the unread and the alert badge.
    db.put_notification(
        "process_failed",
        "cargo",
        "cargo failed (exit 101)",
        "/wt/app",
    )
    .unwrap();

    let unread = db
        .get_unread_counts_by_worktree(&cfg.counted_unread_kind_names())
        .unwrap();
    assert_eq!(
        unread.get("/wt/app"),
        Some(&1),
        "only the Alert counts toward unread; process_exited is Info"
    );

    let alerts = db
        .get_alert_counts_by_worktree(&cfg.alert_kind_names())
        .unwrap();
    assert_eq!(
        alerts.get("/wt/app"),
        Some(&1),
        "only process_failed is an alert"
    );
}

#[test]
fn empty_kind_set_yields_no_counts() {
    let db = db();
    db.put_notification("test_failed", "ref", "boom", "/wt/app")
        .unwrap();
    assert!(
        db.get_alert_counts_by_worktree(&[]).unwrap().is_empty(),
        "no kinds → no flag"
    );
}

#[test]
fn config_demotion_reclassifies_counts_live() {
    let db = db();
    db.put_notification("test_failed", "ref", "boom", "/wt/app")
        .unwrap();
    let mut cfg = crate::config::NotificationsConfig::default();
    // Demote test_failed to notice: it drops out of the alert badge but stays
    // in the neutral unread count — no stored row changed.
    cfg.priority.insert("test_failed".into(), "notice".into());
    assert!(
        db.get_alert_counts_by_worktree(&cfg.alert_kind_names())
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db.get_unread_counts_by_worktree(&cfg.counted_unread_kind_names())
            .unwrap()
            .get("/wt/app"),
        Some(&1)
    );
}

// ── Suite C: container_events audit trail ──────────────────────────────

#[test]
fn container_events_round_trip() {
    let db = db();
    db.insert_container_event("/wt/feat", 1000, "exec", Some("cargo build"), None)
        .unwrap();
    db.insert_container_event("/wt/feat", 2000, "exec", Some("git status"), Some(0))
        .unwrap();
    db.insert_container_event("/wt/other", 3000, "die", None, Some(1))
        .unwrap();

    let events = db.container_events("/wt/feat", 10).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].ts, 2000, "newest first");
    assert_eq!(events[1].kind, "exec");
    assert_eq!(events[1].detail.as_deref(), Some("cargo build"));

    let other = db.container_events("/wt/other", 10).unwrap();
    assert_eq!(other.len(), 1);
    assert_eq!(other[0].exit_code, Some(1));
}

#[test]
fn container_events_prune_removes_old() {
    let db = db();
    let now = crate::util::now();
    db.insert_container_event("/wt/feat", now - 86400, "exec", Some("old"), None)
        .unwrap();
    db.insert_container_event("/wt/feat", now - 100, "exec", Some("recent"), None)
        .unwrap();
    db.insert_container_event("/wt/feat", now, "exec", Some("now"), None)
        .unwrap();
    db.prune_container_events(3600).unwrap();
    let remaining = db.container_events("/wt/feat", 10).unwrap();
    assert_eq!(remaining.len(), 2, "only the 24h-old row should be pruned");
    assert!(
        remaining.iter().all(|e| e.detail.as_deref() != Some("old")),
        "old event must not appear in results"
    );
}

#[test]
fn container_events_limit_honoured() {
    let db = db();
    for i in 0..15i64 {
        db.insert_container_event("/wt/feat", i, "exec", None, None)
            .unwrap();
    }
    let ten = db.container_events("/wt/feat", 10).unwrap();
    assert_eq!(ten.len(), 10);
}

#[test]
fn loc_cache_entry_returns_value_and_timestamp() {
    let db = db();
    // Cold cache misses.
    assert!(db.get_loc_cache_entry("/wt").unwrap().is_none());
    let report = crate::loc::LocReport::total_only(4242);
    let json = serde_json::to_string(&report).unwrap();
    db.put_loc_cache("/wt", report.total_code, &json).unwrap();
    let (got_json, fetched_at) = db.get_loc_cache_entry("/wt").unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<crate::loc::LocReport>(&got_json).unwrap(),
        report
    );
    assert!(fetched_at > 0, "fetch timestamp is stamped for TTL refresh");
    // A different worktree is isolated.
    assert!(db.get_loc_cache_entry("/other").unwrap().is_none());
}

#[test]
fn put_worktree_records_folder_id_and_remote_location() {
    let db = db();
    db.put_workspace("/x/app", "app", "repo").unwrap();
    let folder = db.create_folder("/x/app", "Features").unwrap();

    // Inserting with a folder_id + remote location persists both.
    db.put_worktree(
        "app/feat",
        "/x/app",
        "/wt/feat",
        "tg/feat",
        Some(r#"{"host":"box"}"#),
        Some(folder),
    )
    .unwrap();
    assert_eq!(
        db.location_for("/wt/feat").unwrap().as_deref(),
        Some(r#"{"host":"box"}"#)
    );

    // COALESCE(?8, folder_id): a later upsert with folder_id=None keeps the
    // existing folder association rather than clearing it.
    db.put_worktree("app/feat", "/x/app", "/wt/feat", "tg/feat", None, None)
        .unwrap();
    let fid: Option<i64> = db
        .conn
        .query_row(
            "SELECT folder_id FROM worktrees WHERE worktree=?1",
            params!["/wt/feat"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fid, Some(folder), "upsert with None preserves folder_id");
}

#[test]
fn put_worktree_repairs_an_unknown_creation_timestamp() {
    let db = db();
    db.put_worktree("app/feat", "/x/app", "/wt/feat", "tg/feat", None, None)
        .unwrap();
    db.conn
        .execute(
            "UPDATE worktrees SET created_at=0 WHERE worktree=?1",
            params!["/wt/feat"],
        )
        .unwrap();

    let before = crate::util::now();
    db.put_worktree("app/feat", "/x/app", "/wt/feat", "tg/feat", None, None)
        .unwrap();
    let created_at: i64 = db
        .conn
        .query_row(
            "SELECT created_at FROM worktrees WHERE worktree=?1",
            params!["/wt/feat"],
            |row| row.get(0),
        )
        .unwrap();
    let after = crate::util::now();
    assert!(created_at >= before && created_at <= after);
}

#[test]
fn env_name_set_get_and_effective_precedence() {
    let db = db();
    db.put_workspace("/x/app", "app", "repo").unwrap();
    db.put_worktree("app/feat", "/x/app", "/wt/feat", "tg/feat", None, None)
        .unwrap();

    // Unset → None at every level.
    assert_eq!(db.worktree_env("/wt/feat").unwrap(), None);
    assert_eq!(db.workspace_env("/x/app").unwrap(), None);
    assert_eq!(db.effective_env("/wt/feat", "/x/app"), None);

    // Workspace-level selection is the fallback.
    db.set_workspace_env("/x/app", "company-k8s").unwrap();
    assert_eq!(
        db.workspace_env("/x/app").unwrap().as_deref(),
        Some("company-k8s")
    );
    assert_eq!(
        db.effective_env("/wt/feat", "/x/app").as_deref(),
        Some("company-k8s")
    );

    // A worktree-level selection wins over the workspace default.
    db.set_worktree_env("/wt/feat", "datonya").unwrap();
    assert_eq!(
        db.effective_env("/wt/feat", "/x/app").as_deref(),
        Some("datonya")
    );

    // Clearing the worktree falls back to the workspace; whitespace clears.
    db.set_worktree_env("/wt/feat", "   ").unwrap();
    assert_eq!(db.worktree_env("/wt/feat").unwrap(), None);
    assert_eq!(
        db.effective_env("/wt/feat", "/x/app").as_deref(),
        Some("company-k8s")
    );

    // Clearing the workspace too → fully unset.
    db.set_workspace_env("/x/app", "").unwrap();
    assert_eq!(db.effective_env("/wt/feat", "/x/app"), None);
}

#[test]
fn migrate_v6_skips_extra_kind_rows_with_empty_name() {
    // A legacy tab_layout where one row has an empty tab_name (the `continue`
    // branch) and another session has no recorded active_tab (active_idx
    // defaults to 0). Exercises the migration's edge branches.
    let dir = std::env::temp_dir().join(format!("tg-db-mig6e-{}", std::process::id()));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.sqlite");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"
            PRAGMA user_version = 5;
            CREATE TABLE tab_layout (
              session_name TEXT, tab_name TEXT, kind TEXT, worktree TEXT,
              pane_tree TEXT, ordinal INTEGER, focused_pane INTEGER,
              PRIMARY KEY (session_name, tab_name));
            CREATE TABLE session_state (
              session_name TEXT PRIMARY KEY, active_tab TEXT, updated_at INTEGER);
            INSERT INTO tab_layout VALUES
              ('/r', '',         'home',     '/r',       '{"leaf":0}', 0, 0),
              ('/r', 'app/home', 'home',     '/r',       '{"leaf":1}', 1, 0);
            "#,
        )
        .unwrap();
    }
    let db = Db::open_at(&path).unwrap();
    let groups = db.groups_for_session("/r").unwrap();
    // Only the named row produced a group; the empty-name row was skipped.
    assert_eq!(
        groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
        vec!["app/home"]
    );
    // No active marker recorded → group active_tab defaulted to 0.
    assert_eq!(groups[0].active_tab, 0);
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn migrate_v6_keeps_legacy_table_when_a_row_fails_to_decode() {
    // THE-3457: a legacy row whose focused_pane is non-numeric TEXT used to be
    // silently skipped, after which `DROP TABLE tab_layout` lost it for good.
    // A decode error must abort the migration and keep the legacy table.
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("db.sqlite");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"
            PRAGMA user_version = 5;
            CREATE TABLE tab_layout (
              session_name TEXT, tab_name TEXT, kind TEXT, worktree TEXT,
              pane_tree TEXT, ordinal INTEGER, focused_pane INTEGER,
              PRIMARY KEY (session_name, tab_name));
            CREATE TABLE session_state (
              session_name TEXT PRIMARY KEY, active_tab TEXT, updated_at INTEGER);
            INSERT INTO tab_layout VALUES
              ('/r', 'app/good', 'branch', '/r/good', '{"leaf":0}', 0, 0),
              ('/r', 'app/bad',  'branch', '/r/bad',  '{"leaf":1}', 1, 'not-a-number');
            "#,
        )
        .unwrap();
    }
    let db = Db::open_at(&path).unwrap();
    drop(db);
    let conn = Connection::open(&path).unwrap();
    let legacy: i64 = conn
        .query_row("SELECT COUNT(*) FROM tab_layout", [], |r| r.get(0))
        .unwrap();
    assert_eq!(legacy, 2, "legacy tab_layout must survive a decode failure");
}

#[test]
fn v82_preserves_legacy_pr_row_when_identity_key_belongs_to_another_checkout() {
    // THE-3457: the new key can already belong to a different checkout's
    // legacy PR row, even when that row has no PR URL to disambiguate it.
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("db.sqlite");
    drop(Db::open_at(&path).unwrap());

    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version=81;
             INSERT INTO pr_queue
               (key,repo_root,number,branch,forge,status,queued_at,updated_at,
                pr_url,forge_host,project,checkout_gen)
             VALUES
               ('/src/r#github:github.com/acme/repo#7',
                '/src/r#github:github.com/acme/repo',7,'other','github','watching',1,1,
                NULL,NULL,NULL,0),
               ('/src/r#7','/src/r',7,'feature','github','watching',2,2,
                'https://github.com/acme/repo/pull/7',NULL,NULL,0);",
        )
        .unwrap();
    }

    // Opening from v81 runs the full migration ladder, including v82.
    let db = Db::open_at(&path).unwrap();
    let rows: Vec<(String, String, Option<String>, Option<String>)> = {
        let mut stmt = db
            .conn()
            .prepare(
                "SELECT key,status,detail,pr_url FROM pr_queue WHERE number=7 ORDER BY repo_root",
            )
            .unwrap();
        stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    assert_eq!(rows.len(), 2, "both unrelated PR queue rows must survive");
    assert_eq!(rows[0].0, "/src/r#7");
    assert_eq!(rows[0].1, "needs_human");
    assert!(
        rows[0]
            .2
            .as_deref()
            .is_some_and(|detail| detail.contains("collides"))
    );
    assert_eq!(
        rows[0].3.as_deref(),
        Some("https://github.com/acme/repo/pull/7")
    );
    assert_eq!(rows[1].0, "/src/r#github:github.com/acme/repo#7");
    // The occupant has no PR URL either, so v82 holds it for verification.
    assert_eq!(rows[1].1, "needs_human");
    assert_eq!(rows[1].3, None);
}

#[test]
fn migrates_v2_drops_and_recreates_session_tables() {
    // A pre-v3 DB (user_version < 3) with the old per-session schema: the
    // v2→v3 remap drops worktrees/workspaces but preserves the `repos`
    // recents history (the only irreplaceable data).
    let dir = std::env::temp_dir().join(format!("tg-db-v2-{}", std::process::id()));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.sqlite");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"
            PRAGMA user_version = 2;
            CREATE TABLE repos (
              path TEXT PRIMARY KEY, name TEXT, first_seen INTEGER,
              last_opened INTEGER, open_count INTEGER, seq INTEGER);
            INSERT INTO repos(path,name,first_seen,last_opened,open_count,seq)
              VALUES ('/keep','keep',1,1,1,1);
            CREATE TABLE worktrees (worktree TEXT PRIMARY KEY, session_name TEXT);
            CREATE TABLE workspaces (session_name TEXT PRIMARY KEY, name TEXT);
            INSERT INTO worktrees VALUES ('/old','sess');
            "#,
        )
        .unwrap();
    }
    let db = Db::open_at(&path).unwrap();
    // repos recents survived the remap.
    assert!(db.is_known_repo("/keep").unwrap());
    assert_eq!(db.recent_repos(5).unwrap(), vec!["/keep".to_string()]);
    // The pre-v3 worktrees/workspaces rows were dropped & recreated empty.
    assert!(db.worktrees().unwrap().is_empty());
    assert!(db.workspaces().unwrap().is_empty());
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

// --- migration ladder ---------------------------------------------------
// A systematic upgrade harness. Each rung reconstructs a historical DB
// shape that is *derivable from the migration code itself* (the `ver < 3`
// remap, the additive ALTER/CREATE comments, `migrate_tab_layout_v6`),
// opens it through the normal `Db::open_at` path, and asserts:
//   (a) the version stamp reached SCHEMA_VERSION,
//   (b) seeded data survived wherever the migration preserves it,
//   (c) the migrated schema converged EXACTLY to a fresh DB's schema
//       (tables + column sets) — so "migration drift" (a migrated DB
//       missing a column a fresh DB has, or a legacy table lingering)
//       fails loudly.

/// table → column-name set (`sqlite_*` internals excluded). Compared as
/// sets, not ordered lists: additive ALTERs append columns in a different
/// order than a fresh CREATE, which is fine.
fn schema_snapshot(
    conn: &Connection,
) -> std::collections::BTreeMap<String, std::collections::BTreeSet<String>> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master
             WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .unwrap();
    let tables: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .filter_map(|r| r.ok())
        .collect();
    tables
        .into_iter()
        .map(|t| {
            let mut stmt = conn.prepare(&format!("PRAGMA table_info({t})")).unwrap();
            let cols: std::collections::BTreeSet<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            (t, cols)
        })
        .collect()
}

/// Build a legacy DB file from raw SQL (no Db API), open it via the normal
/// migration path, and assert the version stamp + schema convergence with
/// a fresh DB. Returns the tempdir + migrated Db for rung-specific data
/// checks; the caller removes the dir when done.
fn open_ladder_fixture(tag: &str, seed_sql: &str) -> (std::path::PathBuf, Db) {
    let dir = std::env::temp_dir().join(format!("tg-db-ladder-{tag}-{}", std::process::id()));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.sqlite");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(seed_sql).unwrap();
    }
    let db = Db::open_at(&path).unwrap();
    // (a) the version stamp reached the current schema version.
    let ver: i64 = db
        .conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, SCHEMA_VERSION, "rung {tag}: version stamp");
    // (c) the migration-drift gate: exactly the fresh tables + columns.
    let fresh = Db::open_memory().unwrap();
    assert_eq!(
        schema_snapshot(&db.conn),
        schema_snapshot(&fresh.conn),
        "rung {tag}: migrated schema must converge to the fresh schema"
    );
    (dir, db)
}

#[test]
fn ladder_v2_per_session_schema_preserves_repos() {
    // Oldest rung: the pre-v3 per-session schema. The `ver < 3` branch in
    // `init` documents the old shape (worktrees/workspaces keyed by
    // session, repos without `session_name`): the remap drops the session
    // tables and preserves only the `repos` recents history.
    let (dir, db) = open_ladder_fixture(
        "v2",
        r#"
        PRAGMA user_version = 2;
        CREATE TABLE repos (
          path TEXT PRIMARY KEY, name TEXT, first_seen INTEGER,
          last_opened INTEGER, open_count INTEGER, seq INTEGER);
        INSERT INTO repos VALUES ('/keep','keep',1,2,3,4);
        CREATE TABLE worktrees (worktree TEXT PRIMARY KEY, session_name TEXT);
        CREATE TABLE workspaces (session_name TEXT PRIMARY KEY, name TEXT);
        INSERT INTO worktrees VALUES ('/old','sess');
        INSERT INTO workspaces VALUES ('sess','old');
        "#,
    );
    assert!(db.is_known_repo("/keep").unwrap());
    assert_eq!(db.recent_repos(5).unwrap(), vec!["/keep".to_string()]);
    // The per-session tables were dropped and recreated empty.
    assert!(db.worktrees().unwrap().is_empty());
    assert!(db.workspaces().unwrap().is_empty());
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ladder_v5_flat_tab_layout_becomes_groups() {
    // The v5 shape (flat `tab_layout`, extra pages as " ·N" suffixes) from
    // the existing v5 fixture. The v6 transform regroups it; the drift
    // gate additionally proves the legacy table is gone (a fresh DB has
    // no `tab_layout`). Detailed transform semantics stay covered by
    // `migrates_v5_tab_layout_into_groups`.
    let (dir, db) = open_ladder_fixture(
        "v5",
        r#"
        PRAGMA user_version = 5;
        CREATE TABLE tab_layout (
          session_name TEXT, tab_name TEXT, kind TEXT, worktree TEXT,
          pane_tree TEXT, ordinal INTEGER, focused_pane INTEGER,
          PRIMARY KEY (session_name, tab_name));
        CREATE TABLE session_state (
          session_name TEXT PRIMARY KEY, active_tab TEXT, updated_at INTEGER);
        INSERT INTO tab_layout VALUES
          ('/r', 'app/home', 'home',     '/r',       '{"leaf":0}', 0, 0),
          ('/r', 'app/feat', 'worktree', '/wt/feat', '{"leaf":1}', 1, 1);
        INSERT INTO session_state VALUES ('/r', 'app/feat', 1);
        "#,
    );
    let groups = db.groups_for_session("/r").unwrap();
    assert_eq!(
        groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
        vec!["app/home", "app/feat"]
    );
    assert_eq!(db.active_tab("/r").unwrap().as_deref(), Some("app/feat"));
    let tabs = db.group_tabs_for_session("/r").unwrap();
    assert_eq!(tabs.len(), 2, "one migrated tab per legacy row");
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ladder_v7_worktrees_position_backfilled_from_creation_order() {
    // Pre-v8 worktrees: the v3-era column set — the `location`,
    // `sandbox_backend` and `position` ALTER comments in `init` document
    // that those columns did not exist yet. The migration must ALTER the
    // missing columns in and backfill `position` by (created_at, worktree)
    // without losing any row data.
    let (dir, db) = open_ladder_fixture(
        "v7",
        r#"
        PRAGMA user_version = 7;
        CREATE TABLE worktrees (
          worktree TEXT PRIMARY KEY, session_name TEXT, tab_name TEXT,
          repo_path TEXT, branch TEXT, agent TEXT, created_at INTEGER);
        INSERT INTO worktrees VALUES
          ('/wt/b', 's', 'app/b', '/r', 'tg/b', '', 200),
          ('/wt/c', 's', 'app/c', '/r', 'tg/c', '', 100),
          ('/wt/a', 's', 'app/a', '/r', 'tg/a', '', 100);
        "#,
    );
    let wts = db.worktrees().unwrap();
    let order: Vec<&str> = wts.iter().map(|w| w.worktree.as_str()).collect();
    assert_eq!(
        order,
        vec!["/wt/a", "/wt/c", "/wt/b"],
        "backfill ranks by created_at with path as the tie-breaker"
    );
    assert_eq!(
        wts.iter().map(|w| w.position).collect::<Vec<_>>(),
        vec![0, 1, 2],
        "backfill assigns dense, collision-free positions"
    );
    // Pre-existing row data survived the ALTERs.
    assert_eq!(wts[0].branch, "tg/a");
    assert_eq!(wts[0].repo_root, "/r");
    assert_eq!(wts[0].tab_name, "app/a");
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ladder_v13_group_tabs_gain_pane_columns() {
    // Pre-v14 group_tabs: the current CREATE minus the four additive
    // columns (`pane_cwds` v14, `pane_cmds` v15, `pane_sessions` v23,
    // `scrollback_snapshot` v29) — each ALTER comment documents that the
    // column is absent on older rows. Legacy rows must survive with the new
    // columns reading empty (the "old snapshot restores unchanged" path).
    let (dir, db) = open_ladder_fixture(
        "v13",
        r#"
        PRAGMA user_version = 13;
        CREATE TABLE tab_groups (
          session_name TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL,
          worktree TEXT NOT NULL, ordinal INTEGER NOT NULL,
          active_tab INTEGER NOT NULL DEFAULT 0,
          PRIMARY KEY (session_name, name));
        CREATE TABLE group_tabs (
          session_name TEXT NOT NULL, group_name TEXT NOT NULL,
          ordinal INTEGER NOT NULL, title TEXT NOT NULL,
          pane_tree TEXT NOT NULL, focused_pane INTEGER NOT NULL DEFAULT 0,
          PRIMARY KEY (session_name, group_name, ordinal));
        INSERT INTO tab_groups VALUES ('/r', 'app/feat', 'branch', '/wt/feat', 0, 0);
        INSERT INTO group_tabs VALUES ('/r', 'app/feat', 0, '1', '{"leaf":7}', 7);
        "#,
    );
    let groups = db.groups_for_session("/r").unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].worktree, "/wt/feat");
    let tabs = db.group_tabs_for_session("/r").unwrap();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].pane_tree, r#"{"leaf":7}"#);
    assert_eq!(tabs[0].focused_pane, 7);
    // The ALTERed columns read back as empty (NULL → default) on legacy rows.
    assert_eq!(tabs[0].pane_cwds, "");
    assert_eq!(tabs[0].pane_cmds, "");
    assert_eq!(tabs[0].pane_sessions, "");
    assert_eq!(tabs[0].scrollback_snapshot, "");
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ladder_v15_workspaces_position_backfilled_from_recency() {
    // Pre-v16 workspaces (the existing v15 fixture shape): no `position`,
    // `kind` or `env_name` — all three are additive ALTERs. `position`
    // backfills from `last_active DESC` so the first post-upgrade launch
    // keeps the old recency order.
    let (dir, db) = open_ladder_fixture(
        "v15",
        r#"
        PRAGMA user_version = 15;
        CREATE TABLE workspaces (
          repo_path TEXT PRIMARY KEY, name TEXT,
          created_at INTEGER, last_active INTEGER);
        INSERT INTO workspaces VALUES
          ('/old',    'old',    1, 100),
          ('/newest', 'newest', 1, 300),
          ('/mid',    'mid',    1, 200);
        "#,
    );
    let ws = db.workspaces().unwrap();
    let order: Vec<&str> = ws.iter().map(|w| w.repo_path.as_str()).collect();
    assert_eq!(
        order,
        vec!["/newest", "/mid", "/old"],
        "position 0 = most-recently-active"
    );
    // The ALTERed `kind` reads back as the repo default on legacy rows.
    assert!(ws.iter().all(|w| w.kind == "repo"));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ladder_v21_gains_merge_queue_forwards_pool_and_registers() {
    // Pre-v22: `merge_queue` (v22), `group_tabs.pane_sessions` (v23),
    // `forwards` (v24), the pool tables + `provider_sandbox_id` (v26) and
    // `registers` (v27) don't exist yet — every one is an additive
    // CREATE/ALTER, so the old shape is exactly "current minus those".
    // Seed cache rows to prove data survives, then exercise each
    // newly-created table through the normal API.
    let (dir, db) = open_ladder_fixture(
        "v21",
        r#"
        PRAGMA user_version = 21;
        CREATE TABLE repos (
          path TEXT PRIMARY KEY, name TEXT, first_seen INTEGER,
          last_opened INTEGER, open_count INTEGER DEFAULT 0,
          seq INTEGER DEFAULT 0, session_name TEXT);
        INSERT INTO repos(path,name,first_seen,last_opened,open_count,seq)
          VALUES ('/keep','keep',1,1,1,1);
        CREATE TABLE pr_cache (
          worktree TEXT PRIMARY KEY, branch TEXT, json TEXT, fetched_at INTEGER);
        INSERT INTO pr_cache VALUES ('/wt/x','tg/x','{"number":1}',42);
        "#,
    );
    // Seeded data survived.
    assert!(db.is_known_repo("/keep").unwrap());
    let (json, at) = db.get_pr_cache("/wt/x").unwrap().unwrap();
    assert_eq!((json.as_str(), at), (r#"{"number":1}"#, 42));
    // Every post-v21 table is usable through the normal API.
    db.enqueue_merge("/wt/x", "tg/x", "main").unwrap();
    assert_eq!(db.list_merge_queue().unwrap().len(), 1);
    db.upsert_forward("/wt/x", 3000, 3000, "http://127.0.0.1:3000")
        .unwrap();
    assert_eq!(db.list_forwards().unwrap().len(), 1);
    db.insert_pool_spare("keep-pool-1", "/keep", "sprites")
        .unwrap();
    assert_eq!(db.pool_spares_for("/keep", "sprites").unwrap().len(), 1);
    db.put_register('a', "migrated").unwrap();
    assert_eq!(
        db.all_registers().unwrap(),
        vec![('a', "migrated".to_string())]
    );
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

// --- open fast path ---------------------------------------------------------

#[test]
fn open_mode_is_fast_on_current_or_newer_schema() {
    // `user_version` is stamped only after a full init completes, so
    // `on_disk >= current` proves the schema batch already ran. The schema is
    // additive by construction, so an older binary tolerates a newer on-disk
    // schema. Only `on_disk < current` (fresh or genuinely stale) takes Full.
    assert_eq!(open_mode(0, SCHEMA_VERSION), OpenMode::Full);
    assert_eq!(
        open_mode(SCHEMA_VERSION - 1, SCHEMA_VERSION),
        OpenMode::Full
    );
    assert_eq!(open_mode(SCHEMA_VERSION, SCHEMA_VERSION), OpenMode::Fast);
    assert_eq!(
        open_mode(SCHEMA_VERSION + 1, SCHEMA_VERSION),
        OpenMode::Fast
    );
}

/// A pipeline-shaped dispatch for the claim tests.
fn claim_new<'a>(
    issue: &'a str,
    wt: &'a str,
    stage: &'a str,
    artifact: &'a str,
) -> crate::issue::NewDispatch<'a> {
    let mut n = crate::issue::NewDispatch::new(issue, wt, "coder");
    n.stage = Some(stage);
    n.artifact_path = Some(artifact);
    n
}

#[test]
fn only_one_monitor_can_hold_the_pipeline_lease() {
    let db = Db::open_memory().unwrap();
    assert!(
        db.acquire_pipeline_lease("lead", "monitor-a", 300)
            .unwrap()
            .is_ok()
    );
    // A second monitor is refused and told who holds it — the check that stops
    // two Leads filling the same slots.
    let who = db
        .acquire_pipeline_lease("lead", "monitor-b", 300)
        .unwrap()
        .expect_err("a live lease must not be stealable");
    assert_eq!(who, "monitor-a");
    // The holder may renew its own lease (heartbeat).
    assert!(
        db.acquire_pipeline_lease("lead", "monitor-a", 300)
            .unwrap()
            .is_ok()
    );
    let (owner, remaining) = db.pipeline_lease_holder("lead").unwrap().unwrap();
    assert_eq!(owner, "monitor-a");
    assert!(remaining > 0);
    // Releasing is owner-scoped: monitor-b cannot drop someone else's lease.
    assert!(!db.release_pipeline_lease("lead", "monitor-b").unwrap());
    assert!(db.release_pipeline_lease("lead", "monitor-a").unwrap());
    // Now it is free.
    assert!(db.pipeline_lease_holder("lead").unwrap().is_none());
    assert!(
        db.acquire_pipeline_lease("lead", "monitor-b", 300)
            .unwrap()
            .is_ok()
    );
}

#[test]
fn an_expired_lease_is_taken_over_without_a_human() {
    // A crashed monitor must not wedge the pipeline forever: its claim lapses.
    let db = Db::open_memory().unwrap();
    db.conn
        .execute(
            "INSERT INTO pipeline_leases (name, owner, acquired_at_ms, expires_at_ms)
             VALUES ('lead', 'crashed-monitor', 1, 1)",
            [],
        )
        .unwrap();
    assert!(
        db.pipeline_lease_holder("lead").unwrap().is_none(),
        "an expired lease belongs to nobody"
    );
    assert!(
        db.acquire_pipeline_lease("lead", "fresh-monitor", 300)
            .unwrap()
            .is_ok(),
        "an expired lease must be takeable"
    );
    assert_eq!(
        db.pipeline_lease_holder("lead").unwrap().unwrap().0,
        "fresh-monitor"
    );
}

#[test]
fn claim_refuses_a_second_row_for_work_already_open() {
    let db = Db::open_memory().unwrap();
    let first = db
        .claim_dispatch(claim_new("linear:A-1", "/wt/a", "code", "c1.md"), 3, None)
        .unwrap()
        .expect("first claim is granted");
    // The same work again — the read-modify-write a supervisor would otherwise
    // race on. Refused, naming the row to reconcile.
    let again = db
        .claim_dispatch(claim_new("linear:A-1", "/wt/a", "code", "c1.md"), 3, None)
        .unwrap();
    match again {
        Err(crate::pipeline_claim::ClaimDecision::DuplicateOf { id, .. }) => assert_eq!(id, first),
        other => panic!("expected a duplicate refusal, got {other:?}"),
    }
    // Refusing must not have written a row.
    assert_eq!(db.list_dispatches().unwrap().len(), 1);
}

#[test]
fn prefixed_and_unprefixed_claims_share_the_admitted_row_and_artifact() {
    let db = Db::open_memory().unwrap();
    let mut first = crate::issue::NewDispatch::new("linear:THE-74", "/wt/a", "coder");
    first.stage = Some("architect");
    let id = db.claim_dispatch(first, 3, None).unwrap().unwrap();

    let mut alias = crate::issue::NewDispatch::new("THE-74", "/wt/a", "coder");
    alias.stage = Some("architect");
    assert!(matches!(
        db.claim_dispatch(alias, 3, None).unwrap(),
        Err(crate::pipeline_claim::ClaimDecision::DuplicateOf { id: duplicate, .. })
            if duplicate == id
    ));

    let rows = db.list_dispatch_roster().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].artifact_path.as_deref(),
        Some(crate::pipeline_run::artifact_path("linear:THE-74", "architect", id).as_str())
    );

    let mut alias_stage = crate::issue::NewDispatch::new("THE-74", "/wt/a", "reviewer");
    alias_stage.stage = Some("code");
    alias_stage.parent_id = Some(id);
    let review_id = db.claim_dispatch(alias_stage, 3, None).unwrap().unwrap();
    let review = db.get_dispatch(review_id).unwrap().unwrap();
    let review_artifact = review.artifact_path.unwrap();
    assert_eq!(
        review_artifact,
        crate::pipeline_run::artifact_path("linear:THE-74", "code", review_id)
    );
}

#[test]
fn unprefixed_admission_uses_provider_identity_from_a_prior_terminal_row() {
    use crate::issue::{AgentDispatchStatus as S, NewDispatch};
    let db = Db::open_memory().unwrap();
    let mut first = NewDispatch::new("linear:THE-74", "/wt/old", "coder");
    first.stage = Some("code");
    let first_id = db.claim_dispatch(first, 3, None).unwrap().unwrap();
    db.update_dispatch_status(first_id, S::Done).unwrap();

    let mut alias = NewDispatch::new("THE-74", "/wt/new", "reviewer");
    alias.stage = Some("review");
    let alias_id = db.claim_dispatch(alias, 3, None).unwrap().unwrap();
    let alias_row = db.get_dispatch(alias_id).unwrap().unwrap();
    assert_eq!(alias_row.issue_id, "linear:THE-74");
    assert_eq!(
        alias_row.artifact_path.as_deref(),
        Some(crate::pipeline_run::artifact_path("linear:THE-74", "review", alias_id).as_str())
    );
}

#[test]
fn separate_providers_remain_distinct_roster_identities() {
    let db = Db::open_memory().unwrap();
    let mut linear = crate::issue::NewDispatch::new("linear:THE-74", "/wt/a", "coder");
    linear.stage = Some("code");
    let linear_id = db.claim_dispatch(linear, 3, None).unwrap().unwrap();

    let mut jira = crate::issue::NewDispatch::new("jira:THE-74", "/wt/a", "coder");
    jira.stage = Some("code");
    let jira_id = db.claim_dispatch(jira, 3, None).unwrap().unwrap();
    let rows = db.list_dispatch_roster().unwrap();

    assert_eq!(rows.len(), 2);
    assert_ne!(
        db.get_dispatch(linear_id).unwrap().unwrap().artifact_path,
        db.get_dispatch(jira_id).unwrap().unwrap().artifact_path
    );
}

#[test]
fn claim_allows_parallel_chunks_but_enforces_the_stage_budget() {
    let db = Db::open_memory().unwrap();
    for c in ["c1.md", "c2.md", "c3.md"] {
        db.claim_dispatch(claim_new("linear:A-1", "/wt/a", "code", c), 3, None)
            .unwrap()
            .unwrap_or_else(|d| panic!("chunk {c} should be granted: {}", d.reason()));
    }
    // Budget of 3 is now full; a fourth distinct chunk is refused on capacity,
    // not on duplication.
    let d = db
        .claim_dispatch(claim_new("linear:A-1", "/wt/a", "code", "c4.md"), 3, None)
        .unwrap()
        .expect_err("the stage is full");
    assert!(
        matches!(
            d,
            crate::pipeline_claim::ClaimDecision::AtCapacity { limit: 3, .. }
        ),
        "{d:?}"
    );
    assert_eq!(db.list_dispatches().unwrap().len(), 3);
}

#[test]
fn chunk_claim_fails_closed_for_unreadable_active_scope_and_leaves_no_row() {
    let db = Db::open_memory().unwrap();
    let sibling = db
        .put_agent_dispatch(crate::issue::NewDispatch {
            chunk_path: Some("missing.md"),
            ..crate::issue::NewDispatch::new("linear:A-1", "/wt/shared", "code")
        })
        .unwrap();
    let prepared = crate::pipeline_chunk::PreparedChunkAdmission {
        path: "incoming.md".into(),
        scope: crate::pipeline_chunk::ChunkScope {
            files: vec!["src/a.rs".into()],
            ..Default::default()
        },
        siblings: vec![crate::pipeline_chunk::PreparedSiblingScope {
            row: sibling,
            path: "missing.md".into(),
            scope: Some(Err("No such file".into())),
        }],
    };
    let result = db
        .claim_dispatch_admitted(
            crate::issue::NewDispatch {
                chunk_path: Some("incoming.md"),
                ..claim_new("linear:A-1", "/wt/shared", "code", "incoming.md")
            },
            3,
            None,
            Some(&prepared),
            None,
        )
        .unwrap();
    let refusal = result.unwrap_err();
    assert!(matches!(
        refusal,
        crate::db_dispatch::DispatchAdmissionDecision::ScopeRefused(_)
    ));
    assert!(format!("{refusal:?}").contains("missing.md"));
    assert!(format!("{refusal:?}").contains(&sibling.to_string()));
    assert_eq!(
        db.list_dispatches().unwrap().len(),
        1,
        "refused admission must not insert a row"
    );
}

#[test]
fn chunk_claim_fails_closed_when_scope_overlap_cannot_be_proven() {
    let db = Db::open_memory().unwrap();
    let sibling = db
        .claim_dispatch_admitted(
            crate::issue::NewDispatch {
                chunk_path: Some("sibling.md"),
                ..claim_new("linear:A-1", "/wt/shared", "code", "sibling.md")
            },
            3,
            None,
            Some(&crate::pipeline_chunk::PreparedChunkAdmission {
                path: "sibling.md".into(),
                scope: crate::pipeline_chunk::ChunkScope {
                    files: vec!["src/../unknown.rs".into()],
                    ..Default::default()
                },
                siblings: vec![],
            }),
            None,
        )
        .unwrap()
        .unwrap();
    let prepared = crate::pipeline_chunk::PreparedChunkAdmission {
        path: "incoming.md".into(),
        scope: crate::pipeline_chunk::ChunkScope {
            files: vec!["src/new.rs".into()],
            ..Default::default()
        },
        siblings: vec![crate::pipeline_chunk::PreparedSiblingScope {
            row: sibling,
            path: "sibling.md".into(),
            scope: Some(Ok(crate::pipeline_chunk::ChunkScope {
                files: vec!["docs/claimed-by-stale-file.rs".into()],
                ..Default::default()
            })),
        }],
    };
    let refusal = db
        .claim_dispatch_admitted(
            crate::issue::NewDispatch {
                chunk_path: Some("incoming.md"),
                ..claim_new("linear:A-1", "/wt/shared", "code", "incoming.md")
            },
            3,
            None,
            Some(&prepared),
            None,
        )
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        refusal,
        crate::db_dispatch::DispatchAdmissionDecision::ScopeRefused(_)
    ));
    let reason = format!("{refusal:?}");
    assert!(reason.contains("could not be proven"), "{reason}");
    assert_eq!(db.list_dispatches().unwrap().len(), 1);
}

#[test]
fn forced_chunk_overlap_requires_and_records_a_reason() {
    let db = Db::open_memory().unwrap();
    db.put_agent_dispatch(crate::issue::NewDispatch {
        chunk_path: Some("one.md"),
        ..crate::issue::NewDispatch::new("linear:A-1", "/wt/shared", "code")
    })
    .unwrap();
    let prepared = crate::pipeline_chunk::PreparedChunkAdmission {
        path: "two.md".into(),
        scope: crate::pipeline_chunk::ChunkScope {
            files: vec!["src/shared.rs".into()],
            ..Default::default()
        },
        siblings: vec![],
    };
    let result = db
        .claim_dispatch_admitted(
            crate::issue::NewDispatch {
                chunk_path: Some("two.md"),
                ..claim_new("linear:A-1", "/wt/shared", "code", "two.md")
            },
            3,
            None,
            Some(&prepared),
            Some("separate ownership reviewed"),
        )
        .unwrap()
        .unwrap();
    // The reason lands in the dispatch NOTES QUEUE, not in the row's own `note`
    // column. `append_dispatch_note` inserts into `agent_dispatch_notes`, which
    // is read back with `dispatch_notes` — `row.note` is an unrelated field and
    // is correctly empty here. The implementation is right; this assertion was
    // reading the wrong place, and it is the branch's own new test, so it had
    // never passed.
    let notes = db.dispatch_notes(result, None, 0).unwrap();
    assert!(
        notes
            .iter()
            .any(|n| n.text.contains("separate ownership reviewed")),
        "the override reason must be recorded on the row's note queue: {notes:?}"
    );
    // And it says WHY it is there, not just the operator's words.
    assert!(
        notes.iter().any(|n| n
            .text
            .contains("chunk scope override explicitly authorized")),
        "the note must name the override it records: {notes:?}"
    );
    assert!(
        db.claim_dispatch_admitted(
            crate::issue::NewDispatch {
                chunk_path: Some("three.md"),
                ..claim_new("linear:A-1", "/wt/shared", "code", "three.md")
            },
            3,
            None,
            None,
            Some(" \t"),
        )
        .is_err(),
        "whitespace-only override reason must refuse"
    );
}

#[test]
fn after_satisfaction_is_rechecked_with_status_inside_chunk_admission() {
    let db = Db::open_memory().unwrap();
    let sibling = db
        .put_agent_dispatch(crate::issue::NewDispatch {
            stage: Some("code"),
            chunk_path: Some("chunk-1.md"),
            ..crate::issue::NewDispatch::new("linear:A-1", "/wt/shared", "code")
        })
        .unwrap();
    let mut prepared = crate::pipeline_chunk::PreparedChunkAdmission {
        path: "chunk-2.md".into(),
        scope: crate::pipeline_chunk::ChunkScope {
            after: vec!["chunk-1".into()],
            ..Default::default()
        },
        siblings: vec![crate::pipeline_chunk::PreparedSiblingScope {
            row: sibling,
            path: "chunk-1.md".into(),
            scope: Some(Ok(crate::pipeline_chunk::ChunkScope::default())),
        }],
    };
    let new = || crate::issue::NewDispatch {
        chunk_path: Some("chunk-2.md"),
        ..claim_new("linear:A-1", "/wt/shared", "code", "chunk-2.md")
    };
    let refused = db
        .claim_dispatch_admitted(new(), 3, None, Some(&prepared), None)
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        refused,
        crate::db_dispatch::DispatchAdmissionDecision::ScopeRefused(_)
    ));
    assert_eq!(db.list_dispatches().unwrap().len(), 1);

    db.update_dispatch_status(sibling, crate::issue::AgentDispatchStatus::Done)
        .unwrap();
    prepared.siblings.clear(); // terminal rows do not participate in file scope
    assert!(
        db.claim_dispatch_admitted(new(), 3, None, Some(&prepared), None)
            .unwrap()
            .is_ok()
    );
}

/// Race two callers against separate connections to the same file-backed DB.
/// Opening both handles before the barrier is important: this exercises
/// `claim_dispatch`'s `BEGIN IMMEDIATE` serialization, not database bootstrap.
fn race_dispatch_claims(
    left_issue: &'static str,
    left_artifact: &'static str,
    right_issue: &'static str,
    right_artifact: &'static str,
    limit: u32,
) -> (
    Vec<std::result::Result<i64, crate::pipeline_claim::ClaimDecision>>,
    Vec<crate::issue::AgentDispatch>,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.db");
    drop(Db::open_at(&path).unwrap());
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let handles: Vec<_> = [(left_issue, left_artifact), (right_issue, right_artifact)]
        .into_iter()
        .map(|(issue, artifact)| {
            let path = path.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let db = Db::open_at(&path).unwrap();
                barrier.wait();
                db.claim_dispatch(
                    claim_new(issue, "/wt/shared", "code", artifact),
                    limit,
                    None,
                )
                .unwrap()
            })
        })
        .collect();
    barrier.wait();
    let decisions = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    let rows = Db::open_at(&path).unwrap().list_dispatches().unwrap();
    (decisions, rows)
}

#[test]
fn simultaneous_distinct_claims_cannot_oversubscribe_a_stage() {
    let (decisions, rows) =
        race_dispatch_claims("linear:A-1", "chunk-1.md", "linear:A-2", "chunk-2.md", 1);
    assert_eq!(
        decisions.iter().filter(|d| d.is_ok()).count(),
        1,
        "exactly one claimant gets the sole slot: {decisions:?}"
    );
    assert_eq!(
        decisions
            .iter()
            .filter(|d| matches!(
                d,
                Err(crate::pipeline_claim::ClaimDecision::AtCapacity { .. })
            ))
            .count(),
        1,
        "the loser observes the winner inside the transaction: {decisions:?}"
    );
    assert_eq!(rows.len(), 1, "the refusal must not create a second row");
}

#[test]
fn simultaneous_equivalent_claims_cannot_duplicate_an_artifact() {
    let (decisions, rows) =
        race_dispatch_claims("linear:A-1", "chunk-1.md", "linear:A-1", "chunk-1.md", 2);
    assert_eq!(
        decisions.iter().filter(|d| d.is_ok()).count(),
        1,
        "exactly one equivalent claim is granted: {decisions:?}"
    );
    assert_eq!(
        decisions
            .iter()
            .filter(|d| matches!(
                d,
                Err(crate::pipeline_claim::ClaimDecision::DuplicateOf { .. })
            ))
            .count(),
        1,
        "the loser sees the artifact-aware duplicate: {decisions:?}"
    );
    assert_eq!(rows.len(), 1, "the duplicate refusal must not append a row");
}

fn prepared_scope(path: &str, file: &str) -> crate::pipeline_chunk::PreparedChunkAdmission {
    crate::pipeline_chunk::PreparedChunkAdmission {
        path: path.into(),
        scope: crate::pipeline_chunk::ChunkScope {
            files: vec![file.into()],
            ..Default::default()
        },
        siblings: vec![],
    }
}

/// File-backed two-connection race for the combined scope + slot + insert
/// decision. A loser refreshes the roster facts outside the transaction, just
/// as the host does, then retries against the winner's normalized scope.
fn race_chunk_admissions(
    right_file: &'static str,
) -> Vec<std::result::Result<i64, crate::db_dispatch::DispatchAdmissionDecision>> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scope-race.db");
    drop(Db::open_at(&path).unwrap());
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let handles: Vec<_> = [("chunk-1.md", "shared.rs"), ("chunk-2.md", right_file)]
        .into_iter()
        .map(|(chunk, file)| {
            let path = path.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let db = Db::open_at(&path).unwrap();
                let mut prepared = prepared_scope(chunk, file);
                barrier.wait();
                let new = || crate::issue::NewDispatch {
                    chunk_path: Some(chunk),
                    ..claim_new("linear:A-1", "/wt/shared", "code", chunk)
                };
                let mut result = db
                    .claim_dispatch_admitted(new(), 3, None, Some(&prepared), None)
                    .unwrap();
                if let Err(crate::db_dispatch::DispatchAdmissionDecision::RetryScopeSnapshot {
                    row,
                    path,
                }) = &result
                {
                    let (stale_row, stale_path) = (*row, path.clone());
                    let rows = db.list_dispatches().unwrap();
                    prepared.siblings = rows
                        .into_iter()
                        .filter(|r| r.status.is_active())
                        .map(|r| {
                            let other = r.chunk_path.unwrap();
                            let files = if other == "chunk-1.md" {
                                vec!["shared.rs".into()]
                            } else {
                                vec![right_file.into()]
                            };
                            crate::pipeline_chunk::PreparedSiblingScope {
                                row: r.id,
                                path: other,
                                scope: Some(Ok(crate::pipeline_chunk::ChunkScope {
                                    files,
                                    ..Default::default()
                                })),
                            }
                        })
                        .collect();
                    result = db
                        .claim_dispatch_admitted(new(), 3, None, Some(&prepared), None)
                        .unwrap();
                    if matches!(
                        &result,
                        Err(crate::db_dispatch::DispatchAdmissionDecision::ScopeRefused(
                            _
                        ))
                    ) {
                        result = Err(
                            crate::db_dispatch::DispatchAdmissionDecision::RetryScopeSnapshot {
                                row: stale_row,
                                path: stale_path,
                            },
                        );
                    }
                }
                result
            })
        })
        .collect();
    barrier.wait();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let rows = Db::open_at(&path).unwrap().list_dispatches().unwrap();
    assert_eq!(rows.len(), results.iter().filter(|r| r.is_ok()).count());
    results
}

#[test]
fn simultaneous_overlapping_chunk_admissions_grant_exactly_one_and_refuse_the_other() {
    let results = race_chunk_admissions("shared.rs");
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(
                r,
                Err(crate::db_dispatch::DispatchAdmissionDecision::ScopeRefused(reason))
                    if reason.contains("admitted scope snapshot")
            ))
            .count(),
        1,
        "{results:?}"
    );
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(
                r,
                Err(crate::db_dispatch::DispatchAdmissionDecision::RetryScopeSnapshot { .. })
            ))
            .count(),
        0,
        "{results:?}"
    );
}

#[test]
fn simultaneous_disjoint_chunk_admissions_both_fit_the_stage_budget() {
    let results = race_chunk_admissions("other.rs");
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        2,
        "{results:?}"
    );
}

#[test]
fn an_exited_unclosed_row_keeps_holding_its_slot_across_a_monitor_restart() {
    // The runaway in miniature. A monitor dispatches, the worker exits, the
    // monitor dies before closing the row, and a NEW monitor comes up with no
    // memory. Reading live sessions it would see a free stage; reading the
    // roster through `claim_dispatch` it is correctly refused.
    let db = Db::open_memory().unwrap();
    let id = db
        .claim_dispatch(claim_new("linear:A-1", "/wt/a", "code", "c1.md"), 1, None)
        .unwrap()
        .unwrap();
    stamp_current(&db, id, Some(0));
    let d = db
        .claim_dispatch(claim_new("linear:A-1", "/wt/a", "code", "c1.md"), 1, None)
        .unwrap()
        .expect_err("an exited-but-open row must still refuse a re-dispatch");
    assert!(
        matches!(
            d,
            crate::pipeline_claim::ClaimDecision::DuplicateOf { exited: true, .. }
        ),
        "{d:?}"
    );
    // Closing it is what frees the slot — the supervisor's decision, not a
    // side effect of the worker exiting.
    db.update_dispatch_status(id, crate::issue::AgentDispatchStatus::Done)
        .unwrap();
    db.claim_dispatch(claim_new("linear:A-1", "/wt/a", "code", "c1.md"), 1, None)
        .unwrap()
        .expect("once reconciled, the slot is free again");
}

#[test]
fn an_authorized_duplicate_is_recorded_rather_than_refused() {
    let db = Db::open_memory().unwrap();
    db.claim_dispatch(claim_new("linear:A-1", "/wt/a", "code", "c1.md"), 3, None)
        .unwrap()
        .unwrap();
    let id = db
        .claim_dispatch(
            claim_new("linear:A-1", "/wt/a", "code", "c1.md"),
            3,
            Some("re-running chunk 1 after a corrupted commit"),
        )
        .unwrap()
        .expect("an explicit override is granted");
    // The override leaves an audit trail on the new row.
    let notes = db.dispatch_notes(id, None, 0).unwrap();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].text.contains("explicitly authorized"),
        "{:?}",
        notes[0].text
    );
    assert!(notes[0].text.contains("corrupted commit"), "{:?}", notes[0]);
}

#[test]
fn duplicate_override_never_bypasses_capacity_and_requires_a_reason() {
    let db = Db::open_memory().unwrap();
    db.claim_dispatch(claim_new("linear:A-1", "/wt/a", "code", "c1.md"), 1, None)
        .unwrap()
        .unwrap();
    let decision = db
        .claim_dispatch(
            claim_new("linear:A-1", "/wt/a", "code", "c1.md"),
            1,
            Some("intentional retry"),
        )
        .unwrap()
        .expect_err("an override must not create capacity");
    assert!(
        matches!(
            decision,
            crate::pipeline_claim::ClaimDecision::AtCapacity { limit: 1, .. }
        ),
        "{decision:?}"
    );
    assert_eq!(db.list_dispatches().unwrap().len(), 1);
    let error = db
        .claim_dispatch(
            claim_new("linear:A-1", "/wt/a", "code", "c1.md"),
            2,
            Some("   "),
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("non-empty reason"), "{error}");
    assert_eq!(db.list_dispatches().unwrap().len(), 1);
}

#[test]
fn stamping_an_exit_makes_a_running_row_read_as_exited_unverified() {
    let db = Db::open_memory().unwrap();
    let id = db
        .claim_dispatch(claim_new("linear:A-1", "/wt/a", "code", "c1.md"), 3, None)
        .unwrap()
        .unwrap();
    // Before the stamp: status alone says `running`, and liveness agrees.
    let row = db.get_dispatch(id).unwrap().unwrap();
    assert_eq!(
        crate::pipeline_run::row_liveness(&row, crate::util::now_ms()),
        crate::pipeline_run::RowLiveness::Live
    );
    stamp_current(&db, id, Some(0));
    let row = db.get_dispatch(id).unwrap().unwrap();
    assert_eq!(row.exit_code, Some(0));
    assert!(row.exited_at_ms.is_some());
    assert!(
        matches!(
            crate::pipeline_run::row_liveness(&row, crate::util::now_ms()),
            crate::pipeline_run::RowLiveness::ExitedUnverified { .. }
        ),
        "the row must now be distinguishable from a live worker"
    );
}

#[test]
fn duplicate_exit_observers_preserve_the_first_exit_fact() {
    let db = Db::open_memory().unwrap();
    let id = db
        .claim_dispatch(claim_new("linear:A-1", "/wt/a", "code", "c1.md"), 3, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        stamp_current(&db, id, Some(0)),
        crate::issue::ExitStamp::Stamped
    );
    let first = db.get_dispatch(id).unwrap().unwrap();
    assert_eq!(
        stamp_current(&db, id, Some(9)),
        crate::issue::ExitStamp::AlreadyStamped
    );
    let repeated = db.get_dispatch(id).unwrap().unwrap();
    assert_eq!(repeated.exit_code, Some(0));
    assert_eq!(repeated.exited_at_ms, first.exited_at_ms);
}

/// Stamp the exit of a row's CURRENT run (test convenience: production
/// callers stamp the run they resolved, never "whatever is current").
fn stamp_current(db: &Db, id: i64, code: Option<i64>) -> crate::issue::ExitStamp {
    let run = db.dispatch_run_ref(id).unwrap().expect("row exists");
    db.stamp_dispatch_exit(&run, code).unwrap()
}

#[test]
fn identity_less_exit_is_ambiguous_with_two_active_rows_and_never_stamps() {
    use crate::issue::{ExitAttribution, NewDispatch};
    let db = Db::open_memory().unwrap();
    let a = db
        .put_agent_dispatch(NewDispatch::new("linear:E-1", "/wt/shared", "claude"))
        .unwrap();
    let b = db
        .put_agent_dispatch(NewDispatch::new("linear:E-2", "/wt/shared", "claude"))
        .unwrap();
    db.update_dispatch_status(a, crate::issue::AgentDispatchStatus::Running)
        .unwrap();
    db.update_dispatch_status(b, crate::issue::AgentDispatchStatus::Running)
        .unwrap();
    assert_eq!(
        db.dispatch_for_exit("/wt/shared", None).unwrap(),
        ExitAttribution::Ambiguous
    );
    // Closing one makes the other the single unambiguous candidate.
    db.update_dispatch_status(b, crate::issue::AgentDispatchStatus::Done)
        .unwrap();
    assert!(matches!(
        db.dispatch_for_exit("/wt/shared", None).unwrap(),
        ExitAttribution::Legacy(run) if run.id == a
    ));
}

#[test]
fn a_replaced_sessions_exit_is_stale_even_when_the_worktree_has_a_live_row() {
    use crate::issue::{AgentDispatchStatus as S, ExitAttribution, NewDispatch};
    let db = Db::open_memory().unwrap();
    let id = db
        .put_agent_dispatch(NewDispatch {
            session_id: Some("sess-old"),
            ..NewDispatch::new("linear:F-1", "/wt/f", "claude")
        })
        .unwrap();
    db.update_dispatch_status(id, S::Running).unwrap();
    // A retry republishes the row under a new session.
    db.stamp_dispatch_run(id, "sess-new", "f.md").unwrap();
    // The old session's exit names no row: Stale — not the live row in /wt/f.
    assert_eq!(
        db.dispatch_for_exit("/wt/f", Some("sess-old")).unwrap(),
        ExitAttribution::Stale
    );
    assert!(matches!(
        db.dispatch_for_exit("/wt/f", Some("sess-new")).unwrap(),
        ExitAttribution::Exact(run) if run.id == id && run.session_id == "sess-new"
    ));
}

#[test]
fn daemon_sid_exit_never_falls_back_to_a_sessionless_row() {
    use crate::issue::{AgentDispatchStatus as S, ExitAttribution, NewDispatch};
    let db = Db::open_memory().unwrap();
    let id = db
        .put_agent_dispatch(NewDispatch::new("linear:G-1", "/wt/g", "claude"))
        .unwrap();
    db.update_dispatch_status(id, S::Running).unwrap();
    // THE-733: a second plain shell in the worktree reports its own daemon
    // session id; it must not be attributed to the agent's session-less row.
    assert_eq!(
        db.dispatch_for_exit("/wt/g", Some("plain-shell")).unwrap(),
        ExitAttribution::Stale
    );
}

#[test]
fn bound_session_makes_the_agent_exit_exact_and_a_plain_shell_stale() {
    use crate::issue::{AgentDispatchStatus as S, ExitAttribution, ExitStamp, NewDispatch};
    let db = Db::open_memory().unwrap();
    let id = db
        .put_agent_dispatch(NewDispatch::new("linear:G-1", "/wt/g", "claude"))
        .unwrap();
    db.update_dispatch_status(id, S::Running).unwrap();
    let before = db.dispatch_run_ref(id).unwrap().unwrap().run_gen;
    assert!(db.bind_dispatch_session(id, "agent-sess").unwrap());
    // Already bound: a second bind (or an empty id) changes nothing.
    assert!(!db.bind_dispatch_session(id, "other").unwrap());
    assert!(!db.bind_dispatch_session(id, "").unwrap());
    assert!(!db.bind_dispatch_session(99_999, "x").unwrap());
    // A plain shell exiting first does not stamp the agent row.
    assert_eq!(
        db.dispatch_for_exit("/wt/g", Some("plain-shell")).unwrap(),
        ExitAttribution::Stale
    );
    let ExitAttribution::Exact(run) = db.dispatch_for_exit("/wt/g", Some("agent-sess")).unwrap()
    else {
        panic!("the bound session must attribute exactly");
    };
    assert_eq!((run.id, run.run_gen), (id, before + 1));
    assert_eq!(
        db.stamp_dispatch_exit(&run, Some(0)).unwrap(),
        ExitStamp::Stamped
    );
    // A terminal row is never bound.
    let done = db
        .put_agent_dispatch(NewDispatch::new("linear:G-2", "/wt/g2", "claude"))
        .unwrap();
    db.update_dispatch_status(done, S::Done).unwrap();
    assert!(!db.bind_dispatch_session(done, "late").unwrap());
}

#[test]
fn sid_miss_never_matches_a_replaced_or_terminal_row() {
    use crate::issue::{AgentDispatchStatus as S, ExitAttribution, NewDispatch};
    let db = Db::open_memory().unwrap();
    // Replaced run: the row now carries a different non-null session.
    let id = db
        .put_agent_dispatch(NewDispatch {
            session_id: Some("sess-old"),
            ..NewDispatch::new("linear:H-1", "/wt/h", "claude")
        })
        .unwrap();
    db.update_dispatch_status(id, S::Running).unwrap();
    db.stamp_dispatch_run(id, "sess-new", "h.md").unwrap();
    assert_eq!(
        db.dispatch_for_exit("/wt/h", Some("sess-old")).unwrap(),
        ExitAttribution::Stale
    );
    // Session-less TERMINAL row: not re-stamped.
    let done = db
        .put_agent_dispatch(NewDispatch::new("linear:H-2", "/wt/h2", "claude"))
        .unwrap();
    db.update_dispatch_status(done, S::Done).unwrap();
    assert_eq!(
        db.dispatch_for_exit("/wt/h2", Some("daemon-9")).unwrap(),
        ExitAttribution::Stale
    );
}

#[test]
fn republishing_a_run_clears_the_previous_generations_exit_fact() {
    use crate::issue::{AgentDispatchStatus as S, ExitStamp, NewDispatch};
    let db = Db::open_memory().unwrap();
    let id = db
        .put_agent_dispatch(NewDispatch::new("linear:J-1", "/wt/j", "claude"))
        .unwrap();
    db.update_dispatch_status(id, S::Spawning).unwrap();
    db.conn()
        .execute(
            "UPDATE agent_dispatches SET exit_code=1, exited_at_ms=5 WHERE id=?1",
            [id],
        )
        .unwrap();
    db.publish_dispatch_run(id, "sess-j", "j.md").unwrap();
    let row = db.get_dispatch(id).unwrap().unwrap();
    assert_eq!((row.exit_code, row.exited_at_ms), (None, None));
    assert_eq!(stamp_current(&db, id, Some(0)), ExitStamp::Stamped);
    // stamp_dispatch_run clears it too.
    db.stamp_dispatch_run(id, "sess-j2", "j.md").unwrap();
    let row = db.get_dispatch(id).unwrap().unwrap();
    assert_eq!((row.exit_code, row.exited_at_ms), (None, None));
    assert_eq!(stamp_current(&db, id, Some(2)), ExitStamp::Stamped);
}

#[test]
fn worktrees_with_active_dispatch_lists_only_unclosed_work() {
    let db = Db::open_memory().unwrap();
    let open = db
        .claim_dispatch(
            claim_new("linear:A-1", "/wt/open", "code", "c1.md"),
            3,
            None,
        )
        .unwrap()
        .unwrap();
    let closed = db
        .claim_dispatch(
            claim_new("linear:A-2", "/wt/closed", "code", "c2.md"),
            3,
            None,
        )
        .unwrap()
        .unwrap();
    db.update_dispatch_status(closed, crate::issue::AgentDispatchStatus::Done)
        .unwrap();
    let got = db.worktrees_with_active_dispatch().unwrap();
    assert_eq!(got, vec!["/wt/open".to_string()], "{got:?}");
    // An exited-but-open row still counts — that is the whole point of the
    // disk reclaimer's exemption.
    stamp_current(&db, open, Some(0));
    assert_eq!(db.worktrees_with_active_dispatch().unwrap().len(), 1);
}

#[test]
fn schema_refusal_blocks_an_older_build_against_a_newer_database() {
    use crate::db::{ALLOW_OLD_BUILD_ENV, schema_refusal};
    // Equal or older on-disk: nothing to refuse.
    assert!(schema_refusal(57, 57, false).is_none());
    assert!(schema_refusal(50, 57, false).is_none());
    // The incident shape: build v57, database v62.
    let msg = schema_refusal(62, 57, false).expect("a newer database must be refused");
    assert!(msg.contains("v62"), "{msg}");
    assert!(msg.contains("v57"), "{msg}");
    // The message must be actionable, not just a diagnosis: it names the fix
    // AND the daemon/CLI same-build requirement that made the incident hard to
    // see from `--version` alone.
    assert!(msg.contains("Refusing to run"), "{msg}");
    assert!(msg.contains("rebuild") || msg.contains("Rebuild"), "{msg}");
    assert!(msg.contains("daemon"), "{msg}");
    assert!(msg.contains(ALLOW_OLD_BUILD_ENV), "{msg}");
    // The override is the only way through, and it is explicit.
    assert!(schema_refusal(62, 57, true).is_none());
}

#[test]
fn schema_refusal_points_at_the_upgrade_help_page() {
    let msg = crate::db::schema_refusal(62, 57, false).expect("a newer database must be refused");
    assert!(
        msg.contains("the `upgrading-and-uninstalling` help page"),
        "{msg}"
    );
    assert!(
        msg.contains("docs/help/upgrading-and-uninstalling.md"),
        "{msg}"
    );
    assert!(
        msg.contains("Upgrade, rollback and backup steps: the `upgrading-and-uninstalling` help page (F1 in thegn, or docs/help/upgrading-and-uninstalling.md in the source tree)."),
        "{msg}"
    );
    assert!(crate::db::schema_refusal(62, 57, true).is_none());
}

#[test]
fn opening_a_newer_database_fails_with_the_actionable_error() {
    // End-to-end over a real file: stamp a user_version past this build and
    // prove `Db::open_at` refuses rather than returning a tolerant handle.
    // A unique scratch dir per test: a PID-derived one is SHARED under
    // `cargo test`, where every test runs in one process, and these two
    // tests then delete each other's database mid-run.
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().to_path_buf();
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("thegn.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&format!("PRAGMA user_version = {};", SCHEMA_VERSION + 5))
            .unwrap();
    }
    let original = std::fs::read(&path).unwrap();
    // `Db` is not `Debug`, so unwrap the error by hand rather than `expect_err`.
    let error = match Db::open_at(&path) {
        Ok(_) => panic!("a newer on-disk schema must refuse the open"),
        Err(e) => e,
    };
    assert_eq!(
        error.downcast_ref::<MigrationAccessError>(),
        Some(&MigrationAccessError::NewerSchema {
            observed: SCHEMA_VERSION + 5,
            supported: SCHEMA_VERSION,
        }),
        "schema identity must survive Db::open for compositor hydration"
    );
    let msg = error.to_string();
    assert!(msg.contains("Refusing to run"), "{msg}");
    assert!(
        msg.contains(&format!("v{}", SCHEMA_VERSION + 5)),
        "the error must name the on-disk version: {msg}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    // best-effort: test cleanup
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn opening_a_truncated_database_preserves_it_and_points_to_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.db");
    let original = b"SQLite format 3\0truncated fixture";
    std::fs::write(&path, original).unwrap();

    let error = match Db::open_at(&path) {
        Ok(_) => panic!("a truncated database must not be treated as a fresh database"),
        Err(error) => error,
    };
    let message = format!("{error:#}");
    assert!(
        message.contains("corrupt") || message.contains("integrity"),
        "{message}"
    );
    assert!(message.contains("pre-migration backup"), "{message}");
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn opening_a_version_zero_database_with_tables_does_not_reset_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE preserved_state(value TEXT); INSERT INTO preserved_state VALUES ('keep');",
        )
        .unwrap();
    }
    let original = std::fs::read(&path).unwrap();

    let error = match Db::open_at(&path) {
        Ok(_) => panic!("a schema-less database containing state must not be initialized as fresh"),
        Err(error) => error,
    };
    let message = format!("{error:#}");
    assert!(message.contains("schema version 0"), "{message}");
    assert!(
        message.contains("could discard existing state"),
        "{message}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn opening_a_database_with_a_negative_schema_stamp_preserves_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("thegn.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE preserved_state(value TEXT); INSERT INTO preserved_state VALUES ('keep'); PRAGMA user_version = -1;")
            .unwrap();
    }
    let original = std::fs::read(&path).unwrap();

    let error = match Db::open_at(&path) {
        Ok(_) => panic!("a negative schema stamp must be rejected"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("invalid negative schema version -1")
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[cfg(unix)]
#[test]
fn version_zero_state_on_a_non_utf8_path_is_preserved() {
    use std::os::unix::ffi::OsStringExt;

    let dir = tempfile::tempdir().unwrap();
    let mut name = b"state-".to_vec();
    name.push(0xff);
    name.extend_from_slice(b".db");
    let path = dir.path().join(std::ffi::OsString::from_vec(name));
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE preserved_state(value TEXT); INSERT INTO preserved_state VALUES ('keep');")
            .unwrap();
    }
    let original = std::fs::read(&path).unwrap();

    let error = match Db::open_at(&path) {
        Ok(_) => panic!("a non-UTF-8 version-zero database containing state must be rejected"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("schema version 0"));
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn fast_reopen_round_trips_and_reports_no_mismatch() {
    // First open of a file-backed DB runs the full init (fresh file, ver 0);
    // the SECOND open must take the fast path — and still serve reads/writes
    // identically. The round trip is the behavioral pin: if the fast path ever
    // skipped a table the write or read here would fail.
    let dir = std::env::temp_dir().join(format!("thegn-fastopen-{}", std::process::id()));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("thegn.db");
    {
        let db = Db::open_at(&path).unwrap();
        assert!(db.schema_mismatch.is_none());
        db.set_ui_state("test", "k", "v").unwrap();
    }
    {
        let db = Db::open_at(&path).unwrap();
        // The reopened connection saw user_version == SCHEMA_VERSION.
        let ver: i64 = db
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        assert!(db.schema_mismatch.is_none());
        assert_eq!(
            db.get_ui_state("test", "k").unwrap().as_deref(),
            Some("v"),
            "fast-path reopen serves the data the full init wrote"
        );
        // And it can still write (WAL + pragmas applied on the fast path too).
        db.set_ui_state("test", "k2", "v2").unwrap();
        assert_eq!(
            db.get_ui_state("test", "k2").unwrap().as_deref(),
            Some("v2")
        );
    }
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn newer_db_takes_the_tolerant_read_only_path() {
    // A newer-schema DB is REFUSED by default (see
    // `opening_a_newer_database_fails_with_the_actionable_error`). Behind the
    // explicit override it still behaves as it always did, and this pins that
    // fallback:
    // - take the tolerant fast path (no migration or open-time write)
    // - serve reads while refusing writes from this older build
    // - report `schema_mismatch() == Some(on_disk_version)` on every open
    // A unique scratch dir per test: a PID-derived one is SHARED under
    // `cargo test`, where every test runs in one process, and these two
    // tests then delete each other's database mid-run.
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().to_path_buf();
    let path = dir.join("thegn.db");

    // First open: runs full init, stamps SCHEMA_VERSION.
    {
        let db = Db::open_at(&path).unwrap();
        assert!(db.schema_mismatch.is_none());
        db.set_ui_state("test", "k", "v").unwrap();
    }

    // Simulate a newer build by bumping user_version past current.
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
    }
    let original = std::fs::read(&path).unwrap();

    // Reopen under the override: tolerant fast path, reads without writes.
    {
        let db = Db::open_at_allowing_older_build(&path).unwrap();
        assert_eq!(
            db.schema_mismatch(),
            Some(SCHEMA_VERSION + 1),
            "schema_mismatch reported on newer-db open"
        );
        assert_eq!(
            db.get_ui_state("test", "k").unwrap().as_deref(),
            Some("v"),
            "reads work on newer-db fast path"
        );
        assert!(
            db.set_ui_state("test", "k2", "v2").is_err(),
            "an older build must not write a newer-schema DB"
        );
    }
    assert_eq!(std::fs::read(&path).unwrap(), original);

    // Second reopen: mismatch stays reported and the rejected write did not
    // leave a row behind.
    {
        let db = Db::open_at_allowing_older_build(&path).unwrap();
        assert_eq!(
            db.schema_mismatch(),
            Some(SCHEMA_VERSION + 1),
            "schema_mismatch reported on SECOND newer-db open"
        );
        assert_eq!(db.get_ui_state("test", "k2").unwrap(), None);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let ver: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, SCHEMA_VERSION + 1);
    }
    assert_eq!(std::fs::read(&path).unwrap(), original);

    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

// --- session_attention: the live "raised hand" table (THE-68) ---

fn hand(session: &str, wt: &str, body: &str, since: i64) -> crate::osc_attention::SessionAttention {
    crate::osc_attention::SessionAttention {
        session: session.into(),
        worktree_path: wt.into(),
        title: String::new(),
        body: body.into(),
        since,
    }
}

/// The whole point of the state table: a re-raise REPLACES. An agent CLI emits
/// a signal at the end of every turn, and the old inbox row grew one row per
/// turn — here the session id is the identity, so there is only ever one.
#[test]
fn a_re_raised_hand_replaces_rather_than_appending() {
    let db = db();
    db.put_session_attention(&hand("s1", "/wt/a", "may I proceed?", 100))
        .unwrap();
    db.put_session_attention(&crate::osc_attention::SessionAttention {
        title: "claude".into(),
        ..hand("s1", "/wt/a", "still waiting", 200)
    })
    .unwrap();
    let rows = db.list_session_attention().unwrap();
    assert_eq!(rows.len(), 1, "one row per session: {rows:?}");
    assert_eq!(rows[0].body, "still waiting");
    assert_eq!(rows[0].title, "claude");
    assert_eq!(rows[0].since, 200);
}

#[test]
fn list_session_attention_puts_the_longest_waiting_hand_first() {
    let db = db();
    db.put_session_attention(&hand("new", "/wt/a", "b", 300))
        .unwrap();
    db.put_session_attention(&hand("old", "/wt/b", "b", 100))
        .unwrap();
    db.put_session_attention(&hand("mid", "/wt/c", "b", 200))
        .unwrap();
    let ids: Vec<String> = db
        .list_session_attention()
        .unwrap()
        .into_iter()
        .map(|r| r.session)
        .collect();
    assert_eq!(ids, vec!["old", "mid", "new"]);
}

#[test]
fn clearing_lowers_one_hand_a_worktree_or_all_of_them() {
    let db = db();
    db.put_session_attention(&hand("s1", "/wt/a", "b", 100))
        .unwrap();
    db.put_session_attention(&hand("s2", "/wt/a", "b", 110))
        .unwrap();
    db.put_session_attention(&hand("s3", "/wt/b", "b", 120))
        .unwrap();

    // One session: the siblings stay up.
    db.clear_session_attention("s1").unwrap();
    let rows = db.list_session_attention().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.session != "s1"));

    // A whole worktree (the per-worktree ack / "clear all" path).
    db.put_session_attention(&hand("s4", "/wt/a", "b", 130))
        .unwrap();
    assert_eq!(db.clear_session_attention_for_worktree("/wt/a").unwrap(), 2);
    let rows = db.list_session_attention().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session, "s3");
    // A worktree with no hands up removes nothing.
    assert_eq!(db.clear_session_attention_for_worktree("/wt/a").unwrap(), 0);

    // And the empty-registry sweep.
    db.clear_all_session_attention().unwrap();
    assert!(db.list_session_attention().unwrap().is_empty());
}

/// A growth bound, not a semantic: only rows past the cutoff go.
#[test]
fn prune_session_attention_drops_only_stale_rows() {
    let db = db();
    let now = crate::util::now();
    db.put_session_attention(&hand("fresh", "/wt/a", "b", now - 60))
        .unwrap();
    db.put_session_attention(&hand("stale", "/wt/b", "b", now - 30 * 24 * 3600))
        .unwrap();
    assert_eq!(db.prune_session_attention(7 * 24 * 3600).unwrap(), 1);
    let rows = db.list_session_attention().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].session, "fresh");
}

/// A removed worktree must not leave a raised hand behind — a worktree
/// recreated at the same path would inherit an instant Blocked dot.
#[test]
fn del_worktree_cascades_to_session_attention() {
    let db = db();
    db.put_worktree("tab", "/repo", "/wt/gone", "tg/gone", None, None)
        .unwrap();
    db.put_session_attention(&hand("s1", "/wt/gone", "b", 100))
        .unwrap();
    db.put_session_attention(&hand("s2", "/wt/stays", "b", 100))
        .unwrap();
    db.del_worktree("/wt/gone").unwrap();
    let rows = db.list_session_attention().unwrap();
    assert_eq!(
        rows.len(),
        1,
        "only the untouched worktree's hand: {rows:?}"
    );
    assert_eq!(rows[0].worktree_path, "/wt/stays");
}

#[test]
fn del_worktrees_for_repo_cascades_to_session_attention() {
    use crate::ci_log::CiLogEntry;
    use crate::store::CacheStore;

    let db = db();
    db.put_worktree("a", "/repo/x", "/wt/x1", "tg/x1", None, None)
        .unwrap();
    db.put_worktree("b", "/repo/y", "/wt/y1", "tg/y1", None, None)
        .unwrap();
    db.put_session_attention(&hand("s1", "/wt/x1", "b", 100))
        .unwrap();
    db.put_session_attention(&hand("s2", "/wt/y1", "b", 100))
        .unwrap();
    db.put_ci_cache("/wt/x1", "main", "[]").unwrap();
    db.put_ci_cache("/wt/y1", "main", "[]").unwrap();
    db.put_ci_log(&CiLogEntry::new(
        "/wt/x1", "run", "job", "tests", "failed\n", 10, 1024, 1,
    ))
    .unwrap();
    db.put_ci_log(&CiLogEntry::new(
        "/wt/y1", "run", "job", "tests", "failed\n", 10, 1024, 1,
    ))
    .unwrap();
    db.del_worktrees_for_repo("/repo/x").unwrap();
    let rows = db.list_session_attention().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].worktree_path, "/wt/y1");
    assert!(db.get_ci_cache("/wt/x1").unwrap().is_none());
    assert!(db.get_ci_log("/wt/x1", "run", "job").unwrap().is_none());
    assert!(db.get_ci_cache("/wt/y1").unwrap().is_some());
    assert!(db.get_ci_log("/wt/y1", "run", "job").unwrap().is_some());
}

/// The v57 one-time cleanup: the `agent_attention` pile that accrued while
/// every raised hand appended an inbox row is retired on the first open, and
/// nothing else is touched.
#[test]
fn v57_retires_the_unread_agent_attention_backlog_once() {
    let dir = std::env::temp_dir().join(format!("thegn-mig-v57-{}", std::process::id()));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("thegn.db");
    {
        let db = Db::open_at(&path).unwrap();
        for _ in 0..2 {
            db.put_notification("agent_attention", "", "waiting for your input", "/wt/a")
                .unwrap();
        }
        db.put_notification("agent_failed", "", "boom", "/wt/a")
            .unwrap();
        assert_eq!(db.get_unread_notifications().unwrap().len(), 3);
        // Rewind the stamp so the reopen takes the migration path as a pre-v57
        // DB would. A literal 56, NOT `SCHEMA_VERSION - 1`: the cleanup is
        // gated on `ver < 57`, so the next schema bump would silently stop this
        // fixture from exercising it at all.
        db.conn().pragma_update(None, "user_version", 56).unwrap();
    }
    let db = Db::open_at(&path).unwrap();
    let unread = db.get_unread_notifications().unwrap();
    assert_eq!(
        unread.len(),
        1,
        "only the non-attention row stays: {unread:?}"
    );
    assert_eq!(
        unread[0].kind,
        crate::notification::NotificationKind::AgentFailed
    );
    // The stamp advanced, so a later raised hand recorded deliberately (the
    // opt-in inbox row) is never retired again.
    let ver: i64 = db
        .conn()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, SCHEMA_VERSION);
    db.put_notification("agent_attention", "", "asked again", "/wt/a")
        .unwrap();
    drop(db);
    let db = Db::open_at(&path).unwrap();
    assert_eq!(db.get_unread_notifications().unwrap().len(), 2);
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

/// THE-2732 boot sweep: a missing unregistered worktree or a dead session
/// resolves its attention rows; registered (possibly remote) worktrees, live
/// sessions, lane rows on a live worktree and other kinds stay.
#[test]
fn boot_sweep_resolves_orphaned_attention_only() {
    let db = Db::open_memory().unwrap();
    let live_dir = tempfile::TempDir::new().unwrap();
    let live = live_dir.path().to_string_lossy().into_owned();
    let gone = "/nonexistent/thegn-2732/gone";
    let remote = "/nonexistent/thegn-2732/remote";
    db.put_worktree("tab", "/repo", remote, "b", Some("ssh:box"), None)
        .unwrap();
    db.put_notification("agent_attention", "escalation:1@abcdefg:x", "lane", gone)
        .unwrap();
    db.put_notification(
        "agent_attention",
        "escalation:2@abcdefg:x",
        "remote",
        remote,
    )
    .unwrap();
    db.put_notification("agent_attention", "escalation:3@abcdefg:x", "lane", &live)
        .unwrap();
    db.put_notification("agent_attention", "0123456789abcdef", "dead hand", &live)
        .unwrap();
    db.put_notification("agent_attention", "fedcba9876543210", "live hand", &live)
        .unwrap();
    db.put_notification("agent_failed", "", "boom", gone)
        .unwrap();
    let resolved = db
        .resolve_orphan_attention(|session| session == "fedcba9876543210")
        .unwrap();
    assert_eq!(resolved, 2);
    let mut left: Vec<String> = db
        .get_unread_notifications()
        .unwrap()
        .into_iter()
        .map(|n| n.message)
        .collect();
    left.sort();
    assert_eq!(left, ["boom", "lane", "live hand", "remote"]);
    assert_eq!(
        db.resolve_orphan_attention(|_| true).unwrap(),
        0,
        "idempotent"
    );
}

#[test]
fn v58_rewrites_legacy_seconds_dispatch_stamps_in_place() {
    let dir = std::env::temp_dir().join(format!("thegn-mig-v58-{}", std::process::id()));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("thegn.db");
    let secs = crate::util::now();
    let id = {
        let db = Db::open_at(&path).unwrap();
        let id = db
            .put_agent_dispatch(crate::issue::NewDispatch::new(
                "linear:T-74",
                "/wt/legacy",
                "claude",
            ))
            .unwrap();
        // The shape a pre-fix `put_agent_dispatch` left behind: SECONDS in a
        // column every reader treats as milliseconds.
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET dispatched_at_ms=?2 WHERE id=?1",
                params![id, secs],
            )
            .unwrap();
        // Rewind to a literal 57 (not `SCHEMA_VERSION - 1` — see the v57
        // fixture) so the reopen takes the `ver < 58` path.
        db.conn().pragma_update(None, "user_version", 57).unwrap();
        id
    };
    let db = Db::open_at(&path).unwrap();
    // The stored column itself was rewritten — read it raw, past the
    // `normalize_dispatch_ms` guard in the row mapper, so this proves the
    // migration and not the second defence.
    let raw: i64 = db
        .conn()
        .query_row(
            "SELECT dispatched_at_ms FROM agent_dispatches WHERE id=?1",
            params![id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(raw, secs * 1000, "the row was scaled in place");
    // …and it runs exactly once: the stamp advanced, so a reopen leaves the
    // (now millisecond) value alone rather than scaling it again.
    let ver: i64 = db
        .conn()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, SCHEMA_VERSION);
    drop(db);
    let db = Db::open_at(&path).unwrap();
    let raw2: i64 = db
        .conn()
        .query_row(
            "SELECT dispatched_at_ms FROM agent_dispatches WHERE id=?1",
            params![id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(raw2, secs * 1000, "a second open must not scale again");
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v58_leaves_a_value_at_the_ms_epoch_floor_alone() {
    // The migration predicate is EXCLUSIVE (`< 100000000000`): a value AT the
    // floor is a legitimate millisecond stamp (March 1973), and scaling it
    // would corrupt it while rendering it un-deniable again. The literal in
    // `db.rs` and `issue::MS_EPOCH_FLOOR` must agree — they cannot share one
    // const across the SQL string, so this is the test that catches a
    // hand-drift between them (in either direction: a row just below the
    // floor MUST scale, a row at or above it must not).
    let dir = std::env::temp_dir().join(format!("thegn-mig-v58-floor-{}", std::process::id()));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("thegn.db");
    let at_floor = crate::issue::MS_EPOCH_FLOOR;
    let (id_below, id_at) = {
        let db = Db::open_at(&path).unwrap();
        let id_below = db
            .put_agent_dispatch(crate::issue::NewDispatch::new(
                "linear:T-74",
                "/wt/below",
                "claude",
            ))
            .unwrap();
        let id_at = db
            .put_agent_dispatch(crate::issue::NewDispatch::new(
                "linear:T-74",
                "/wt/at",
                "claude",
            ))
            .unwrap();
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET dispatched_at_ms=?2 WHERE id=?1",
                params![id_below, at_floor - 1],
            )
            .unwrap();
        db.conn()
            .execute(
                "UPDATE agent_dispatches SET dispatched_at_ms=?2 WHERE id=?1",
                params![id_at, at_floor],
            )
            .unwrap();
        db.conn().pragma_update(None, "user_version", 57).unwrap();
        (id_below, id_at)
    };
    let db = Db::open_at(&path).unwrap();
    let raw = |id: i64| -> i64 {
        db.conn()
            .query_row(
                "SELECT dispatched_at_ms FROM agent_dispatches WHERE id=?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(
        raw(id_below),
        (at_floor - 1) * 1000,
        "just below the floor is a seconds stamp and scales"
    );
    assert_eq!(
        raw(id_at),
        at_floor,
        "a value at the floor is already milliseconds and must not scale"
    );
    // The typed read agrees with the stored value — the guard's boundary is
    // the same exclusive one.
    assert_eq!(
        db.get_dispatch(id_at)
            .unwrap()
            .expect("row")
            .dispatched_at_ms,
        at_floor
    );
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn newer_on_disk_version_still_takes_the_tolerant_full_path() {
    // A DB written by a newer build (shared state file across branches) must
    // take the tolerant path, preserve the higher version, and not migrate
    // downward.
    let dir = std::env::temp_dir().join(format!("thegn-fastdown-{}", std::process::id()));
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("thegn.db");
    {
        let db = Db::open_at(&path).unwrap();
        db.conn()
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
    }
    // Default behaviour is a refusal; the override is what reaches the
    // tolerant path this test is about.
    assert!(
        Db::open_at(&path).is_err(),
        "a newer on-disk schema is refused unless the override is set"
    );
    let db = Db::open_at_allowing_older_build(&path).unwrap();
    assert_eq!(db.schema_mismatch, Some(SCHEMA_VERSION + 1));
    // The stamp is never LOWERED by the older build (ver < SCHEMA_VERSION is
    // false), so the newer build keeps fast-pathing its own file later.
    let ver: i64 = db
        .conn()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, SCHEMA_VERSION + 1);
    // best-effort: test cleanup: scratch removal must never fail the test
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- repo-scoped "clear all" (THE-68) --------------------------------------
//
// The clear must mark exactly what `notification_scope::shows_in_repo_inbox`
// displays. It used to omit the fail-open arm, so rows tagged with a path the
// registry doesn't know were shown forever and `a` never cleared them.

/// `/repo/main` is the repo's own main checkout: it never gets a `worktrees`
/// row, so it is in neither set. `/wt/other-repo` is a KNOWN path of a
/// different repo.
fn scoped_clear_fixture() -> Db {
    let db = db();
    db.put_notification("status_changed", "linear:A-1", "host-global", "")
        .unwrap();
    db.put_notification("status_changed", "linear:A-2", "this repo", "/wt/a")
        .unwrap();
    db.put_notification(
        "status_changed",
        "linear:A-3",
        "main checkout",
        "/repo/main",
    )
    .unwrap();
    db.put_notification(
        "status_changed",
        "linear:A-4",
        "other repo",
        "/wt/other-repo",
    )
    .unwrap();
    db
}

fn unread_paths(db: &Db) -> Vec<String> {
    let mut v: Vec<String> = db
        .get_unread_notifications()
        .unwrap()
        .into_iter()
        .map(|n| n.worktree_path)
        .collect();
    v.sort();
    v
}

#[test]
fn scoped_clear_marks_untagged_and_repo_rows() {
    let db = scoped_clear_fixture();
    db.mark_notifications_read_scoped(
        &["/wt/a".to_string()],
        &["/wt/a".to_string(), "/wt/other-repo".to_string()],
    )
    .unwrap();
    // The host-global row and this repo's row are read.
    assert!(!unread_paths(&db).contains(&String::new()));
    assert!(!unread_paths(&db).contains(&"/wt/a".to_string()));
}

#[test]
fn scoped_clear_marks_rows_the_registry_does_not_know() {
    // THE-68 regression: the main checkout's rows are displayed, so they must
    // clear — while a KNOWN path of another repo must stay unread.
    let db = scoped_clear_fixture();
    db.mark_notifications_read_scoped(
        &["/wt/a".to_string()],
        &["/wt/a".to_string(), "/wt/other-repo".to_string()],
    )
    .unwrap();
    assert_eq!(unread_paths(&db), vec!["/wt/other-repo".to_string()]);
}

#[test]
fn scoped_clear_with_empty_registry_marks_everything() {
    // A registry with no rows knows nothing, so nothing can be attributed to
    // another repo: the fail-open arm covers every row.
    let db = scoped_clear_fixture();
    db.mark_notifications_read_scoped(&["/wt/a".to_string()], &[])
        .unwrap();
    assert!(db.get_unread_notifications().unwrap().is_empty());
}

#[test]
fn scoped_clear_with_no_repo_paths_still_marks_untagged_and_unknown() {
    // No `IN ()` is emitted for the empty slice (SQLite rejects it); the other
    // two arms still apply.
    let db = scoped_clear_fixture();
    db.mark_notifications_read_scoped(&[], &["/wt/a".to_string(), "/wt/other-repo".to_string()])
        .unwrap();
    let mut left = unread_paths(&db);
    left.sort();
    assert_eq!(
        left,
        vec!["/wt/a".to_string(), "/wt/other-repo".to_string()]
    );
}

#[test]
fn creation_folder_update_rejects_reused_id_with_a_different_name() {
    let db = db();
    db.put_workspace("/x/app", "app", "repo").unwrap();
    db.put_worktree("app/feat", "/x/app", "/wt/feat", "tg/feat", None, None)
        .unwrap();
    let folder = db
        .ensure_folder("/x/app", "Waiting", "app", "repo")
        .unwrap();
    db.del_folder(folder).unwrap();
    let replacement = db
        .ensure_folder("/x/app", "Other work", "app", "repo")
        .unwrap();
    assert_eq!(replacement, folder, "exercise SQLite row ID reuse");
    assert!(
        !db.set_worktree_folder_if_identity("/wt/feat", "/x/app", folder, "Waiting")
            .unwrap()
    );
    assert_eq!(db.worktrees().unwrap()[0].folder_id, None);
    assert_eq!(db.folders_for_workspace("/x/app").unwrap().len(), 1);
}

#[test]
fn creation_folder_update_refuses_rename_after_dispatch() {
    let db = db();
    db.put_workspace("/x/app", "app", "repo").unwrap();
    db.put_worktree("app/feat", "/x/app", "/wt/feat", "tg/feat", None, None)
        .unwrap();
    let folder = db
        .ensure_folder("/x/app", "Waiting", "app", "repo")
        .unwrap();
    db.rename_folder(folder, "Renamed").unwrap();
    assert!(
        !db.set_worktree_folder_if_identity("/wt/feat", "/x/app", folder, "Waiting")
            .unwrap()
    );
    assert_eq!(db.worktrees().unwrap()[0].folder_id, None);
}

#[test]
fn scoped_pr_cache_roundtrip_rejects_legacy_foreign_and_changed_origins() {
    use crate::forge::model::{
        PrBranchCache, PrHeader, pr_headers_for_repo, repo_identity_from_remote_url,
    };
    let db = db();
    let origin = repo_identity_from_remote_url("https://github.com/acme/repo.git").unwrap();
    let row = PrHeader {
        number: 4,
        head_ref: "feat".into(),
        state: "OPEN".into(),
        url: "https://github.com/acme/repo/pull/4".into(),
        is_draft: false,
    };
    let foreign = PrHeader {
        url: "https://other.example/acme/repo/pull/4".into(),
        ..row.clone()
    };
    let feed = PrBranchCache {
        source_repo: origin.clone(),
        rows: vec![row.clone(), foreign],
    };
    db.put_pr_branch_cache("/repo", &serde_json::to_string(&feed).unwrap())
        .unwrap();
    let (json, _) = db.get_pr_branch_cache("/repo").unwrap().unwrap();
    assert_eq!(
        pr_headers_for_repo(&json, &origin).unwrap(),
        vec![row.clone()]
    );
    let changed = repo_identity_from_remote_url("https://other.example/acme/repo.git").unwrap();
    assert!(pr_headers_for_repo(&json, &changed).is_none());
    db.put_pr_branch_cache("/repo", &serde_json::to_string(&vec![row]).unwrap())
        .unwrap();
    let (legacy, _) = db.get_pr_branch_cache("/repo").unwrap().unwrap();
    assert!(pr_headers_for_repo(&legacy, &origin).is_none());
}

#[test]
fn my_work_cache_scope_transition_keeps_global_and_originless_tracker_work() {
    use crate::forge::model::repo_identity_from_remote_url;
    use crate::work::{MyWorkFeed, WorkKind, WorkRow};
    let db = db();
    let origin = repo_identity_from_remote_url("https://github.com/acme/repo").unwrap();
    let changed = repo_identity_from_remote_url("https://github.com/acme/other").unwrap();
    let rows = [WorkKind::Issue, WorkKind::Pr, WorkKind::Notification]
        .map(|kind| WorkRow {
            kind,
            url: "https://github.com/acme/repo/pull/4".into(),
            ..Default::default()
        })
        .to_vec();
    let feed = MyWorkFeed {
        rows,
        note: "source note".into(),
        source_repo: Some(origin.clone()),
        cache_version: 1,
        issue_scope: None,
        issue_scope_accounts: Vec::new(),
    };
    db.put_my_work_cache("/repo", &serde_json::to_string(&feed).unwrap())
        .unwrap();
    let (json, _) = db.get_my_work_cache("/repo").unwrap().unwrap();
    let parsed = MyWorkFeed::from_cache_json(&json).unwrap();
    assert_eq!(parsed.clone().for_scope(Some(&origin), false).rows.len(), 3);
    let stale = parsed.clone().for_scope(Some(&changed), false);
    assert!(stale.rows.is_empty());
    assert!(stale.note.is_empty());
    assert_eq!(parsed.clone().for_scope(Some(&changed), true).rows.len(), 3);
    let local = MyWorkFeed {
        source_repo: None,
        ..parsed
    };
    let local = local.for_scope(None, false);
    assert_eq!(local.rows.len(), 2);
    assert!(local.rows.iter().all(|r| r.kind != WorkKind::Pr));
    let legacy = MyWorkFeed {
        cache_version: 0,
        ..local
    };
    assert!(legacy.for_scope(None, false).rows.is_empty());
}

#[test]
fn my_work_cache_skips_identical_payload_but_replaces_with_empty_feed() {
    let db = Db::open_memory().unwrap();
    let feed = crate::work::MyWorkFeed {
        rows: vec![crate::work::WorkRow {
            kind: crate::work::WorkKind::Issue,
            ..Default::default()
        }],
        ..Default::default()
    };
    let populated = serde_json::to_string(&feed).unwrap();
    db.put_my_work_cache("/repo", &populated).unwrap();

    let changes_before: i64 = db
        .conn()
        .query_row("SELECT total_changes()", [], |row| row.get(0))
        .unwrap();
    db.put_my_work_cache("/repo", &populated).unwrap();
    let changes_after: i64 = db
        .conn()
        .query_row("SELECT total_changes()", [], |row| row.get(0))
        .unwrap();
    assert_eq!(changes_after, changes_before);

    let empty_feed = serde_json::to_string(&crate::work::MyWorkFeed::default()).unwrap();
    db.put_my_work_cache("/repo", &empty_feed).unwrap();
    let (stored, _) = db.get_my_work_cache("/repo").unwrap().unwrap();
    assert_eq!(stored, empty_feed);
}

/// THE-516: two legacy rows that share a slugged tab name (the old
/// `feat/a` and `feat-a` both mapped to `app/feat-a`) are refused, never
/// resolved to whichever row SQLite returns first.
#[test]
fn ambiguous_legacy_tab_is_refused_not_first_wins() {
    let db = db();
    db.put_worktree("app/feat-a", "/x/app", "/wt/one", "feat/a", None, None)
        .unwrap();
    db.put_worktree("app/feat-a", "/x/app", "/wt/two", "feat-a", None, None)
        .unwrap();
    assert!(db.worktree_for_tab(&session(), "app/feat-a").is_err());
    db.del_worktree("/wt/two").unwrap();
    assert_eq!(
        db.worktree_for_tab(&session(), "app/feat-a")
            .unwrap()
            .as_deref(),
        Some("/wt/one")
    );
}

/// The shared-identity memo must be keyed by the requested path.
///
/// One process routinely opens several databases — every test that isolates
/// `XDG_STATE_HOME` gets its own, and they share a process under `cargo test`.
/// A process-global `OnceLock` handed the *first* database's canonical path to
/// every later one, silently keying unrelated schema leases together; and the
/// matching `create_dir_all` memo skipped directory prep for a second state dir
/// entirely, which is how three `canonical_history` tests failed with
/// "unable to open database file".
#[test]
fn two_state_dirs_in_one_process_get_distinct_shared_identities() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let (pa, pb) = (a.path().join("thegn.db"), b.path().join("thegn.db"));
    std::fs::write(&pa, b"").unwrap();
    std::fs::write(&pb, b"").unwrap();

    let ia = super::shared_db_path(&pa);
    let ib = super::shared_db_path(&pb);
    assert_ne!(ia, ib, "two databases must not share one schema-lease key");
    // Stable across calls: the memo returns the same identity, not a fresh one.
    assert_eq!(ia, super::shared_db_path(&pa));
    assert_eq!(ib, super::shared_db_path(&pb));

    // A path that does not exist yet cannot be canonicalized, and that answer is
    // deliberately NOT cached — otherwise a fresh install would pin a
    // non-canonical key for the life of the process.
    let missing = a.path().join("not-created-yet.db");
    assert_eq!(super::shared_db_path(&missing), missing);
    std::fs::write(&missing, b"").unwrap();
    assert_eq!(
        super::shared_db_path(&missing),
        std::fs::canonicalize(&missing).unwrap(),
        "the failed lookup was cached, so the real identity is unreachable"
    );
}

#[test]
fn issue_link_worktrees_lists_every_link() {
    let db = Db::open_memory().unwrap();
    db.link_issue("/wt/one", "linear:ABC-1").unwrap();
    db.link_issue("/wt/two", "linear:ABC-1").unwrap();
    db.link_issue("/wt/three", "github:acme/2").unwrap();
    let links = db.issue_link_worktrees().unwrap();
    assert_eq!(links.len(), 3);
    assert!(links.contains(&("linear:ABC-1".into(), "/wt/one".into())));
    assert!(links.contains(&("linear:ABC-1".into(), "/wt/two".into())));
    assert!(links.contains(&("github:acme/2".into(), "/wt/three".into())));
}

#[test]
fn bound_enqueue_validates_identity_absorbs_legacy_and_rebind_validates_rows() {
    let db = db();
    assert!(
        db.enqueue_bound_pr("/repo", 7, None, "feat", "main", "github", "bad-url")
            .is_err()
    );
    assert!(
        db.enqueue_bound_pr(
            "/repo",
            7,
            None,
            "feat",
            "main",
            "github",
            "https://github.com/acme/repo/pull/8"
        )
        .is_err()
    );
    let legacy_key = PrQueueRow::make_key("/repo", "github", None, 7);
    db.enqueue_pr("/repo", 7, None, "feat", "main", "github")
        .unwrap();
    db.enqueue_bound_pr(
        "/repo",
        7,
        None,
        "feat",
        "main",
        "github",
        "https://github.com/acme/repo/pull/7",
    )
    .unwrap();
    let rows = db.list_pr_queue().unwrap();
    assert_eq!(rows.len(), 1, "binding absorbs the legacy unbound row");
    assert_ne!(rows[0].key, legacy_key);
    let missing = db.rebind_pr(
        "/missing",
        &PrRebind {
            worktree: None,
            branch: "feat".into(),
            base_branch: "main".into(),
            forge: "github".into(),
            pr_url: "https://github.com/acme/repo/pull/7".into(),
        },
    );
    assert!(missing.is_err());
    let mismatch = db.rebind_pr(
        &rows[0].key,
        &PrRebind {
            worktree: None,
            branch: "feat".into(),
            base_branch: "main".into(),
            forge: "github".into(),
            pr_url: "https://github.com/acme/repo/pull/8".into(),
        },
    );
    assert!(mismatch.is_err());
}

#[test]
fn retry_transient_retries_busy_then_succeeds() {
    let mut calls: usize = 0;
    let result = retry_transient_with(
        &[1, 2, 3],
        |_| {},
        || {
            calls += 1;
            if calls < 3 {
                Err(anyhow::Error::from(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    None,
                )))
            } else {
                Ok(7)
            }
        },
    );

    assert_eq!(result.unwrap(), 7);
    assert_eq!(calls, 3);
}

#[test]
fn retry_transient_does_not_retry_a_non_lock_error() {
    let mut calls: usize = 0;
    let result: Result<()> = retry_transient_with(
        &[1, 2, 3],
        |_| {},
        || {
            calls += 1;
            Err(anyhow::anyhow!("disk I/O error"))
        },
    );

    assert!(result.unwrap_err().to_string().contains("disk I/O error"));
    assert_eq!(calls, 1);
}

#[test]
fn retry_transient_gives_up_after_its_budget() {
    let delays = [1, 2, 3];
    let mut calls: usize = 0;
    let result: Result<()> = retry_transient_with(
        &delays,
        |_| {},
        || {
            calls += 1;
            Err(anyhow::Error::from(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            )))
        },
    );
    let Err(error) = result else {
        panic!("persistent busy must exhaust the retry budget");
    };

    assert_eq!(calls, delays.len() + 1);
    assert!(format!("{error:#}").contains("still locked after 3 retries"));
    assert!(is_transient_lock(&error));
}

#[test]
fn retry_transient_returns_final_non_lock_error_without_locked_context() {
    let mut calls: usize = 0;
    let result: Result<()> = retry_transient_with(
        &[1],
        |_| {},
        || {
            calls += 1;
            if calls == 1 {
                Err(anyhow::Error::from(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    None,
                )))
            } else {
                Err(anyhow::anyhow!("disk I/O error"))
            }
        },
    );
    let Err(error) = result else {
        panic!("the final non-lock failure must be returned");
    };

    assert_eq!(calls, 2);
    assert!(format!("{error:#}").contains("disk I/O error"));
    assert!(!format!("{error:#}").contains("still locked"));
}

#[test]
fn retry_transient_does_not_retry_after_a_busy_timeout_wait() {
    let mut calls: usize = 0;
    let result: Result<()> = retry_transient_with(
        &[1, 2],
        |_| {},
        || {
            calls += 1;
            std::thread::sleep(std::time::Duration::from_millis(210));
            Err(anyhow::Error::from(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            )))
        },
    );
    let Err(error) = result else {
        panic!("a slow busy attempt must be returned without another wait");
    };

    assert_eq!(calls, 1);
    assert!(format!("{error:#}").contains("still locked after 0 retries"));
}

#[test]
fn is_transient_lock_classifies_busy_and_locked() {
    let sqlite_error = |code| {
        anyhow::Error::from(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            None,
        ))
    };
    let busy = sqlite_error(rusqlite::ffi::SQLITE_BUSY);
    let locked = sqlite_error(rusqlite::ffi::SQLITE_LOCKED);
    let io = sqlite_error(rusqlite::ffi::SQLITE_IOERR);

    assert!(is_transient_lock(&busy));
    assert!(is_transient_lock(&locked));
    assert!(!is_transient_lock(&io));
    assert!(!is_transient_lock(&anyhow::anyhow!("disk I/O error")));
    assert!(is_transient_lock(&busy.context("wrapped read")));
}
/// Capture `thegn::db` warnings emitted while `f` runs.
fn capture_db_warnings<R>(f: impl FnOnce() -> R) -> (R, String) {
    #[derive(Clone)]
    struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let writer = Capture(buf.clone());
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let out = tracing::subscriber::with_default(subscriber, f);
    let log = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    (out, log)
}

#[test]
fn undecodable_notification_rows_are_logged_not_silently_dropped() {
    // THE-3458: a legacy/hand-edited row whose INTEGER column holds text (or
    // whose TEXT column holds a blob) used to vanish from the inbox, unread
    // feed and badge counts with nothing logged.
    let db = db();
    db.put_notification("status_changed", "good", "m", "/wt-good")
        .unwrap();
    db.put_notification("status_changed", "bad", "m", "/wt-bad")
        .unwrap();
    db.conn()
        .execute(
            "UPDATE notifications SET created_at_ms='not-a-number', worktree_path=X'00ff' \
             WHERE issue_id='bad'",
            [],
        )
        .unwrap();

    let (list, log) = capture_db_warnings(|| db.get_unread_notifications());
    assert!(list.is_err(), "an undecodable row must surface as an error");
    assert!(
        log.contains("thegn::db") && log.contains("failed to decode"),
        "undecodable list row must be logged: {log}"
    );

    let (counts, log) =
        capture_db_warnings(|| db.get_unread_counts_by_worktree(&["status_changed"]));
    assert!(
        counts.is_err(),
        "an undecodable count row must surface as an error"
    );
    assert!(
        log.contains("thegn::db") && log.contains("unread_counts"),
        "undecodable count row must be logged: {log}"
    );
}

#[test]
fn recent_repos_propagates_row_errors() {
    // A non-text path (a BLOB) cannot decode as a String: the error surfaces
    // instead of the row being silently dropped (THE-3308).
    let db = db();
    db.touch_repo("/a", "a").unwrap();
    db.conn()
        .execute(
            "INSERT INTO repos(path,name,first_seen,last_opened,open_count,seq) \
             VALUES(X'FF','bad',0,0,1,99)",
            [],
        )
        .unwrap();
    assert!(db.recent_repos(10).is_err());
}

#[test]
fn live_handles_count_until_dropped() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    // A private counter: the process-wide one is moved by every other test.
    let counter: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
    let first = LiveHandle::on(counter);
    let second = LiveHandle::on(counter);
    assert_eq!(counter.load(Ordering::Relaxed), 2);
    drop(first);
    assert_eq!(counter.load(Ordering::Relaxed), 1);
    drop(second);
    assert_eq!(counter.load(Ordering::Relaxed), 0);
    // A real handle is counted while it lives (a lower bound only: other
    // tests' handles share the process-wide counter).
    let db = Db::open_memory().unwrap();
    assert!(live_db_handles() >= 1);
    drop(db);
}
/// The startup prune runs inside the first open of a process, so it must not
/// wait out the busy timeout behind another connection's write lock. Before
/// it was one non-waiting transaction, each of its statements waited the full
/// timeout in turn.
#[test]
fn startup_prune_does_not_wait_for_a_held_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("prune.db");
    let busy_timeout = std::time::Duration::from_millis(3000);
    let db = Db::open_at_with_busy_timeout(&path, busy_timeout).unwrap();
    let stale = db
        .put_notification("status_changed", "THE-1", "old", "/wt")
        .unwrap();
    db.conn()
        .execute(
            "UPDATE notifications SET read=1, created_at_ms=1 WHERE id=?1",
            params![stale],
        )
        .unwrap();
    let count = |db: &Db| -> i64 {
        db.conn()
            .query_row("SELECT COUNT(*) FROM notifications", [], |row| row.get(0))
            .unwrap()
    };

    let writer = rusqlite::Connection::open(&path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = std::time::Instant::now();
    assert_eq!(
        db.startup_prune(),
        0,
        "a skipped prune deletes nothing and reports no deletions"
    );
    let waited = started.elapsed();
    assert!(
        waited < busy_timeout / 2,
        "startup prune waited {waited:?} behind another writer"
    );
    assert_eq!(count(&db), 1, "a skipped prune must not delete anything");
    let restored: i64 = db
        .conn()
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .unwrap();
    assert_eq!(restored, 3000, "the connection keeps its busy timeout");

    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        db.startup_prune(),
        1,
        "the prune reports each notification it commits"
    );
    assert_eq!(count(&db), 0, "the prune runs once the lock is free");
}

#[cfg(unix)]
fn non_utf8_state_path(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    use std::os::unix::ffi::OsStrExt;

    let root = tempfile::tempdir().unwrap();
    let dir = root
        .path()
        .join(std::ffi::OsStr::from_bytes(b"state-\xff\xfe"));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join(name);
    assert!(path.to_str().is_none(), "fixture must be non-UTF-8");
    (root, path)
}

#[cfg(unix)]
#[test]
fn file_path_and_peer_survive_a_non_utf8_state_directory() {
    let (_root, path) = non_utf8_state_path("thegn.db");
    let db = Db::open_at(&path).unwrap();
    db.set_ui_state("peer_probe", "/wt/p", "x").unwrap();

    let reported = db
        .file_path()
        .expect("a file-backed database must report its path");
    assert_eq!(
        std::fs::canonicalize(&reported).unwrap(),
        std::fs::canonicalize(&path).unwrap()
    );
    let peer = db.open_peer().expect("a peer must open on the same file");
    assert_eq!(
        peer.get_ui_state("peer_probe", "/wt/p").unwrap(),
        Some("x".into())
    );
    assert_eq!(Db::open_memory().unwrap().file_path(), None);
}

#[cfg(unix)]
#[test]
fn file_path_and_peer_ignore_a_shadowing_pragma_database_list_table() {
    let (_root, path) = non_utf8_state_path("shadow.db");
    let original = Db::open_at(&path).unwrap();
    original
        .set_ui_state("shadow_probe", "/wt/p", "original")
        .unwrap();
    drop(original);

    let decoy_dir = tempfile::tempdir().unwrap();
    let decoy_path = decoy_dir.path().join("decoy.db");
    let decoy = Db::open_at(&decoy_path).unwrap();
    decoy
        .set_ui_state("shadow_probe", "/wt/p", "decoy")
        .unwrap();
    drop(decoy);

    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE pragma_database_list (name TEXT, file TEXT)")
        .unwrap();
    conn.execute(
        "INSERT INTO pragma_database_list (name, file) VALUES ('main', ?1)",
        rusqlite::params![decoy_path.to_str().unwrap()],
    )
    .unwrap();
    drop(conn);

    let db = Db::open_existing_write_at(&path).unwrap().unwrap();
    let reported = db
        .file_path()
        .expect("a file-backed database must report its path");
    assert_eq!(
        std::fs::canonicalize(&reported).unwrap(),
        std::fs::canonicalize(&path).unwrap()
    );
    let peer = db.open_peer().expect("a peer must open on the same file");
    assert_eq!(
        peer.get_ui_state("shadow_probe", "/wt/p").unwrap(),
        Some("original".into())
    );
}

#[cfg(unix)]
#[test]
fn file_path_and_peer_survive_a_utf16_database_at_a_non_utf8_path() {
    let (_root, path) = non_utf8_state_path("utf16.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA encoding = 'UTF-16le';
             CREATE TABLE ui_state (
               scope TEXT NOT NULL,
               key   TEXT NOT NULL,
               value TEXT,
               PRIMARY KEY (scope, key)
             );
             PRAGMA user_version = {SCHEMA_VERSION};"
        ))
        .unwrap();
        let encoding: String = conn
            .query_row("PRAGMA encoding", [], |row| row.get(0))
            .unwrap();
        assert_eq!(encoding, "UTF-16le");
    }

    let db = Db::open_existing_write_at(&path).unwrap().unwrap();
    db.set_ui_state("utf16_probe", "/wt/p", "utf16").unwrap();
    let reported = db
        .file_path()
        .expect("a file-backed database must report its path");
    assert_eq!(
        std::fs::canonicalize(&reported).unwrap(),
        std::fs::canonicalize(&path).unwrap()
    );
    let peer = db.open_peer().expect("a peer must open on the same file");
    assert_eq!(
        peer.get_ui_state("utf16_probe", "/wt/p").unwrap(),
        Some("utf16".into())
    );
}

#[test]
fn write_and_compatible_opens_distinguish_absence_from_a_non_file_path() {
    let dir = tempfile::tempdir().unwrap();
    let absent = dir.path().join("absent.db");
    assert!(Db::open_existing_write_at(&absent).unwrap().is_none());
    assert!(
        Db::open_compatible_at(&absent, SchemaOperation::LandRemoteTargetGuard)
            .unwrap()
            .is_none()
    );

    let wrong_type = dir.path().join("thegn.db");
    std::fs::create_dir(&wrong_type).unwrap();
    let error = match Db::open_existing_write_at(&wrong_type) {
        Ok(_) => panic!("a directory at the database path must be rejected"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("not a regular file"), "{error}");
    let error = match Db::open_compatible_at(&wrong_type, SchemaOperation::LandRemoteTargetGuard) {
        Ok(_) => panic!("a directory at the database path must be rejected"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("not a regular file"), "{error}");
    assert!(
        !schema_lock_path(&wrong_type).exists(),
        "a refused open must not leave a schema lease file"
    );
}
