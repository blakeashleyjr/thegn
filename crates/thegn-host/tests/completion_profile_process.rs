use std::fs;
use std::process::Command;

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test runs the binary off any event loop"
)]
fn completing_profile_from_an_inherited_profile_reads_sibling_roots_without_rerooting() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("app");
    let profiles = base.join("profiles");
    let personal = profiles.join("personal");
    fs::create_dir_all(personal.join("state")).unwrap();
    fs::create_dir_all(personal.join("config/git")).unwrap();
    fs::create_dir_all(personal.join("config/gh")).unwrap();
    fs::create_dir_all(personal.join("gnupg")).unwrap();
    fs::create_dir_all(profiles.join("work")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_thegn"))
        .env_clear()
        .env("COMPLETE", "bash")
        .env("_CLAP_COMPLETE_INDEX", "2")
        .env("THEGN_DIR", &personal)
        .env("THEGN_PROFILE", "personal")
        .env("XDG_CONFIG_HOME", temp.path().join("config"))
        .env("XDG_STATE_HOME", temp.path().join("state"))
        .env("XDG_CACHE_HOME", temp.path().join("cache"))
        .env("XDG_RUNTIME_DIR", temp.path().join("runtime"))
        .args(["--", "thegn", "--profile", "wo"])
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.lines().any(|line| line == "work"), "{stdout:?}");
    assert!(!personal.join("profiles").exists());
}
