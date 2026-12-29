use super::*;
use thegn_core::config::{
    CustomVpnConfig, NetbirdConfig, OpenvpnConfig, TailscaleConfig, VpnConfig, VpnProviderKind,
    WireguardConfig, ZerotierConfig,
};
use thegn_core::sandbox::build_vpn_spec;

/// Build a resolved VpnSpec the way `resolve_scoped` would, for a given config.
fn spec(cfg: VpnConfig) -> VpnSpec {
    build_vpn_spec(
        &cfg,
        "thegn-repo-feat",
        thegn_core::config::SandboxProfile::Hardened,
    )
    .expect("provider enabled")
}

fn ts_cfg() -> VpnConfig {
    let mut c = VpnConfig {
        provider: VpnProviderKind::Tailscale,
        ..VpnConfig::default()
    };
    // A literal auth key so resolve_identity needs no env/file.
    c.tailscale = TailscaleConfig {
        auth_key: "tskey-abc123".into(),
        ..TailscaleConfig::default()
    };
    c
}

fn flag_val<'a>(flags: &'a [String], flag: &str) -> Option<&'a str> {
    flags
        .iter()
        .position(|f| f == flag)
        .and_then(|i| flags.get(i + 1))
        .map(String::as_str)
}

fn env_val<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

#[test]
fn factory_kind_matches_provider() {
    assert_eq!(for_provider(&spec(ts_cfg())).kind(), "tailscale");
    let mut hs = ts_cfg();
    hs.provider = VpnProviderKind::Headscale;
    assert_eq!(for_provider(&spec(hs)).kind(), "headscale");
}

#[test]
fn tailscale_tun_plan_isolates_caps_to_sidecar() {
    let s = spec(ts_cfg()); // default mode = sidecar => TUN
    let p = for_provider(&s);
    let plan = p.sidecar_plan("thegn-repo-feat-tgvpn").unwrap();
    assert_eq!(plan.image, "docker.io/tailscale/tailscale:stable");
    // NET_ADMIN + tun device live on the sidecar.
    assert!(plan.run_flags.iter().any(|f| f == "NET_ADMIN"));
    assert_eq!(flag_val(&plan.run_flags, "--device"), Some("/dev/net/tun"));
    assert_eq!(
        flag_val(&plan.run_flags, "--hostname"),
        Some("thegn-repo-feat")
    );
    assert_eq!(env_val(&plan.env, "TS_AUTHKEY"), Some("tskey-abc123"));
    assert_eq!(env_val(&plan.env, "TS_USERSPACE"), Some("false"));
    assert!(plan.proxy.is_none());
    // Requirements: worktree clean, sidecar carries the burden.
    let req = p.requirements();
    assert!(!req.worktree_needs_net_admin && !req.worktree_needs_tun);
    assert!(req.sidecar_needs_net_admin && req.sidecar_needs_tun);
    // MagicDNS.
    assert_eq!(p.dns().nameserver.as_deref(), Some("100.100.100.100"));
}

#[test]
fn tailscale_userspace_plan_uses_proxy_no_caps() {
    let mut c = ts_cfg();
    c.mode = VpnMode::Proxy;
    let s = spec(c);
    let p = for_provider(&s);
    let plan = p.sidecar_plan("c-tgvpn").unwrap();
    // No NET_ADMIN/tun in userspace mode.
    assert!(!plan.run_flags.iter().any(|f| f == "NET_ADMIN"));
    assert_eq!(env_val(&plan.env, "TS_USERSPACE"), Some("true"));
    assert_eq!(env_val(&plan.env, "TS_SOCKS5_SERVER"), Some("0.0.0.0:1055"));
    let proxy = plan.proxy.expect("userspace exposes a proxy");
    assert_eq!(proxy.all_proxy, "socks5://127.0.0.1:1055");
    // Requirements clean on both sides for userspace.
    let req = p.requirements();
    assert!(!req.sidecar_needs_tun && !req.worktree_needs_tun);
}

#[test]
fn headscale_sets_login_server_and_tags_in_extra_args() {
    let mut c = ts_cfg();
    c.provider = VpnProviderKind::Headscale;
    c.tailscale.login_server = "https://hs.example.com".into();
    c.tailscale.tags = vec!["tag:dev".into(), "tag:ci".into()];
    c.tailscale.accept_routes = true;
    let plan = for_provider(&spec(c)).sidecar_plan("c-tgvpn").unwrap();
    let extra = env_val(&plan.env, "TS_EXTRA_ARGS").unwrap();
    assert!(extra.contains("--login-server=https://hs.example.com"));
    assert!(extra.contains("--advertise-tags=tag:dev,tag:ci"));
    assert!(extra.contains("--accept-routes"));
    assert!(extra.contains("--ephemeral")); // default ephemeral = true
}

#[test]
fn tailscale_missing_auth_key_errors() {
    let mut c = ts_cfg();
    c.tailscale.auth_key = "env:TG_TEST_DEFINITELY_UNSET_KEY".into();
    let s = spec(c);
    assert!(for_provider(&s).sidecar_plan("c-tgvpn").is_err());
}

#[test]
fn sidecar_argv_uses_owner_only_env_file_not_secret_values() {
    let plan = for_provider(&spec(ts_cfg()))
        .sidecar_plan("tg-secret-argv")
        .unwrap();
    let env_path = std::path::Path::new("/state/thegn/vpn/tg-secret-argv/environment");
    let args = sidecar_run_args(&plan, &[], Some(env_path));
    assert_eq!(flag_val(&args, "--env-file"), env_path.to_str());
    assert!(!args.iter().any(|arg| arg.contains("tskey-abc123")));
    assert!(!args.iter().any(|arg| arg == "-e"));
}

#[test]
fn sidecar_argv_carries_managed_and_profile_owner_labels() {
    let plan = for_provider(&spec(ts_cfg()))
        .sidecar_plan("tg-owned-sidecar")
        .unwrap();
    let args = sidecar_run_args(&plan, &[], None);
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--label", "thegn.managed=true"])
    );
    assert!(
        args.windows(2)
            .any(|pair| pair[0] == "--label" && pair[1].starts_with("thegn.owner="))
    );
}

#[test]
fn plan_fingerprint_tracks_credentials_routes_and_image() {
    let baseline = spec(ts_cfg());
    let baseline_plan = for_provider(&baseline)
        .sidecar_plan("vpn-fingerprint")
        .unwrap();
    let first = plan_fingerprint(&baseline_plan);
    let second = plan_fingerprint(
        &for_provider(&spec(ts_cfg()))
            .sidecar_plan("another-container-name")
            .unwrap(),
    );
    assert_eq!(first, second, "container identity is not part of the plan");
    assert_eq!(first.len(), 64);
    assert!(
        first
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );

    let mut credentials = ts_cfg();
    credentials.tailscale.auth_key = "tskey-changed".into();
    assert_ne!(
        first,
        plan_fingerprint(
            &for_provider(&spec(credentials))
                .sidecar_plan("vpn-fingerprint")
                .unwrap()
        )
    );

    let mut routes = ts_cfg();
    routes
        .tailscale
        .advertise_routes
        .push("10.42.0.0/16".into());
    assert_ne!(
        first,
        plan_fingerprint(
            &for_provider(&spec(routes))
                .sidecar_plan("vpn-fingerprint")
                .unwrap()
        )
    );

    let mut image = ts_cfg();
    image.sidecar_image = "example.invalid/tailscale:test".into();
    assert_ne!(
        first,
        plan_fingerprint(
            &for_provider(&spec(image))
                .sidecar_plan("vpn-fingerprint")
                .unwrap()
        )
    );
}

#[test]
fn sidecar_argv_carries_the_plan_fingerprint_label() {
    let plan = for_provider(&spec(ts_cfg()))
        .sidecar_plan("vpn-label")
        .unwrap();
    let expected = format!("{VPN_PLAN_LABEL}={}", plan_fingerprint(&plan));
    let args = sidecar_run_args(&plan, &[], None);
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--label", expected.as_str()])
    );
}

#[test]
fn existing_sidecar_classification_table() {
    for (stdout, expected) in [
        (
            "true|abc\n",
            ExistingSidecar::Running {
                plan: Some("abc".into()),
            },
        ),
        ("true|<no value>", ExistingSidecar::Running { plan: None }),
        ("true|", ExistingSidecar::Running { plan: None }),
        ("true", ExistingSidecar::Running { plan: None }),
        ("false|abc", ExistingSidecar::NotRunning),
        ("", ExistingSidecar::NotRunning),
    ] {
        assert_eq!(classify_existing(stdout), expected, "stdout: {stdout:?}");
    }
}

#[cfg(unix)]
#[test]
fn running_sidecar_with_another_plan_is_refused_without_side_effects() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let script = dir.path().join("fake.sh");
    let log = dir.path().join("log");
    std::fs::write(
        &script,
        format!(
            "if [ \"$1\" = inspect ]; then printf '%s\\n' 'true|deadbeef'; else printf '%s\\n' \"$1\" >> '{}'; fi\n",
            log.display()
        ),
    )
    .unwrap();
    let plan = for_provider(&spec(ts_cfg()))
        .sidecar_plan("vpn-drift")
        .unwrap();
    let rt = OciRuntime::new(vec!["sh".into(), script.display().to_string()]);

    let result = run_sidecar(&rt, &plan);
    assert!(matches!(
        result,
        Err(ref error)
            if matches!(error.downcast_ref::<VpnSidecarDrift>(), Some(VpnSidecarDrift { found: Some(found), .. }) if found == "deadbeef")
    ));
    assert!(
        !log.exists(),
        "drift refusal must not remove or run the sidecar"
    );
}

