use std::process::Command;

use thegn_core::store::{ControlStore, PairingRow};

#[test]
fn approving_an_expired_parked_token_exits_unsuccessfully() {
    let temp = tempfile::tempdir().unwrap();
    let state_home = temp.path().join("state");
    let home = temp.path().join("home");
    let config_home = home.join("config");
    let runtime_dir = temp.path().join("runtime");
    std::fs::create_dir_all(&config_home).unwrap();
    std::fs::create_dir_all(&runtime_dir).unwrap();
    let db_path = state_home.join("thegn/thegn.db");
    let db = thegn_core::db::Db::open_at(&db_path).unwrap();
    db.put_pairing(&PairingRow {
        pairing_id: "expired-token".into(),
        kind: "token".into(),
        token_hash: "fixture-hash".into(),
        scope: "read".into(),
        label: "fixture".into(),
        parent_id: None,
        created_at: 1,
        expires_at: Some(1),
        redeemed_at: None,
        approved_at: None,
        revoked_at: None,
        device_kind: None,
        device_policy: None,
        bound_peer: None,
        allow_topics: Vec::new(),
    })
    .unwrap();
    drop(db);

    let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("THEGN_") {
            command.env_remove(key);
        }
    }
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_STATE_HOME", state_home)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("THEGN_NO_MIGRATE", "1")
        .args(["pair", "approve", "expired-token"]);
    #[expect(
        clippy::disallowed_methods,
        reason = "process integration test waits for its isolated CLI child"
    )]
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("approved expired-token"));
}
