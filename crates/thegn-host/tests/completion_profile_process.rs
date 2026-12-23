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
    assert!(
        !personal.join("state/thegn/thegn.db").exists(),
        "a <TAB> must not create the inherited profile's DB"
    );
    assert!(
        !temp.path().join("state").exists(),
        "a <TAB> must not create the state dir"
    );
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test runs the binary off any event loop"
)]
fn completing_from_a_fresh_default_profile_creates_no_state_dir() {
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("app");
    fs::create_dir_all(app.join("profiles/work")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_thegn"))
        .env_clear()
        .env("COMPLETE", "bash")
        .env("_CLAP_COMPLETE_INDEX", "2")
        .env("HOME", temp.path().join("home"))
        .env("THEGN_DIR", &app)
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
    assert!(
        !temp.path().join("state").exists(),
        "a <TAB> must not create the state dir"
    );
}

// Unix-only: the `file:` token fixture sets a Unix mode.
#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test runs the binary off any event loop"
)]
fn profile_secret_resolution_does_not_create_default_profile_db() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config.toml");
    // A `file:` ref: a named profile drops ambient token variables.
    let token = temp.path().join("token");
    fs::write(&token, "x").unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(
        &config,
        format!(
            "[env.fixture.provider]\nprovider = \"fly\"\napi_key_env = \"file:{}\"\n",
            token.display()
        ),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_thegn"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", temp.path().join("home"))
        .env("THEGN_DIR", temp.path().join("app"))
        .env("XDG_CONFIG_HOME", temp.path().join("config"))
        .env("XDG_STATE_HOME", temp.path().join("state"))
        .env("XDG_CACHE_HOME", temp.path().join("cache"))
        .env("XDG_RUNTIME_DIR", temp.path().join("runtime"))
        .arg("--config")
        .arg(&config)
        .args(["--profile", "p", "secret", "list"])
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stdout
            .lines()
            .any(|line| line.contains("env.fixture.provider.api_key_env")
                && line.contains("resolves")),
        "{stdout:?}"
    );
    assert!(
        !temp.path().join("state/thegn/thegn.db").exists(),
        "a --profile run must not create the default profile's DB"
    );
}