#[cfg(unix)]
#[test]
fn running_sidecar_with_the_same_plan_is_reused() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let script = dir.path().join("fake.sh");
    let log = dir.path().join("log");
    let plan = for_provider(&spec(ts_cfg()))
        .sidecar_plan("vpn-reuse")
        .unwrap();
    std::fs::write(
        &script,
        format!(
            "if [ \"$1\" = inspect ]; then printf '%s\\n' 'true|{}'; else printf '%s\\n' \"$1\" >> '{}'; fi\n",
            plan_fingerprint(&plan),
            log.display()
        ),
    )
    .unwrap();
    let rt = OciRuntime::new(vec!["sh".into(), script.display().to_string()]);

    run_sidecar(&rt, &plan).unwrap();
    assert!(
        !log.exists(),
        "matching plan should be reused without run or rm"
    );
}

#[cfg(unix)]
#[test]
fn sidecar_record_round_trips_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    use thegn_core::testenv::IsolatedState;

    let _state = IsolatedState::new();
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let script = dir.path().join("fake.sh");
    std::fs::write(
        &script,
        "if [ \"$1\" = inspect ]; then printf '%s\\n' 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'; fi\n",
    )
    .unwrap();
    let runtime = OciRuntime::new(vec!["sh".into(), script.display().to_string()]);

    let recorded = record_sidecar(&runtime, "c-tgvpn").unwrap();
    assert_eq!(recorded_sidecar("c-tgvpn").unwrap(), recorded);
    let parsed = read_sidecar_record("c-tgvpn").unwrap();
    assert!(parsed.worktree.is_some());
    assert_eq!(parsed.generation, Some(1));
    assert_eq!(parsed.placement.as_deref(), Some("local"));
    let path = std::env::var("XDG_STATE_HOME").unwrap();
    let path = std::path::PathBuf::from(path).join("thegn/vpn-runtime");
    assert_eq!(thegn_core::fsperm::mode_bits(&path).unwrap(), Some(0o700));
    assert_eq!(
        thegn_core::fsperm::mode_bits(&path.join("c-tgvpn.json")).unwrap(),
        Some(0o600)
    );
}

#[test]
fn old_format_sidecar_record_still_parses() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let dir = sidecar_record_dir().unwrap();
    dir.write_owner_only_atomic(
        &sidecar_record_name("c-tgvpn"),
        br#"{"version":1,"container":"c-tgvpn","prefix":["podman"],"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
    )
    .unwrap();

    let recorded = recorded_sidecar("c-tgvpn").expect("old record remains usable");
    assert_eq!(recorded.runtime, OciRuntime::podman());
    assert_eq!(recorded.id, "a".repeat(64));
}

#[cfg(unix)]
#[test]
fn sidecar_record_mismatched_worktree_refuses_before_runtime_use() {
    use std::os::unix::fs::PermissionsExt;

    let _state = thegn_core::testenv::IsolatedState::new();
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let script = dir.path().join("fake.sh");
    std::fs::write(
        &script,
        "if [ \"$1\" = inspect ]; then printf '%s\\n' 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'; fi\n",
    )
    .unwrap();
    let runtime = OciRuntime::new(vec!["sh".into(), script.display().to_string()]);
    record_sidecar(&runtime, "c-tgvpn").unwrap();

    let other_worktree = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let error = recorded_sidecar_for_worktree("c-tgvpn", other_worktree.path(), None)
        .expect_err("different worktree must be refused");
    assert!(error.downcast_ref::<SidecarWorktreeMismatch>().is_some());
    assert!(error.to_string().contains("sidecar belongs to"));
}

#[cfg(unix)]
#[test]
fn sidecar_record_stale_generation_refuses() {
    use std::os::unix::fs::PermissionsExt;

    let _state = thegn_core::testenv::IsolatedState::new();
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let script = dir.path().join("fake.sh");
    std::fs::write(
        &script,
        "if [ \"$1\" = inspect ]; then printf '%s\\n' 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'; fi\n",
    )
    .unwrap();
    let runtime = OciRuntime::new(vec!["sh".into(), script.display().to_string()]);
    record_sidecar(&runtime, "c-tgvpn").unwrap();
    let worktree = std::env::current_dir().unwrap();
    let error = recorded_sidecar_for_worktree("c-tgvpn", &worktree, Some(2))
        .expect_err("lower generation must be refused");
    assert!(error.downcast_ref::<SidecarGenerationStale>().is_some());
    assert!(recorded_sidecar_for_worktree("c-tgvpn", &worktree, Some(1)).is_ok());
}

#[test]
fn share_sidecar_identity_and_pending_teardown_are_generation_fenced() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let worktree = tempfile::tempdir().unwrap();
    write_sidecar_record_for_test("c-tgvpn", worktree.path(), &"a".repeat(64), 1, Vec::new())
        .unwrap();
    let expected = recorded_sidecar_for_share("c-tgvpn", worktree.path()).unwrap();
    assert_eq!(expected.generation, Some(1));
    assert_eq!(expected.placement.as_deref(), Some("local"));
    assert!(expected.worktree.is_some());

    write_sidecar_record_for_test("c-tgvpn", worktree.path(), &"a".repeat(64), 2, vec![443])
        .unwrap();
    let error = mark_share_teardown_pending("c-tgvpn", worktree.path(), &expected, 8443)
        .expect_err("old generation cannot mutate the replacement record");
    assert!(error.to_string().contains("changed sidecar identity"));
    let error = clear_share_teardown_pending("c-tgvpn", worktree.path(), &expected, 443)
        .expect_err("old generation cannot clear the replacement retry row");
    assert!(error.to_string().contains("changed sidecar identity"));
    assert_eq!(pending_teardowns("c-tgvpn").unwrap(), vec![443]);
}

#[cfg(unix)]
#[test]
fn share_attestation_refuses_a_same_name_container_with_another_id() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let worktree = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake-runtime.sh");
    std::fs::write(
        &script,
        "if [ \"$1\" = inspect ]; then printf '%s\\n' 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'; fi\n",
    )
    .unwrap();
    let runtime = OciRuntime::new(vec!["sh".into(), script.display().to_string()]);
    let recorded =
        record_sidecar_for_worktree(&runtime, "c-tgvpn", worktree.path(), "remote:build-host")
            .unwrap();

    assert_eq!(recorded.placement.as_deref(), Some("remote:build-host"));
    attest_sidecar_for_share("c-tgvpn", worktree.path(), &recorded).unwrap();

    let owner = canonical_caller_worktree(worktree.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    write_sidecar_record(
        "c-tgvpn",
        &SidecarRecord {
            version: 1,
            container: "c-tgvpn".into(),
            prefix: runtime.prefix.clone(),
            id: "a".repeat(64),
            worktree: Some(owner),
            generation: Some(2),
            placement: Some("remote:build-host".into()),
            pending_teardown: Vec::new(),
        },
    )
    .unwrap();
    let current = recorded_sidecar_for_share("c-tgvpn", worktree.path()).unwrap();
    let error = attest_sidecar_for_share("c-tgvpn", worktree.path(), &current)
        .expect_err("same-name target with a different immutable id must be refused");
    assert!(error.to_string().contains("target does not match"));
}

#[cfg(unix)]
#[test]
fn share_attestation_refuses_a_changed_remote_runtime_before_contacting_it() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let worktree = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("wrong-host-contacted");
    let script_a = dir.path().join("host-a.sh");
    let script_b = dir.path().join("host-b.sh");
    let id = "c".repeat(64);
    std::fs::write(
        &script_a,
        format!(r#"if [ "$1" = inspect ]; then printf '%s\n' '{id}'; fi"#),
    )
    .unwrap();
    std::fs::write(
        &script_b,
        format!(
            r#"touch '{}'
if [ "$1" = inspect ]; then printf '%s\n' '{}'; fi"#,
            marker.display(),
            id
        ),
    )
    .unwrap();
    let host_a = OciRuntime::new(vec!["sh".into(), script_a.display().to_string()]);
    let host_b = OciRuntime::new(vec!["sh".into(), script_b.display().to_string()]);
    let recorded =
        record_sidecar_for_worktree(&host_a, "c-tgvpn", worktree.path(), "remote:host-a").unwrap();

    write_sidecar_record(
        "c-tgvpn",
        &SidecarRecord {
            version: 1,
            container: "c-tgvpn".into(),
            prefix: host_b.prefix,
            id,
            worktree: recorded.worktree.clone(),
            generation: recorded.generation,
            placement: Some("remote:host-b".into()),
            pending_teardown: Vec::new(),
        },
    )
    .unwrap();

    let error = attest_sidecar_for_share("c-tgvpn", worktree.path(), &recorded)
        .expect_err("a changed host/runtime must not receive share commands");
    assert!(error.to_string().contains("identity changed"), "{error:#}");
    assert!(!marker.exists(), "wrong host runtime was contacted");
}

#[cfg(unix)]
#[test]
fn sidecar_record_refuses_a_non_hex_container_id() {
    use thegn_core::testenv::IsolatedState;

    let _state = IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake.sh");
    std::fs::write(&script, "printf '%s\\n' deadbeef\n").unwrap();
    let runtime = OciRuntime::new(vec!["sh".into(), script.display().to_string()]);

    assert!(record_sidecar(&runtime, "c-tgvpn").is_err());
    let root = std::path::PathBuf::from(std::env::var("XDG_STATE_HOME").unwrap())
        .join("thegn/vpn-runtime/c-tgvpn.json");
    assert!(!root.exists());
}

