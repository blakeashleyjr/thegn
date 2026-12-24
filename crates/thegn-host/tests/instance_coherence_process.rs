use std::fs;
use std::process::{Command, Stdio};

#[test]
fn mixed_dev_roots_refuse_without_touching_database_or_crash_state() {
    let home = tempfile::tempdir().expect("isolated home");
    let home_path = home.path();
    let stable_state = home_path.join(".local/state");
    let dev_config = home_path.join(".config/thegn-dev");
    let dev_home = home_path.join(".thegn-devel/home");
    let db_dir = stable_state.join("thegn");
    fs::create_dir_all(&db_dir).expect("stable DB directory");
    fs::create_dir_all(&dev_config).expect("dev config directory");
    fs::create_dir_all(&dev_home).expect("dev app-home directory");
    fs::write(db_dir.join("thegn.db"), b"existing stable database").expect("seed DB");
    fs::write(db_dir.join("thegn.db-wal"), b"existing WAL").expect("seed WAL");
    fs::write(db_dir.join("thegn.db-shm"), b"existing SHM").expect("seed SHM");

    #[expect(
        clippy::disallowed_methods,
        reason = "process integration test executes the real doctor CLI"
    )]
    let output = Command::new(env!("CARGO_BIN_EXE_thegn"))
        .env_clear()
        .env("HOME", home_path)
        .env("USERPROFILE", home_path)
        .env("THEGN_INSTANCE", "dev")
        .env("THEGN_NO_MIGRATE", "1")
        .env("THEGN_CONFIG_DIR", &dev_config)
        .env("THEGN_DIR", &dev_home)
        .env("XDG_STATE_HOME", &stable_state)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .arg("doctor")
        .stdin(Stdio::null())
        .output()
        .expect("run isolated doctor");

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("instance roots disagree"), "{stderr}");
    assert!(
        stderr.contains(stable_state.to_string_lossy().as_ref()),
        "{stderr}"
    );
    assert!(
        stderr.contains(dev_config.to_string_lossy().as_ref()),
        "{stderr}"
    );
    assert!(
        stderr.contains(dev_home.to_string_lossy().as_ref()),
        "{stderr}"
    );
    assert!(stderr.contains("marker missing"), "{stderr}");
    assert_eq!(
        fs::read(db_dir.join("thegn.db")).expect("DB remains"),
        b"existing stable database"
    );
    assert_eq!(
        fs::read(db_dir.join("thegn.db-wal")).expect("WAL remains"),
        b"existing WAL"
    );
    assert_eq!(
        fs::read(db_dir.join("thegn.db-shm")).expect("SHM remains"),
        b"existing SHM"
    );
    assert!(!db_dir.join("instance").exists());
    assert!(!dev_config.join("instance").exists());
    assert!(!dev_home.join("instance").exists());
    assert!(!db_dir.join("crash-reports").exists());
}

/// A cargo build is at no managed install path, so it selects no instance. It
/// must run on unmarked roots, leave no marker, and still refuse marked ones.
#[test]
fn an_unmanaged_binary_runs_on_unmarked_roots_and_refuses_marked_ones() {
    let home = tempfile::tempdir().expect("isolated home");
    thegn_core::fsperm::restrict_dir_to_owner(home.path()).expect("private home");
    let state = home.path().join("state");
    let config = home.path().join("config");
    let app_home = home.path().join("app");
    #[expect(
        clippy::disallowed_methods,
        reason = "process integration test executes the real CLI"
    )]
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_thegn"))
            .env_clear()
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("THEGN_CONFIG_DIR", &config)
            .env("THEGN_DIR", &app_home)
            .env("XDG_STATE_HOME", &state)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .args(["recent"])
            .stdin(Stdio::null())
            .output()
            .expect("run the CLI")
    };

    let output = run();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let markers = [
        state.join("thegn/instance"),
        config.join("instance"),
        app_home.join("instance"),
    ];
    for marker in &markers {
        assert!(!marker.exists(), "{}", marker.display());
    }

    fs::create_dir_all(&config).expect("config root");
    fs::write(&markers[1], "stable 00000000-0000-5000-8000-000000000001\n").expect("marker");
    let output = run();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("cannot determine the thegn instance"),
        "{stderr}"
    );
}
