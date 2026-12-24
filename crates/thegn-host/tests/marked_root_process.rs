//! THE-4035: this debug test binary must refuse an installed instance's state
//! root before anything, the crash writer included, can write there.

#![cfg(unix)]
#![expect(clippy::disallowed_methods, reason = "fixture owns CLI children")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn thegn(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_thegn"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .env("THEGN_PANIC_TEST", "1")
        .output()
        .unwrap()
}

fn thegn_in_profile(home: &Path, args: &[&str], profile: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_thegn"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("XDG_STATE_HOME", home.join("profile-state"))
        .env("THEGN_DEFAULT_STATE_HOME", home.join("state"))
        .env("THEGN_PROFILE", profile)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .env("THEGN_PANIC_TEST", "1")
        .output()
        .unwrap()
}

/// Every path below `root`, sorted.
fn tree(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path.clone());
            }
            found.push(path);
        }
    }
    found.sort();
    found
}

#[test]
fn debug_build_refuses_a_marked_root_and_writes_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let state = home.join("state");
    // The directories a crash report or startup log would land in exist, so a
    // stray write cannot fail for want of a parent.
    std::fs::create_dir_all(state.join("thegn/logs")).unwrap();
    std::fs::create_dir(state.join("thegn/crash")).unwrap();
    let marker = state.join(thegn_core::instance::layout_path("root_marker").unwrap());
    std::fs::write(&marker, "stable\n").unwrap();
    let before = tree(home);

    for args in [&["repo", "list"][..], &["daemon"], &["doctor"], &[]] {
        let output = thegn(home, args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?} succeeded");
        assert!(
            stderr.contains("belongs to an installed instance") && stderr.contains("thegn-dev"),
            "{args:?}: {stderr}"
        );
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
        assert_eq!(tree(home), before, "{args:?} wrote to a marked root");
    }

    let stderr_log = state.join("thegn/logs/thegn-stderr.log");
    std::fs::write(&stderr_log, "existing startup log\n").unwrap();
    let before_log = std::fs::read(&stderr_log).unwrap();
    let before_with_log = tree(home);
    let selector_error = thegn(home, &["--instance"]);
    assert!(!selector_error.status.success());
    assert_eq!(std::fs::read(&stderr_log).unwrap(), before_log);
    let completion = Command::new(env!("CARGO_BIN_EXE_thegn"))
        .env_clear()
        .env("HOME", home)
        .env("XDG_STATE_HOME", &state)
        .env("COMPLETE", "bash")
        .output()
        .unwrap();
    assert!(!completion.status.success());
    assert_eq!(std::fs::read(&stderr_log).unwrap(), before_log);

    let named = thegn_in_profile(home, &["repo", "list"], "work");
    assert!(!named.status.success());
    assert_eq!(std::fs::read(&stderr_log).unwrap(), before_log);
    assert_eq!(tree(home), before_with_log);

    // Commands that open no state still work beside an installed instance.
    assert!(thegn(home, &["--version"]).status.success());
    assert!(thegn(home, &["config", "path"]).status.success());
    assert_eq!(tree(home), before_with_log);

    // Control: without the marker the same run reaches the deliberate panic and
    // its crash report, so the assertions above are not vacuous.
    std::fs::remove_file(&marker).unwrap();
    assert!(!thegn(home, &["repo", "list"]).status.success());
    let reports = std::fs::read_dir(state.join("thegn/crash"))
        .unwrap()
        .count();
    assert_eq!(reports, 1);
}