#[test]
fn sidecar_record_missing_is_a_typed_refusal() {
    let _state = thegn_core::testenv::IsolatedState::new();

    let result = recorded_sidecar("c-tgvpn");
    assert!(matches!(result, Err(ref error) if error.to_string().contains("no recorded runtime")));
    let state = std::path::PathBuf::from(std::env::var("XDG_STATE_HOME").unwrap());
    assert!(!state.join("thegn/vpn-runtime").exists());
}

#[test]
fn pending_teardowns_if_recorded_treats_missing_record_as_empty() {
    let _state = thegn_core::testenv::IsolatedState::new();

    assert_eq!(
        pending_teardowns_if_recorded("c-tgvpn").unwrap(),
        Vec::<u16>::new()
    );
    assert!(pending_teardowns("c-tgvpn").is_err());
}

#[test]
fn sidecar_record_empty_runtime_prefix_has_specific_error() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let runtime = OciRuntime::new(Vec::new());

    let result = record_sidecar(&runtime, "c-tgvpn");
    assert!(
        matches!(result, Err(ref error) if error.to_string().contains("has no runtime prefix to record"))
    );
}

#[cfg(unix)]
#[test]
fn sidecar_record_down_removes_only_on_matching_runtime() {
    use thegn_core::testenv::IsolatedState;

    let _state = IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake.sh");
    std::fs::write(
        &script,
        "if [ \"$1\" = inspect ]; then printf '%s\\n' 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'; fi\n",
    )
    .unwrap();
    let runtime_a = OciRuntime::new(vec!["sh".into(), script.display().to_string()]);
    let runtime_b = OciRuntime::new(vec!["other-runtime".into()]);
    record_sidecar(&runtime_a, "c-tgvpn").unwrap();
    let s = spec(ts_cfg());
    let provider = for_provider(&s);

    provider.down(&runtime_b, "c-tgvpn").unwrap();
    assert!(recorded_sidecar("c-tgvpn").is_ok());
    provider.down(&runtime_a, "c-tgvpn").unwrap();
    assert!(recorded_sidecar("c-tgvpn").is_err());
}

#[test]
fn wireguard_plan_mounts_conf_and_adds_tun() {
    let mut c = VpnConfig {
        provider: VpnProviderKind::Wireguard,
        ..VpnConfig::default()
    };
    c.wireguard = WireguardConfig {
        config_path: "/etc/wireguard/dev.conf".into(),
        config: String::new(),
    };
    let plan = for_provider(&spec(c)).sidecar_plan("c-tgvpn").unwrap();
    assert!(plan.run_flags.iter().any(|f| f == "NET_ADMIN"));
    assert_eq!(
        plan.mounts,
        vec![(
            "/etc/wireguard/dev.conf".to_string(),
            "/etc/wireguard/wg0.conf".to_string()
        )]
    );
    assert!(plan.files.is_empty());
}

#[test]
fn wireguard_inline_config_materializes_a_file() {
    let mut c = VpnConfig {
        provider: VpnProviderKind::Wireguard,
        ..VpnConfig::default()
    };
    c.wireguard.config = "[Interface]\nPrivateKey=xxx\n".into();
    let plan = for_provider(&spec(c)).sidecar_plan("c-tgvpn").unwrap();
    assert_eq!(plan.files.len(), 1);
    assert_eq!(plan.files[0].dest, "/etc/wireguard/wg0.conf");
    assert!(plan.files[0].contents.contains("PrivateKey"));
}

#[test]
fn wireguard_without_config_errors() {
    let c = VpnConfig {
        provider: VpnProviderKind::Wireguard,
        ..VpnConfig::default()
    };
    assert!(for_provider(&spec(c)).sidecar_plan("c-tgvpn").is_err());
}

#[test]
fn openvpn_plan_mounts_config_and_creds() {
    let mut c = VpnConfig {
        provider: VpnProviderKind::Openvpn,
        ..VpnConfig::default()
    };
    c.openvpn = OpenvpnConfig {
        config_path: "/home/me/dev.ovpn".into(),
        auth_user_pass: "user\npass".into(),
        extra_args: vec!["--verb".into(), "3".into()],
    };
    let plan = for_provider(&spec(c)).sidecar_plan("c-tgvpn").unwrap();
    assert!(plan.command.iter().any(|a| a == "--config"));
    assert!(plan.command.iter().any(|a| a == "--auth-user-pass"));
    assert!(plan.command.iter().any(|a| a == "--verb"));
    // creds materialized, config bind-mounted.
    assert_eq!(plan.files.len(), 1);
    assert_eq!(plan.files[0].contents, "user\npass");
    assert!(plan.mounts.iter().any(|(h, _)| h == "/home/me/dev.ovpn"));
}

/// Regression (THE-3470): `-v host:dest:ro` is colon-delimited, so a config
/// path containing ':' must be refused at plan time rather than handed to the
/// runtime as a mis-split mount spec.
#[test]
fn bind_mount_sources_with_colons_are_refused_at_plan_time() {
    let mut c = VpnConfig {
        provider: VpnProviderKind::Openvpn,
        ..VpnConfig::default()
    };
    c.openvpn.config_path = "/home/u/vpn:dev.conf".into();
    let error = for_provider(&spec(c))
        .sidecar_plan("c-tgvpn")
        .expect_err("a ':' in the openvpn source must be refused");
    assert!(format!("{error:#}").contains("contains ':'"), "{error:#}");

    let mut c = VpnConfig {
        provider: VpnProviderKind::Wireguard,
        ..VpnConfig::default()
    };
    c.wireguard.config_path = "/etc/wire:guard/dev.conf".into();
    assert!(for_provider(&spec(c)).sidecar_plan("c-tgvpn").is_err());
    assert!(validate_bind_source("/etc/wireguard/dev.conf", "x").is_ok());
}

/// Regression (THE-3470): `a/` and `a/.` normalise to the single component
/// `a` but are used verbatim in record names and argv, so they are refused.
#[test]
fn container_names_must_be_a_single_literal_component() {
    for bad in ["a/", "a/.", "a//", "./a", "a\0b", "", ".", ".."] {
        assert!(validate_container_name(bad).is_err(), "{bad:?} accepted");
    }
    assert!(validate_container_name("c-tgvpn").is_ok());
}

#[test]
fn netbird_plan_passes_setup_key_and_mgmt_url() {
    let mut c = VpnConfig {
        provider: VpnProviderKind::Netbird,
        ..VpnConfig::default()
    };
    c.netbird = NetbirdConfig {
        setup_key: "nbkey-xyz".into(),
        management_url: "https://nb.example.com".into(),
        hostname: String::new(),
    };
    let plan = for_provider(&spec(c)).sidecar_plan("c-tgvpn").unwrap();
    assert_eq!(env_val(&plan.env, "NB_SETUP_KEY"), Some("nbkey-xyz"));
    assert_eq!(
        env_val(&plan.env, "NB_MANAGEMENT_URL"),
        Some("https://nb.example.com")
    );
}

/// Regression: NetBird userspace (proxy) mode must pin its netstack SOCKS5
/// listener to the SAME port the worktree's ALL_PROXY targets — otherwise
/// NetBird listens on its default 1080 and every proxied connection to 1055
/// is refused while readiness still reports success.
#[test]
fn netbird_userspace_listener_port_matches_proxy() {
    let mut c = VpnConfig {
        provider: VpnProviderKind::Netbird,
        ..VpnConfig::default()
    };
    c.netbird.setup_key = "nbkey-xyz".into();
    c.mode = VpnMode::Proxy;
    let plan = for_provider(&spec(c)).sidecar_plan("c-tgvpn").unwrap();

    // Netstack mode on, and the listener port explicitly set.
    assert_eq!(env_val(&plan.env, "NB_USE_NETSTACK_MODE"), Some("true"));
    let listener = env_val(&plan.env, "NB_SOCKS5_LISTENER_PORT")
        .expect("userspace netbird must pin its SOCKS5 listener port");

    // The injected proxy points at that exact port.
    let proxy = plan.proxy.expect("userspace exposes a proxy");
    assert_eq!(proxy.all_proxy, format!("socks5://127.0.0.1:{listener}"));
    assert_eq!(listener, "1055");
}

/// TUN (sidecar) netbird must NOT set a userspace listener or a proxy.
#[test]
fn netbird_tun_mode_has_no_proxy_listener() {
    let mut c = VpnConfig {
        provider: VpnProviderKind::Netbird,
        ..VpnConfig::default()
    };
    c.netbird.setup_key = "nbkey-xyz".into(); // default mode = sidecar => TUN
    let plan = for_provider(&spec(c)).sidecar_plan("c-tgvpn").unwrap();
    assert!(env_val(&plan.env, "NB_SOCKS5_LISTENER_PORT").is_none());
    assert!(plan.proxy.is_none());
}

