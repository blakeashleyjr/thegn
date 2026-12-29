use super::Db;
use std::path::{Path, PathBuf};

fn isolated_state() -> crate::testenv::IsolatedState {
    crate::testenv::IsolatedState::with_real_home_layout()
}

fn assert_guard_panic<T>(outcome: std::thread::Result<T>, path: &Path) {
    let panic = match outcome {
        Err(panic) => panic,
        Ok(_) => panic!("expected the THE-744 state write guard to panic"),
    };
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(message.contains("THE-744"), "unexpected panic: {message}");
    assert!(
        message.contains(&path.display().to_string()),
        "panic should name {}: {message}",
        path.display()
    );
}

#[test]
fn open_refuses_test_write_under_real_state() {
    let isolated = isolated_state();
    let state = isolated.state_home();
    let outcome = std::panic::catch_unwind(Db::open);

    assert_guard_panic(outcome, &state.join("thegn/thegn.db"));
    assert!(
        !state.join("thegn").exists(),
        "the guard must run before creating the state directory"
    );
}

#[test]
fn open_at_refuses_test_write_under_real_state() {
    let isolated = isolated_state();
    let state = isolated.state_home();
    let path = state.join("thegn/probe.db");
    let outcome = std::panic::catch_unwind(|| Db::open_at(&path));

    assert_guard_panic(outcome, &path);
    assert!(
        !state.join("thegn").exists(),
        "the guard must run before creating the state directory"
    );
}

#[test]
fn read_only_open_does_not_trigger_the_write_guard() {
    let _isolated = isolated_state();
    let outcome = std::panic::catch_unwind(Db::open_read_only);

    assert!(
        outcome.is_ok(),
        "read-only open must not trigger the write guard"
    );
    assert!(outcome.unwrap().unwrap().is_none());
}

#[test]
fn open_existing_write_at_refuses_test_write_under_real_state() {
    let isolated = isolated_state();
    let state = isolated.state_home();
    let path = state.join("thegn/probe.db");
    let outcome = std::panic::catch_unwind(|| Db::open_existing_write_at(&path));

    assert_guard_panic(outcome, &path);
    assert!(
        !state.join("thegn").exists(),
        "the guard must run before touching the state directory"
    );
}

#[test]
fn open_at_allows_a_distinct_path() {
    let isolated = isolated_state();
    let path = isolated.root().join("elsewhere/x.db");

    assert!(Db::open_at(&path).is_ok());
}

#[test]
fn writable_opens_refuse_a_marked_root_and_write_nothing() {
    let isolated = isolated_state();
    let root = isolated.root().join("installed");
    std::fs::create_dir(&root).unwrap();
    let marker = root.join(crate::instance::layout_path("root_marker").unwrap());
    std::fs::write(&marker, "dev\n").unwrap();
    let path = root.join("thegn/thegn.db");

    let errors = [
        Db::open_at(&path).err(),
        Db::open_existing_write_at(&path).err(),
        Db::open_at_allowing_older_build(&path).err(),
    ];
    for error in errors {
        let error = error.expect("a marked root must be refused").to_string();
        assert!(
            error.contains("belongs to an installed instance"),
            "{error}"
        );
    }
    assert!(!root.join("thegn").exists());

    std::fs::remove_file(&marker).unwrap();
    assert!(Db::open_at(&path).is_ok());
}

#[test]
fn writable_paths_at_any_depth_and_through_aliases_are_refused() {
    let isolated = isolated_state();
    let root = isolated.root().join("marked-depths");
    std::fs::create_dir_all(root.join("nested/deeper")).unwrap();
    let marker = root.join(crate::instance::layout_path("root_marker").unwrap());
    std::fs::write(&marker, "dev\n").unwrap();
    let alias = isolated.root().join("state-alias");
    let aliased = crate::testenv::symlink_file(&root, &alias).unwrap();

    let paths = [root.join("direct.db"), root.join("nested/deeper/db.sqlite")];
    for path in paths {
        let error = Db::open_at(&path)
            .err()
            .expect("marked root must be refused")
            .to_string();
        assert!(
            error.contains("belongs to an installed instance"),
            "{error}"
        );
        assert!(!path.exists());
        assert!(!PathBuf::from(format!("{}.schema.lock", path.display())).exists());
    }

    if aliased {
        let alias_path = alias.join("nested/alias.db");
        let error = Db::open_at(&alias_path)
            .err()
            .expect("aliased marked root must be refused")
            .to_string();
        assert!(
            error.contains("belongs to an installed instance"),
            "{error}"
        );
        assert!(!alias_path.exists());
        assert!(!PathBuf::from(format!("{}.schema.lock", alias_path.display())).exists());
    }

    let compatible_path = root.join("compatible/deeper/db.sqlite");
    assert!(
        Db::open_compatible_at(
            &compatible_path,
            crate::db::SchemaOperation::LandRemoteTargetGuard,
        )
        .is_ok()
    );
    assert!(!compatible_path.exists());
    assert!(!PathBuf::from(format!("{}.schema.lock", compatible_path.display())).exists());
    let error = Db::open_compatible_at(
        &compatible_path,
        crate::db::SchemaOperation::LandLifecycleBookkeeping,
    )
    .err()
    .expect("compatible write under a marked root must be refused")
    .to_string();
    assert!(
        error.contains("belongs to an installed instance"),
        "{error}"
    );
    assert!(!compatible_path.exists());
    assert!(!PathBuf::from(format!("{}.schema.lock", compatible_path.display())).exists());
}

#[test]
fn compatible_read_does_not_create_a_schema_lease() {
    let isolated = isolated_state();
    let root = isolated.root().join("marked-read");
    std::fs::create_dir_all(root.join("thegn")).unwrap();
    let marker = root.join(crate::instance::layout_path("root_marker").unwrap());
    std::fs::write(&marker, "dev\n").unwrap();
    let source = isolated.root().join("compatible-source.db");
    drop(Db::open_at(&source).unwrap());
    let path = root.join("thegn/read.db");
    std::fs::copy(source, &path).unwrap();

    let lease = PathBuf::from(format!("{}.schema.lock", path.display()));
    assert!(
        Db::open_compatible_at(&path, crate::db::SchemaOperation::LandRemoteTargetGuard,).is_ok()
    );
    assert!(
        !lease.exists(),
        "read-only compatibility open created a lease"
    );
}
