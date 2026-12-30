//! `pair direct new --qr` must say that the token it leads to carries none of
//! the phone restrictions (THE-4616).
#![cfg(feature = "iroh")]

use std::process::Command;

#[test]
fn pair_direct_new_qr_warns_that_the_token_is_unrestricted() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config_home = home.join("config");
    let runtime_dir = temp.path().join("runtime");
    std::fs::create_dir_all(&config_home).unwrap();
    std::fs::create_dir_all(&runtime_dir).unwrap();
    let endpoint_id = iroh::SecretKey::from_bytes(&[0xA1; 32])
        .public()
        .to_string();

    let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("THEGN_") {
            command.env_remove(key);
        }
    }
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_STATE_HOME", temp.path().join("state"))
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("THEGN_NO_MIGRATE", "1")
        // Piped stdout has no window size; keep the QR from being refused.
        .env("COLUMNS", "200")
        .args(["pair", "direct", "new", "--endpoint-id", &endpoint_id])
        .args(["--address", "192.0.2.1:1", "--qr"]);
    #[expect(
        clippy::disallowed_methods,
        reason = "process integration test waits for its isolated CLI child"
    )]
    let output = command.output().unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("ordinary control token, not a restricted phone token"),
        "{stdout}"
    );
}