#[test]
fn zerotier_plan_requires_network_and_joins_it() {
    let mut c = VpnConfig {
        provider: VpnProviderKind::Zerotier,
        ..VpnConfig::default()
    };
    // Missing network id -> error.
    assert!(
        for_provider(&spec(c.clone()))
            .sidecar_plan("c-tgvpn")
            .is_err()
    );
    c.zerotier = ZerotierConfig {
        network_id: "8056c2e21c000001".into(),
    };
    let plan = for_provider(&spec(c)).sidecar_plan("c-tgvpn").unwrap();
    assert_eq!(
        env_val(&plan.env, "ZEROTIER_JOIN_NETWORKS"),
        Some("8056c2e21c000001")
    );
}

#[test]
fn custom_plan_expands_templates_and_requires_up() {
    let mut c = VpnConfig {
        provider: VpnProviderKind::Custom,
        ..VpnConfig::default()
    };
    // Missing `up` -> error.
    c.custom = CustomVpnConfig {
        image: "docker.io/me/tunnel".into(),
        ..CustomVpnConfig::default()
    };
    assert!(
        for_provider(&spec(c.clone()))
            .sidecar_plan("c-tgvpn")
            .is_err()
    );

    c.custom.up = "mytunnel up --id {name}".into();
    c.custom.ready_check = "mytunnel status {worktree}".into();
    let s = spec(c);
    let plan = for_provider(&s).sidecar_plan("the-sidecar").unwrap();
    assert_eq!(plan.image, "docker.io/me/tunnel");
    let up = plan.command.last().unwrap();
    assert_eq!(up, "mytunnel up --id the-sidecar");
    // ready_check expands {worktree} to the hostname (the container name here).
    if let ReadyWhen::ExitZero = plan.ready.when {
        assert!(plan.ready.argv.last().unwrap().contains("thegn-repo-feat"));
    } else {
        panic!("custom ready uses exit-zero");
    }
}

/// Regression: the custom `down` command expands `{name}`/`{netns}`/
/// `{worktree}` like `up`/`ready_check`, and runs on teardown even when the
/// node is not ephemeral (the config documents it as the teardown command).
#[test]
fn custom_down_expands_templates_and_ignores_ephemeral() {
    let mut c = VpnConfig {
        provider: VpnProviderKind::Custom,
        ..VpnConfig::default()
    };
    c.custom = CustomVpnConfig {
        image: "docker.io/me/tunnel".into(),
        up: "mytunnel up".into(),
        down: "mytunnel down --id {name} --ns {netns} --host {worktree}".into(),
        ..CustomVpnConfig::default()
    };
    for ephemeral in [true, false] {
        c.ephemeral = ephemeral;
        let argv = deregister_argv(&spec(c.clone()), "the-sidecar").expect("custom down runs");
        assert_eq!(
            argv,
            vec![
                "sh".to_string(),
                "-c".to_string(),
                "mytunnel down --id the-sidecar --ns the-sidecar --host thegn-repo-feat"
                    .to_string(),
            ],
            "ephemeral = {ephemeral}"
        );
    }
    c.custom.down = "  ".into();
    assert!(deregister_argv(&spec(c), "the-sidecar").is_none());
}

/// Teardown invokes a custom hook once through the runtime recorded for the
/// owned sidecar, and never contacts a different runtime with the same name.
#[cfg(unix)]
#[test]
fn custom_down_targets_only_the_recorded_sidecar_runtime() {
    use thegn_core::testenv::IsolatedState;

    let _state = IsolatedState::new();
    let dir = tempfile::tempdir().unwrap();
    let owned_log = dir.path().join("owned.log");
    let other_log = dir.path().join("other.log");
    let id = "d".repeat(64);
    let owned_script = dir.path().join("owned.sh");
    let other_script = dir.path().join("other.sh");
    std::fs::write(
        &owned_script,
        format!(
            "if [ \"$1\" = inspect ]; then printf '%s\\n' '{id}'; fi\nif [ \"$1\" = exec ]; then printf 'hook\\n' >> '{}'; fi\n",
            owned_log.display()
        ),
    )
    .unwrap();
    std::fs::write(
        &other_script,
        format!(
            "if [ \"$1\" = inspect ]; then printf '%s\\n' '{id}'; fi\nif [ \"$1\" = exec ]; then printf 'hook\\n' >> '{}'; fi\n",
            other_log.display()
        ),
    )
    .unwrap();
    let owned = OciRuntime::new(vec!["sh".into(), owned_script.display().to_string()]);
    let other = OciRuntime::new(vec!["sh".into(), other_script.display().to_string()]);
    record_sidecar(&owned, "thegn-repo-feat-tgvpn").unwrap();
    let config = CustomVpnConfig {
        image: "docker.io/me/tunnel".into(),
        down: "echo down {name}".into(),
        ..CustomVpnConfig::default()
    };
    let mut vpn_config = VpnConfig {
        provider: VpnProviderKind::Custom,
        custom: config,
        ..VpnConfig::default()
    };
    vpn_config.ephemeral = false;
    let vpn_spec = spec(vpn_config);
    let provider = for_provider(&vpn_spec);

    provider.down(&other, "thegn-repo-feat-tgvpn").unwrap();
    provider.down(&owned, "thegn-repo-feat-tgvpn").unwrap();

    assert_eq!(std::fs::read_to_string(owned_log).unwrap(), "hook\n");
    assert!(
        !other_log.exists(),
        "same-named unrelated runtime was contacted"
    );
}

/// Ephemeral de-registration of a managed provider stays gated on `ephemeral`.
#[test]
fn managed_deregister_is_gated_on_ephemeral() {
    let mut c = ts_cfg();
    assert!(deregister_argv(&spec(c.clone()), "c-tgvpn").is_some());
    c.ephemeral = false;
    assert!(deregister_argv(&spec(c), "c-tgvpn").is_none());
}

/// Regression: a `~/…` `config_path` is expanded before it becomes a bind
/// mount source; podman/docker read an unexpanded `~/x` as a volume name.
#[test]
fn config_path_mount_sources_expand_tilde() {
    let state = thegn_core::testenv::IsolatedState::new();
    let mut wg = VpnConfig {
        provider: VpnProviderKind::Wireguard,
        ..VpnConfig::default()
    };
    wg.wireguard.config_path = " ~/vpn/dev.conf ".into();
    let mut ovpn = VpnConfig {
        provider: VpnProviderKind::Openvpn,
        ..VpnConfig::default()
    };
    ovpn.openvpn.config_path = "~/vpn/dev.ovpn".into();
    for (cfg, file) in [(wg, "dev.conf"), (ovpn, "dev.ovpn")] {
        let plan = for_provider(&spec(cfg)).sidecar_plan("c-tgvpn").unwrap();
        let (host, _) = &plan.mounts[0];
        assert_eq!(
            Path::new(host),
            state.root().join("vpn").join(file),
            "{host}"
        );
        assert!(!host.starts_with('~'), "{host}");
    }
}

#[test]
fn config_path_expansion_keeps_repeated_separator_under_home() {
    let state = thegn_core::testenv::IsolatedState::new();
    let cfg = VpnConfig {
        provider: VpnProviderKind::Wireguard,
        wireguard: WireguardConfig {
            config_path: "~//vpn/dev.conf".into(),
            ..WireguardConfig::default()
        },
        ..VpnConfig::default()
    };
    let plan = for_provider(&spec(cfg)).sidecar_plan("c-tgvpn").unwrap();
    assert_eq!(
        Path::new(&plan.mounts[0].0),
        state.root().join("vpn/dev.conf")
    );
}

#[cfg(unix)]
#[test]
fn config_path_expansion_rejects_non_utf8_home() {
    use std::os::unix::ffi::OsStringExt;

    let home = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/home-\xff".to_vec()));
    let error = host_config_path("~/vpn/dev.conf", &home).unwrap_err();
    assert!(error.to_string().contains("non-UTF-8"));
}

/// Regression: a bare relative `config_path` is refused when planning instead
/// of becoming `-v wg0.conf:dest`, which the runtime reads as a named volume.
/// Explicit relative paths beginning with `.` remain bind sources, and a
/// leading `/` is accepted regardless of the host's native path syntax.
#[test]
fn config_path_bind_mount_sources_require_an_explicit_path() {
    let home = Path::new("/home/build-host-1");
    for bare in ["wg0.conf", "vpn/dev.conf", "~other/dev.conf"] {
        let error = host_config_path(bare, home).unwrap_err();
        assert!(error.to_string().contains("must be absolute"), "{error}");
    }
    for explicit in ["./dev.ovpn", "../dev.ovpn", ".hidden"] {
        assert_eq!(host_config_path(explicit, home).unwrap(), explicit);
    }
    assert_eq!(
        host_config_path("/etc/wireguard/wg0.conf", home).unwrap(),
        "/etc/wireguard/wg0.conf"
    );
    let mut wg = VpnConfig {
        provider: VpnProviderKind::Wireguard,
        ..VpnConfig::default()
    };
    wg.wireguard.config_path = "wg0.conf".into();
    assert!(for_provider(&spec(wg)).sidecar_plan("c-tgvpn").is_err());
}

/// Regression: an empty or relative `XDG_STATE_HOME` is ignored, as XDG
/// requires, so records and staged secrets never land under the cwd.
#[test]
fn state_root_ignores_empty_and_relative_xdg_state_home() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let home_value = home.to_string_lossy().into_owned();
    let home_env = || Some(home_value.clone());
    let fallback = home.join(".local/state").join("thegn");
    for invalid in ["", "relative/state", "./state"] {
        assert_eq!(
            state_root_path_from(Some(invalid.into()), home_env()).unwrap(),
            fallback
        );
    }
    assert_eq!(state_root_path_from(None, home_env()).unwrap(), fallback);
    let absolute = tmp.path().join("state");
    let absolute_value = absolute.to_string_lossy().into_owned();
    assert_eq!(
        state_root_path_from(Some(absolute_value), home_env()).unwrap(),
        absolute.join("thegn")
    );
    assert!(state_root_path_from(Some("relative".into()), Some("relative-home".into())).is_err());
    assert!(state_root_path_from(None, None).is_err());
}

