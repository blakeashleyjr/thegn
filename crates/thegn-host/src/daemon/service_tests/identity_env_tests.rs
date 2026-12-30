use super::session_identity_env;

#[test]
fn session_env_carries_id_and_endpoint_and_wins_over_caller() {
    let env = vec![
        ("FOO".to_string(), "bar".to_string()),
        ("THEGN_SESSION_ID".to_string(), "spoofed".to_string()),
        ("THEGN_CONTRACT".to_string(), "spoofed".to_string()),
    ];
    let out = session_identity_env("abc123", "/run/x/daemon.sock", &env);
    let contract: Vec<_> = out.iter().filter(|(k, _)| k == "THEGN_CONTRACT").collect();
    assert_eq!(contract, [&("THEGN_CONTRACT".into(), "1".into())]);
    assert!(out.contains(&("FOO".into(), "bar".into())));
    assert!(out.contains(&("THEGN_SESSION_ID".into(), "abc123".into())));
    assert!(out.contains(&("THEGN_CONTROL_SOCKET".into(), "/run/x/daemon.sock".into())));
    assert_eq!(
        out.iter().filter(|(k, _)| k == "THEGN_SESSION_ID").count(),
        1
    );
}

#[test]
fn an_unbound_endpoint_is_not_exported() {
    // Even a caller-supplied THEGN_CONTROL_SOCKET is dropped (the daemon's
    // alone to set), so nothing names a path that is not bound.
    let env = vec![(
        "THEGN_CONTROL_SOCKET".to_string(),
        "/elsewhere.sock".to_string(),
    )];
    let out = session_identity_env("abc123", "", &env);
    assert!(out.contains(&("THEGN_SESSION_ID".into(), "abc123".into())));
    assert!(
        out.iter().all(|(key, _)| key != "THEGN_CONTROL_SOCKET"),
        "{out:?}"
    );
}

#[test]
fn session_env_strips_the_stage_launch_id() {
    let env = vec![(
        super::super::stage_launch::STAGE_LAUNCH_ENV.into(),
        "a".repeat(32),
    )];
    let out = session_identity_env("session", "/run/x/daemon.sock", &env);
    assert!(
        out.iter()
            .all(|(key, _)| key != super::super::stage_launch::STAGE_LAUNCH_ENV)
    );
}

#[test]
fn session_identity_env_strips_the_stage_config_digest() {
    let env = vec![(
        thegn_core::pipeline_launch_digest::STAGE_CONFIG_DIGEST_ENV.into(),
        "a".repeat(64),
    )];
    let out = session_identity_env("session", "/run/x/daemon.sock", &env);
    assert!(
        out.iter()
            .all(|(key, _)| { key != thegn_core::pipeline_launch_digest::STAGE_CONFIG_DIGEST_ENV })
    );
}

#[test]
fn session_identity_env_strips_the_stage_run_generation() {
    let env = vec![(
        super::super::stage_launch::STAGE_RUN_GEN_ENV.into(),
        "17".into(),
    )];
    let out = session_identity_env("session", "/run/x/daemon.sock", &env);
    assert!(
        out.iter()
            .all(|(key, _)| key != super::super::stage_launch::STAGE_RUN_GEN_ENV)
    );
}