/// The previous resolver accepted a relative `XDG_STATE_HOME`; it must still
/// be identified as the legacy root while absolute and fallback roots are not.
#[test]
fn legacy_relative_xdg_state_home_maps_to_the_previous_root() {
    let abs_home = Some("/home/build-host-1");
    let home_root = PathBuf::from("/home/build-host-1/.local/state/thegn");
    assert_eq!(
        legacy_state_root_path_from(Some("./state"), abs_home, &home_root),
        Some(PathBuf::from("./state").join("thegn"))
    );
    assert_eq!(
        legacy_state_root_path_from(Some(""), abs_home, &home_root),
        None
    );
    assert_eq!(
        legacy_state_root_path_from(None, abs_home, &home_root),
        None
    );
    let absolute_root = PathBuf::from("/var/state/thegn");
    assert_eq!(
        legacy_state_root_path_from(Some("/var/state"), abs_home, &absolute_root),
        None
    );
}

/// Regression: VPN state under a legacy relative root keeps its pending
/// teardown and staged secrets after the state-root correction moves it.
#[test]
fn legacy_relative_state_root_migration_preserves_pending_and_staged_secrets() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let new_root = state_root_path().unwrap();
    let legacy = tempfile::tempdir().unwrap();
    let legacy_root = legacy.path().join("state/thegn");
    let legacy_records = legacy_root.join("vpn-runtime");
    thegn_core::fsperm::ensure_private_dir(&legacy_records).unwrap();
    let dir = thegn_core::fsperm::open_private_dir(&legacy_records).unwrap();
    let record = format!(
        r#"{{"version":1,"container":"c-tgvpn","prefix":["podman"],"id":"{}","worktree":"/w","generation":1,"placement":"local","pending_teardown":[443]}}"#,
        "a".repeat(64)
    );
    dir.write_owner_only_atomic(&sidecar_record_name("c-tgvpn"), record.as_bytes())
        .unwrap();
    drop(dir);
    let legacy_secrets = legacy_root.join("vpn/c-tgvpn");
    thegn_core::fsperm::ensure_private_dir(&legacy_secrets).unwrap();
    std::fs::write(legacy_secrets.join("f0"), b"secret").unwrap();

    assert_eq!(migrate_legacy_vpn_state(&legacy_root, &new_root), new_root);
    assert_eq!(pending_teardowns("c-tgvpn").unwrap(), vec![443]);
    assert!(!legacy_root.join("vpn-runtime").exists());
    assert!(!legacy_root.join("vpn").exists());
    assert!(new_root.join("vpn/c-tgvpn/f0").exists());

    cleanup_staged("c-tgvpn");
    assert!(!new_root.join("vpn/c-tgvpn").exists());
}

#[test]
fn in_container_mode_moves_caps_to_worktree() {
    let mut c = ts_cfg();
    c.mode = VpnMode::InContainer;
    let req = for_provider(&spec(c)).requirements();
    assert!(req.worktree_needs_net_admin && req.worktree_needs_tun);
    assert!(!req.sidecar_needs_net_admin && !req.sidecar_needs_tun);
}

#[test]
fn proxy_env_exports_cover_upper_and_lower_case() {
    let p = Proxy {
        all_proxy: "socks5://127.0.0.1:1055".into(),
        no_proxy: vec!["localhost".into(), "127.0.0.1".into()],
    };
    let exports = p.env_exports();
    for key in ["ALL_PROXY", "all_proxy", "HTTPS_PROXY", "NO_PROXY"] {
        assert!(exports.iter().any(|(k, _)| k == key), "missing {key}");
    }
    assert_eq!(env_val(&exports, "NO_PROXY"), Some("localhost,127.0.0.1"));
}

#[test]
fn oci_runtime_argv_prefixes_subcommand() {
    let rt = OciRuntime::new(vec!["sudo".into(), "-n".into(), "podman".into()]);
    assert_eq!(
        rt.argv(&["run", "-d"]),
        vec!["sudo", "-n", "podman", "run", "-d"]
    );
}

/// The secret file must be 0600 the instant it exists — created with the mode,
/// not chmodded after a world-readable window.
#[cfg(unix)]
#[test]
fn private_dir_secret_write_creates_owner_only_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let private =
        thegn_core::fsperm::ensure_private_dir_beneath(dir.path(), std::path::Path::new("staging"))
            .unwrap();
    let path = private
        .write_owner_only_atomic("wg.conf", b"[Interface]\nPrivateKey=xxx\n")
        .unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "secret file must be created 0600");
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"[Interface]\nPrivateKey=xxx\n"
    );
    // Overwriting an existing (possibly wrong-mode) file re-establishes 0600.
    private.write_owner_only_atomic("wg.conf", b"new").unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(std::fs::read(&path).unwrap(), b"new");
}

fn staging_plan(
    container: &str,
    files: Vec<SidecarFile>,
    env: Vec<(String, String)>,
) -> SidecarPlan {
    SidecarPlan {
        container: container.into(),
        image: "img".into(),
        run_flags: vec![],
        env,
        mounts: vec![],
        files,
        command: vec![],
        ready: ReadyProbe {
            argv: vec!["true".into()],
            when: ReadyWhen::ExitZero,
        },
        proxy: None,
    }
}

fn state_home_env(home: &std::path::Path) -> thegn_core::testenv::EnvGuard {
    thegn_core::testenv::EnvGuard::set(&[("XDG_STATE_HOME", &home.to_string_lossy())])
}

#[cfg(unix)]
#[test]
fn stage_files_rejects_symlinked_sidecar_directory() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let home = tempfile::tempdir().unwrap();
    let victim = tempfile::tempdir().unwrap();
    let _env = state_home_env(home.path());
    let vpn = home.path().join("thegn/vpn");
    std::fs::create_dir_all(&vpn).unwrap();
    std::fs::set_permissions(&vpn, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(victim.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let container = "vpn-stage-symlink-files";
    symlink(victim.path(), vpn.join(container)).unwrap();
    let plan = staging_plan(
        container,
        vec![SidecarFile {
            contents: "canary-secret".into(),
            dest: "/secret".into(),
        }],
        vec![],
    );

    assert!(stage_files(&plan).is_err());
    assert_eq!(std::fs::read_dir(victim.path()).unwrap().count(), 0);
    assert_eq!(
        std::fs::metadata(victim.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
}

#[cfg(unix)]
#[test]
fn stage_env_file_rejects_symlinked_sidecar_directory() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let home = tempfile::tempdir().unwrap();
    let victim = tempfile::tempdir().unwrap();
    let _env = state_home_env(home.path());
    let vpn = home.path().join("thegn/vpn");
    std::fs::create_dir_all(&vpn).unwrap();
    std::fs::set_permissions(&vpn, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(victim.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let container = "vpn-stage-symlink-env";
    symlink(victim.path(), vpn.join(container)).unwrap();
    let plan = staging_plan(
        container,
        vec![],
        vec![("API_TOKEN".into(), "canary-secret".into())],
    );

    assert!(stage_env_file(&plan).is_err());
    assert_eq!(std::fs::read_dir(victim.path()).unwrap().count(), 0);
    assert_eq!(
        std::fs::metadata(victim.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
}

#[test]
fn stage_all_cleans_files_when_environment_validation_fails() {
    let home = tempfile::tempdir().unwrap();
    let _env = state_home_env(home.path());
    let container = "vpn-stage-invalid-env";
    let plan = staging_plan(
        container,
        vec![SidecarFile {
            contents: "canary-secret".into(),
            dest: "/secret".into(),
        }],
        vec![("1BAD".into(), "value".into())],
    );

    assert!(stage_all(&plan).is_err());
    assert!(!staged_dir(container).unwrap().exists());
}

#[test]
fn staging_refuses_container_names_with_path_components() {
    let home = tempfile::tempdir().unwrap();
    let _env = state_home_env(home.path());
    let plan = staging_plan(
        "nested/container",
        vec![SidecarFile {
            contents: "canary-secret".into(),
            dest: "/secret".into(),
        }],
        vec![],
    );

    assert!(stage_files(&plan).is_err());
}

#[test]
fn staging_fails_when_state_home_and_home_are_unset() {
    let _env = thegn_core::testenv::EnvGuard::unset(&["XDG_STATE_HOME", "HOME"]);
    let plan = staging_plan(
        "vpn-stage-no-home",
        vec![SidecarFile {
            contents: "canary-secret".into(),
            dest: "/secret".into(),
        }],
        vec![],
    );

    let error = stage_files(&plan).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("XDG_STATE_HOME and HOME are unset")
    );
}

#[cfg(unix)]
#[test]
fn staging_repairs_permissive_legacy_vpn_directory() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let _env = state_home_env(home.path());
    let vpn = home.path().join("thegn/vpn");
    std::fs::create_dir_all(&vpn).unwrap();
    std::fs::set_permissions(&vpn, std::fs::Permissions::from_mode(0o775)).unwrap();
    let plan = staging_plan(
        "vpn-stage-legacy-mode",
        vec![SidecarFile {
            contents: "canary-secret".into(),
            dest: "/secret".into(),
        }],
        vec![],
    );

    assert!(stage_files(&plan).is_ok());
    assert_eq!(
        std::fs::metadata(vpn).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

/// `stage_files` writes each secret 0600 in a 0700 dir, and `cleanup_staged`
/// removes the whole directory so secrets don't outlive the tunnel.
#[cfg(unix)]
#[test]
fn stage_files_are_0600_in_0700_dir_and_cleaned_up() {
    use std::os::unix::fs::PermissionsExt;
    // Isolate XDG_STATE_HOME so state_root() lands in a scratch tree. This test
    // owns the env var for its duration (marked serial by the unique container).
    let home = tempfile::tempdir().unwrap();
    // The shared env lock, so no other env-mutating test in this binary can
    // observe or clobber it — and so the variable is restored even if an
    // assertion below panics, which the trailing remove_var could not do.
    let _env =
        thegn_core::testenv::EnvGuard::set(&[("XDG_STATE_HOME", &home.path().to_string_lossy())]);
    let container = format!("thegn-stagetest-{}", std::process::id());
    let plan = SidecarPlan {
        container: container.clone(),
        image: "img".into(),
        run_flags: vec![],
        env: vec![],
        mounts: vec![],
        files: vec![SidecarFile {
            contents: "secret-body".into(),
            dest: "/etc/wireguard/wg0.conf".into(),
        }],
        command: vec![],
        ready: ReadyProbe {
            argv: vec!["true".into()],
            when: ReadyWhen::ExitZero,
        },
        proxy: None,
    };
    let staged = stage_files(&plan).unwrap();
    assert_eq!(staged.len(), 1);
    let (host, dest) = &staged[0];
    assert_eq!(dest, "/etc/wireguard/wg0.conf");
    let host_path = std::path::Path::new(host);
    assert_eq!(std::fs::read(host_path).unwrap(), b"secret-body");
    let fmode = std::fs::metadata(host_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(fmode, 0o600);
    let dmode = std::fs::metadata(host_path.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dmode, 0o700, "staged dir must be 0700");

    // Cleanup removes the whole per-sidecar dir.
    cleanup_staged(&container);
    assert!(!host_path.exists());
    assert!(!host_path.parent().unwrap().exists());
}

/// A wedged `exec` must be killed at the per-attempt bound, not block forever —
/// so `poll_ready`'s readiness deadline is actually honored.
#[cfg(unix)]
#[test]
fn run_output_timed_kills_hung_child() {
    if !bounded_runner_available() {
        return;
    }
    // `sleep 30` stands in for a wedged `podman exec`.
    let argv = vec!["sleep".to_string(), "30".to_string()];
    let start = std::time::Instant::now();
    let res = run_output_timed(&argv, Duration::from_millis(200));
    let elapsed = start.elapsed();
    assert!(res.is_err(), "a hung child must surface as a timeout error");
    assert!(
        elapsed < Duration::from_secs(5),
        "must return near the timeout, not wait for the child ({elapsed:?})"
    );
}

/// A successful exec that runs past the readiness budget cannot make the VPN
/// ready after the caller's deadline.
#[cfg(unix)]
#[test]
fn readiness_deadline_bounds_a_successful_exec_attempt() {
    if !bounded_runner_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("slow-runtime.sh");
    std::fs::write(&script, "sleep 2\nexit 0\n").unwrap();
    let runtime = OciRuntime::new(vec!["sh".into(), script.display().to_string()]);
    let probe = ReadyProbe {
        argv: vec!["probe".into()],
        when: ReadyWhen::ExitZero,
    };
    let start = std::time::Instant::now();

    assert!(poll_ready(&runtime, "c-tgvpn", &probe, Duration::from_millis(100)).is_err());
    assert!(start.elapsed() < Duration::from_secs(1));
}

/// A readiness timeout names the last runner error, such as a missing runtime.
#[test]
fn readiness_timeout_reports_the_last_exec_failure() {
    if !bounded_runner_available() {
        return;
    }
    let runtime = OciRuntime::new(vec!["thegn-vpn-test-no-such-runtime".into()]);
    let probe = ReadyProbe {
        argv: vec!["probe".into()],
        when: ReadyWhen::ExitZero,
    };

    let error = poll_ready(&runtime, "c-tgvpn", &probe, Duration::from_millis(100))
        .expect_err("a runtime that cannot spawn never becomes ready");
    let text = format!("{error:#}");
    assert!(
        error
            .to_string()
            .starts_with("vpn: tunnel 'c-tgvpn' did not become ready"),
        "{text}"
    );
    assert!(
        text.contains("spawn thegn-vpn-test-no-such-runtime"),
        "{text}"
    );
}

/// A fast command still returns its output normally under the timeout.
#[cfg(unix)]
#[test]
fn run_output_timed_returns_fast_command_output() {
    if !bounded_runner_available() {
        return;
    }
    let argv = vec![
        "sh".to_string(),
        "-c".to_string(),
        "printf hello".to_string(),
    ];
    let (ok, out) = run_output_timed(&argv, Duration::from_secs(5)).unwrap();
    assert!(ok);
    assert_eq!(out, "hello");
}

/// Truncation on stderr must not reject complete stdout from `exec_in`.
#[cfg(unix)]
#[test]
fn run_output_timed_allows_stderr_over_capture_limit() {
    if !bounded_runner_available() {
        return;
    }
    let argv = vec![
        "sh".to_string(),
        "-c".to_string(),
        "head -c 100000 /dev/zero >&2; printf complete".to_string(),
    ];
    let (ok, out) = run_output_timed(&argv, Duration::from_secs(5)).unwrap();
    assert!(ok);
    assert_eq!(out, "complete");
}

#[cfg(unix)]
#[test]
fn bounded_runner_closes_pipe_held_by_descendant() {
    if !bounded_runner_available() {
        return;
    }
    let argv = vec![
        "sh".to_string(),
        "-c".to_string(),
        "sleep 30 & printf hi".to_string(),
    ];
    let start = std::time::Instant::now();
    let output = run_bounded(&argv, Duration::from_secs(2), 64, 64).unwrap();
    assert!(start.elapsed() < Duration::from_secs(3));
    assert_eq!(output.stdout, "hi");
}

#[cfg(unix)]
#[test]
fn bounded_runner_drains_flood_and_caps_capture() {
    if !bounded_runner_available() {
        return;
    }
    let argv = vec![
        "sh".to_string(),
        "-c".to_string(),
        "head -c 2000000 /dev/zero; printf done".to_string(),
    ];
    let output = run_bounded(&argv, Duration::from_secs(10), 1024, 64).unwrap();
    assert!(output.success);
    assert!(output.truncated);
    assert!(output.stdout.len() <= 1024);
}

#[cfg(unix)]
#[test]
fn bounded_runner_timeout_kills_descendant() {
    if !bounded_runner_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(
        dir.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let pid_file = dir.path().join("child.pid");
    let argv = vec![
        "sh".to_string(),
        "-c".to_string(),
        "sleep 30 & echo $! > \"$1\"; wait".to_string(),
        "_".to_string(),
        pid_file.to_string_lossy().into_owned(),
    ];
    let start = std::time::Instant::now();
    assert!(run_bounded(&argv, Duration::from_millis(300), 64, 64).is_err());
    assert!(start.elapsed() < Duration::from_secs(2));
    let pid: i32 = std::fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    loop {
        let alive = process_alive(pid);
        if !alive || std::time::Instant::now() >= deadline {
            assert!(
                !alive,
                "timed-out subprocess descendant {pid} is still alive"
            );
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Whether `pid` is a live (not yet exited) process. A SIGKILLed descendant
/// is reparented to PID 1; when PID 1 is not a reaping init (as in some
/// containers) it lingers as a zombie that `kill(pid, 0)` still reports, so
/// a zombie counts as dead where `/proc` exposes the process state.
#[cfg(unix)]
fn process_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks whether the recorded process still exists.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat_is_zombie(&stat),
        Err(_) => true,
    }
}

/// Parse the state field of a `/proc/<pid>/stat` line: the first field after
/// the parenthesised command name (which may itself contain ')' or spaces).
fn stat_is_zombie(stat: &str) -> bool {
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_some_and(|state| state == "Z")
}

#[test]
fn stat_is_zombie_handles_command_names_with_parentheses() {
    assert!(stat_is_zombie("4242 (sleep) Z 1 4242 4242 0 -1"));
    assert!(stat_is_zombie("4242 (odd) name) Z 1 4242"));
    assert!(!stat_is_zombie("4242 (sleep) S 1 4242 4242 0 -1"));
    assert!(!stat_is_zombie("garbage"));
}

#[cfg(target_os = "linux")]
#[test]
fn process_alive_reports_current_process_alive() {
    assert!(process_alive(std::process::id() as i32));
}

#[cfg(target_os = "linux")]
#[test]
fn process_alive_treats_an_unreaped_zombie_as_dead() {
    // SAFETY: the child immediately exits without touching shared Rust state;
    // this process owns its PID and reaps it below.
    let child = unsafe { libc::fork() };
    assert!(child >= 0, "fork failed");
    if child == 0 {
        unsafe { libc::_exit(0) };
    }

    let pid = child as i32;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut became_zombie = false;
    while std::time::Instant::now() < deadline {
        if std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| stat_is_zombie(&stat))
        {
            became_zombie = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let considered_alive = process_alive(pid);
    // SAFETY: `child` is this test's unreaped child and has already exited.
    let mut status = 0;
    let waited = unsafe { libc::waitpid(child, &mut status, 0) };
    assert_eq!(waited, child, "reap the fixture child");
    assert!(became_zombie, "child did not enter the zombie state");
    assert!(!considered_alive, "zombie child must count as dead");
}

// The tests below carry no `#[cfg]` (vpn/tests.rs is cfg-ratcheted): each
// returns early where bounded process-group termination is unavailable, which
// is also where `run_bounded` refuses to run at all.
fn bounded_runner_available() -> bool {
    crate::plugin::proc::bounded_group_termination_supported()
}

fn sh(script: &str) -> Vec<String> {
    vec!["sh".to_string(), "-c".to_string(), script.to_string()]
}

#[test]
fn bounded_runner_returns_promptly_when_leader_backgrounds_a_child() {
    if !bounded_runner_available() {
        return;
    }
    // The `podman run -d` shape: the leader prints an id and exits while a
    // background member still holds the inherited stdout pipe.
    let start = std::time::Instant::now();
    let output = run_bounded(&sh("sleep 30 & echo id"), Duration::from_secs(10), 128, 64)
        .expect("leader exit with a live background member is a success");
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "must not wait for the background member ({:?})",
        start.elapsed()
    );
    assert!(output.success);
    assert_eq!(output.stdout, "id\n");
    assert!(!output.truncated);
}

#[test]
fn run_output_timed_rejects_stdout_over_capture_limit() {
    if !bounded_runner_available() {
        return;
    }
    // Input above EXEC_STDOUT_CAPTURE_CAP, so the producer must be drained.
    let over = EXEC_STDOUT_CAPTURE_CAP * 3;
    let argv = sh(&format!("head -c {over} /dev/zero"));
    let output = run_bounded(
        &argv,
        Duration::from_secs(10),
        EXEC_STDOUT_CAPTURE_CAP,
        STDERR_CAPTURE_CAP,
    )
    .expect("a flood is drained, not an error");
    assert!(output.success);
    assert!(output.stdout_truncated);
    assert!(output.truncated);
    assert!(!output.stderr_truncated);
    assert_eq!(output.stdout.len(), EXEC_STDOUT_CAPTURE_CAP);
    let error = run_output_timed(&argv, Duration::from_secs(10))
        .expect_err("truncated stdout must be refused");
    assert!(
        format!("{error:#}").contains("exceeded capture limit"),
        "{error:#}"
    );
}

#[test]
fn bounded_runner_reports_missing_program_as_spawn_error() {
    if !bounded_runner_available() {
        return;
    }
    let argv = vec!["thegn-vpn-test-no-such-program".to_string()];
    let error = run_bounded(&argv, Duration::from_secs(5), 64, 64)
        .err()
        .expect("a missing program cannot run");
    let text = format!("{error:#}");
    assert!(
        text.contains("vpn: spawn thegn-vpn-test-no-such-program"),
        "{text}"
    );
}

#[test]
fn bounded_runner_timeout_error_names_the_timeout() {
    if !bounded_runner_available() {
        return;
    }
    let error = run_bounded(&sh("sleep 30"), Duration::from_millis(200), 64, 64)
        .err()
        .expect("a hung child times out");
    let text = format!("{error:#}");
    assert!(text.contains("timed out after"), "{text}");
}

/// A real reaped exit status for the hand-built `Run` values below.
fn exit_status(code: i32) -> thegn_proc::ExitStatus {
    let mut command = Command::new("sh");
    command.args(["-c", &format!("exit {code}")]);
    thegn_proc::run(
        &mut command,
        &Limits::silent(Duration::from_secs(5)),
        &AtomicBool::new(false),
    )
    .exit_status()
    .expect("sh exits and is reaped")
}

fn captured(bytes: &[u8], truncated: bool) -> thegn_proc::Capture {
    thegn_proc::Capture {
        bytes: bytes.to_vec(),
        total: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        truncated,
        read_error: false,
        eof: true,
    }
}

fn hand_run(end: End, leader: Leader) -> Run {
    Run {
        end,
        group: GroupState::Terminated,
        leader,
        leader_exited_first: true,
        idle_expired: false,
        stdout: captured(b"", false),
        stderr: captured(b"", false),
        containment: thegn_proc::Containment::ProcessGroup,
    }
}

fn piped_limits() -> Limits {
    bounded_limits(Duration::from_secs(7), 64, 64)
}

fn map_err_text(run: Run, limits: &Limits) -> String {
    match map_run(run, "oci-cli", limits) {
        Ok(_) => panic!("expected an error"),
        Err(error) => format!("{error:#}"),
    }
}

#[test]
fn map_run_maps_failure_ends_to_existing_error_texts() {
    let limits = piped_limits();
    let spawn = hand_run(
        End::Spawn(std::io::Error::new(std::io::ErrorKind::NotFound, "gone")),
        Leader::NotSpawned,
    );
    let text = map_err_text(spawn, &limits);
    assert!(text.contains("vpn: spawn oci-cli"), "{text}");
    assert!(text.contains("gone"), "{text}");

    let timed_out = hand_run(End::TimedOut, Leader::Detached);
    assert_eq!(
        map_err_text(timed_out, &limits),
        "vpn: subprocess timed out after 7s"
    );

    let supervise = hand_run(
        End::Supervise(std::io::Error::other("waitid failed")),
        Leader::Detached,
    );
    let text = map_err_text(supervise, &limits);
    assert!(text.contains("vpn: wait for subprocess"), "{text}");
    assert!(text.contains("waitid failed"), "{text}");

    for end in [End::Cancelled, End::OutputLimit(thegn_proc::Which::Stdout)] {
        assert_eq!(
            map_err_text(hand_run(end, Leader::Detached), &limits),
            "vpn: wait for subprocess"
        );
    }
}

#[test]
fn map_run_refuses_an_unreaped_leader() {
    let limits = piped_limits();
    for leader in [Leader::Detached, Leader::NotSpawned] {
        assert_eq!(
            map_err_text(hand_run(End::LeaderExited, leader), &limits),
            "vpn: reap subprocess"
        );
    }
    let text = map_err_text(
        hand_run(
            End::LeaderExited,
            Leader::ReapFailed(std::io::Error::other("ECHILD")),
        ),
        &limits,
    );
    assert!(text.contains("vpn: reap subprocess"), "{text}");
    assert!(text.contains("ECHILD"), "{text}");
}

#[test]
fn map_run_refuses_a_piped_stream_that_never_reached_eof() {
    if !bounded_runner_available() {
        return;
    }
    let limits = piped_limits();
    for stream in [thegn_proc::Which::Stdout, thegn_proc::Which::Stderr] {
        let mut run = hand_run(End::LeaderExited, Leader::Reaped(exit_status(0)));
        match stream {
            thegn_proc::Which::Stdout => run.stdout.eof = false,
            thegn_proc::Which::Stderr => run.stderr.eof = false,
        }
        assert_eq!(
            map_err_text(run, &limits),
            "vpn: subprocess output drain timed out"
        );
    }
    // A `/dev/null` stream never reaches EOF and must not trip the refusal.
    let null_limits = bounded_limits(Duration::from_secs(7), 0, 0);
    let mut run = hand_run(End::LeaderExited, Leader::Reaped(exit_status(0)));
    run.stdout = thegn_proc::Capture::default();
    run.stderr = thegn_proc::Capture::default();
    let output = map_run(run, "oci-cli", &null_limits).expect("null streams are fine");
    assert!(output.success);
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
}

#[test]
fn map_run_maps_a_reaped_leader_to_bounded_output() {
    if !bounded_runner_available() {
        return;
    }
    let limits = piped_limits();
    let mut run = hand_run(End::LeaderExited, Leader::Reaped(exit_status(3)));
    run.stdout = captured(b"out\xff", false);
    run.stderr = captured(b"err", true);
    let output = map_run(run, "oci-cli", &limits).expect("a reaped exit maps to output");
    assert!(!output.success);
    assert_eq!(output.stdout, "out\u{fffd}");
    assert_eq!(output.stderr, "err");
    assert!(!output.stdout_truncated);
    assert!(output.stderr_truncated);
    assert!(output.truncated);

    let mut run = hand_run(End::LeaderExited, Leader::Reaped(exit_status(0)));
    run.stdout = captured(b"id\n", true);
    let output = map_run(run, "oci-cli", &limits).expect("success maps to output");
    assert!(output.success);
    assert_eq!(output.stdout, "id\n");
    assert!(output.stdout_truncated && !output.stderr_truncated && output.truncated);
}

#[test]
fn filter_only_dns_suppresses_magicdns() {
    let mut c = ts_cfg();
    c.dns = thegn_core::config::VpnDnsMode::FilterOnly;
    let s = spec(c);
    assert!(for_provider(&s).dns().nameserver.is_none());
    // ...and TS_ACCEPT_DNS is off so the overlay doesn't override the filter.
    let plan = for_provider(&s).sidecar_plan("c-tgvpn").unwrap();
    assert_eq!(env_val(&plan.env, "TS_ACCEPT_DNS"), Some("false"));
}

// ── pending share teardown (THE-330) ─────────────────────────────────────────

fn pending_fixture_worktree() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn pending_teardown_rows_is_empty_without_a_record_dir() {
    let _state = thegn_core::testenv::IsolatedState::new();

    assert_eq!(pending_teardown_rows().unwrap(), (Vec::new(), Vec::new()));
}

#[test]
fn pending_teardown_rows_lists_only_records_with_ports() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let worktree = pending_fixture_worktree();
    write_sidecar_record_for_test("c-pending", worktree.path(), &"a".repeat(64), 1, vec![443])
        .unwrap();
    write_sidecar_record_for_test("c-clear", worktree.path(), &"b".repeat(64), 1, Vec::new())
        .unwrap();

    let (rows, errors) = pending_teardown_rows().unwrap();
    assert!(errors.is_empty());
    assert_eq!(
        rows,
        vec![PendingTeardownRow {
            container: "c-pending".into(),
            worktree: Some(
                std::fs::canonicalize(worktree.path())
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            ),
            ports: vec![443],
        }]
    );
}

#[test]
fn pending_teardown_rows_reports_an_unreadable_record() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let dir = sidecar_record_dir().unwrap();
    dir.write_owner_only_atomic(&sidecar_record_name("bad"), b"{")
        .unwrap();

    let (rows, errors) = pending_teardown_rows().unwrap();
    assert!(rows.is_empty());
    assert_eq!(errors.len(), 1);
    assert!(errors[0].starts_with("bad: "), "{}", errors[0]);
}

#[test]
fn sidecar_record_without_pending_teardown_parses_empty() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let dir = sidecar_record_dir().unwrap();
    dir.write_owner_only_atomic(
        &sidecar_record_name("c-tgvpn"),
        br#"{"version":1,"container":"c-tgvpn","prefix":["podman"],"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","worktree":"/w","generation":3,"placement":"local"}"#,
    )
    .unwrap();

    assert_eq!(pending_teardowns("c-tgvpn").unwrap(), Vec::<u16>::new());
    let parsed = read_sidecar_record("c-tgvpn").unwrap();
    let encoded = String::from_utf8(serde_json::to_vec(&parsed).unwrap()).unwrap();
    assert!(!encoded.contains("pending_teardown"), "{encoded}");
}

#[test]
fn pending_teardown_mark_then_clear_round_trips_and_keeps_generation() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let worktree = pending_fixture_worktree();
    write_sidecar_record_for_test("c-tgvpn", worktree.path(), &"a".repeat(64), 7, Vec::new())
        .unwrap();

    mark_teardown_pending("c-tgvpn", worktree.path(), 8443).unwrap();
    mark_teardown_pending("c-tgvpn", worktree.path(), 443).unwrap();
    assert_eq!(pending_teardowns("c-tgvpn").unwrap(), vec![443, 8443]);
    assert_eq!(read_sidecar_record("c-tgvpn").unwrap().generation, Some(7));

    clear_teardown_pending("c-tgvpn", worktree.path(), 8443).unwrap();
    assert_eq!(pending_teardowns("c-tgvpn").unwrap(), vec![443]);
    clear_teardown_pending("c-tgvpn", worktree.path(), 9999).unwrap();
    assert_eq!(pending_teardowns("c-tgvpn").unwrap(), vec![443]);
    clear_teardown_pending("c-tgvpn", worktree.path(), 443).unwrap();
    assert_eq!(pending_teardowns("c-tgvpn").unwrap(), Vec::<u16>::new());
    assert_eq!(read_sidecar_record("c-tgvpn").unwrap().generation, Some(7));
    assert!(recorded_sidecar_for_worktree("c-tgvpn", worktree.path(), Some(7)).is_ok());
}

#[test]
fn pending_teardown_duplicate_mark_is_idempotent() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let worktree = pending_fixture_worktree();
    write_sidecar_record_for_test("c-tgvpn", worktree.path(), &"a".repeat(64), 1, Vec::new())
        .unwrap();

    mark_teardown_pending("c-tgvpn", worktree.path(), 3000).unwrap();
    mark_teardown_pending("c-tgvpn", worktree.path(), 3000).unwrap();
    assert_eq!(pending_teardowns("c-tgvpn").unwrap(), vec![3000]);
}

#[test]
fn pending_teardown_mark_past_the_cap_errors() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let worktree = pending_fixture_worktree();
    let full: Vec<u16> = (1..=MAX_PENDING_TEARDOWN as u16).collect();
    write_sidecar_record_for_test("c-tgvpn", worktree.path(), &"a".repeat(64), 1, full.clone())
        .unwrap();

    // An already-pending port is still accepted at the cap (no growth).
    mark_teardown_pending("c-tgvpn", worktree.path(), 1).unwrap();
    let error = mark_teardown_pending("c-tgvpn", worktree.path(), 65535)
        .expect_err("a 17th pending port must be refused");
    assert!(
        error.to_string().contains("16 pending share teardowns"),
        "{error:#}"
    );
    assert_eq!(pending_teardowns("c-tgvpn").unwrap(), full);
}

#[test]
fn pending_teardown_malformed_lists_are_refused() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let dir = sidecar_record_dir().unwrap();
    let over_cap: Vec<String> = (1..=17).map(|port: u16| port.to_string()).collect();
    let over_cap = format!("[{}]", over_cap.join(","));
    for list in ["[443,80]", "[80,80]", over_cap.as_str()] {
        let json = format!(
            r#"{{"version":1,"container":"c-tgvpn","prefix":["podman"],"id":"{}","worktree":"/w","generation":1,"placement":"local","pending_teardown":{list}}}"#,
            "a".repeat(64)
        );
        dir.write_owner_only_atomic(&sidecar_record_name("c-tgvpn"), json.as_bytes())
            .unwrap();
        let error = recorded_sidecar("c-tgvpn").expect_err(list);
        assert!(error.to_string().contains("malformed"), "{list}: {error:#}");
        assert!(pending_teardowns("c-tgvpn").is_err(), "{list}");
    }
}

#[test]
fn pending_teardown_refuses_a_record_bound_to_another_worktree() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let owner = pending_fixture_worktree();
    let other = pending_fixture_worktree();
    write_sidecar_record_for_test("c-tgvpn", owner.path(), &"a".repeat(64), 1, vec![443]).unwrap();

    let mark = mark_teardown_pending("c-tgvpn", other.path(), 3000).expect_err("mark");
    assert!(mark.downcast_ref::<SidecarWorktreeMismatch>().is_some());
    let clear = clear_teardown_pending("c-tgvpn", other.path(), 443).expect_err("clear");
    assert!(clear.downcast_ref::<SidecarWorktreeMismatch>().is_some());
    assert_eq!(pending_teardowns("c-tgvpn").unwrap(), vec![443]);
}

#[test]
fn pending_teardown_carries_forward_only_for_the_same_container_id() {
    let previous = SidecarRecord {
        version: 1,
        container: "c-tgvpn".into(),
        prefix: vec![String::from("podman")],
        id: "a".repeat(64),
        worktree: Some("/w".into()),
        generation: Some(4),
        placement: Some("local".into()),
        pending_teardown: vec![443, 8443],
    };
    assert_eq!(
        carried_pending_teardown(Some(&previous), &"a".repeat(64)),
        vec![443, 8443]
    );
    assert_eq!(
        carried_pending_teardown(Some(&previous), &"b".repeat(64)),
        Vec::<u16>::new()
    );
    assert_eq!(
        carried_pending_teardown(None, &"a".repeat(64)),
        Vec::<u16>::new()
    );
}

#[test]
fn pending_teardown_cap_fits_the_record_size_limit() {
    let record = SidecarRecord {
        version: 1,
        container: "c".repeat(200),
        prefix: vec![String::from("podman")],
        id: "a".repeat(64),
        worktree: Some("/w".repeat(512)),
        generation: Some(u64::MAX),
        placement: Some("local".into()),
        pending_teardown: (65535 - MAX_PENDING_TEARDOWN as u16 + 1..=65535).collect(),
    };
    assert!(serde_json::to_vec(&record).unwrap().len() < SIDECAR_RECORD_MAX_BYTES);
}

#[test]
fn pending_teardown_updates_under_the_record_lock_keep_both_ports() {
    let _state = thegn_core::testenv::IsolatedState::new();
    let worktree = pending_fixture_worktree();

    // Two concurrent marks: without the record lock, one read-modify-write
    // overwrites the other and a port is lost.
    for _ in 0..25 {
        write_sidecar_record_for_test("c-tgvpn", worktree.path(), &"a".repeat(64), 4, Vec::new())
            .unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let marks: Vec<_> = [443_u16, 8443]
                .into_iter()
                .map(|port| {
                    let barrier = &barrier;
                    let worktree = worktree.path();
                    scope.spawn(move || {
                        barrier.wait();
                        mark_teardown_pending("c-tgvpn", worktree, port)
                    })
                })
                .collect();
            for mark in marks {
                mark.join().unwrap().unwrap();
            }
        });
        assert_eq!(pending_teardowns("c-tgvpn").unwrap(), vec![443, 8443]);
    }
    clear_teardown_pending("c-tgvpn", worktree.path(), 9999).unwrap();
    assert_eq!(pending_teardowns("c-tgvpn").unwrap(), vec![443, 8443]);
    assert_eq!(read_sidecar_record("c-tgvpn").unwrap().generation, Some(4));

    let dir = sidecar_record_dir().unwrap();
    assert!(dir.path().join("c-tgvpn.lock").is_file());
    assert!(dir.path().join("c-tgvpn.json").is_file());
    // Every update released the lock on return.
    let held = lock_sidecar_record(&dir, "c-tgvpn").unwrap();
    drop(held);
}
