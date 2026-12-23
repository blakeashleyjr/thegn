use super::*;

/// The terminal UI's choice for a flag, an environment origin and a token,
/// through the same parse ([`resolve_connect`]) production uses. A `peer:`
/// selection resolves to a fixture TCP address so the pure path is exercised
/// without a profile store.
fn pick(
    enabled: bool,
    flag: Option<&str>,
    env: Option<&str>,
    token: Option<&str>,
) -> Result<TransportChoice, SelectError> {
    let connect = ConnectInputs {
        connect_flag: flag.map(str::to_owned),
        connect_env: env.map(str::to_owned),
        alias: None,
    };
    let remote = resolve_connect(&connect, || token.map(str::to_owned), fixture_peer)?;
    select_transport(&inputs(enabled, remote))
}

fn fixture_peer(name: &str) -> Result<ControlAddr, SelectError> {
    Ok(ControlAddr::Tcp {
        addr: format!("{name}.peer.invalid:1"),
        token: "peer-token".into(),
    })
}

fn inputs(enabled: bool, remote: Option<ControlAddr>) -> SelectInputs {
    SelectInputs {
        caller: Caller::Tui,
        daemon_enabled: enabled,
        remote,
        live_service: None,
    }
}

/// A command-line caller, with `live` as the service it found.
fn cli(enabled: bool, live: Option<&str>) -> SelectInputs {
    SelectInputs {
        caller: Caller::Cli,
        live_service: live.map(|path| ControlAddr::Unix(path.into())),
        ..inputs(enabled, None)
    }
}

fn kind(choice: &TransportChoice) -> &'static str {
    match choice {
        TransportChoice::InProcess => "in-process",
        TransportChoice::LocalDaemon => "local-daemon",
        TransportChoice::Remote(ControlAddr::HttpOrigin { .. }) => "remote-origin",
        TransportChoice::Remote(ControlAddr::Tcp { .. }) => "remote-tcp",
        TransportChoice::Remote(ControlAddr::Unix(_)) => "remote-unix",
        #[cfg(feature = "iroh")]
        TransportChoice::Remote(ControlAddr::Iroh { .. }) => "remote-iroh",
        TransportChoice::Existing(_) => "existing",
    }
}

#[test]
fn the_daemon_switch_picks_between_the_local_daemon_and_in_process() {
    let on = pick(true, None, None, None).unwrap();
    let off = pick(false, None, None, None).unwrap();
    assert_eq!(kind(&on), "local-daemon");
    assert_eq!(kind(&off), "in-process");
}

#[test]
fn a_remote_origin_beats_the_daemon_switch_either_way() {
    for enabled in [true, false] {
        let choice = pick(enabled, Some("https://box.example"), None, Some("tgc1_x")).unwrap();
        assert_eq!(kind(&choice), "remote-origin", "enabled={enabled}");
    }
}

#[test]
fn the_flag_beats_the_environment_and_blank_values_are_absent() {
    let both = pick(
        true,
        Some("http://flag.example:8080"),
        Some("http://env.example:9090"),
        Some("t"),
    )
    .unwrap();
    let TransportChoice::Remote(ControlAddr::HttpOrigin { origin, .. }) = both else {
        panic!("expected an origin");
    };
    assert_eq!(origin, "http://flag.example:8080");

    let blank_flag = pick(true, Some("  "), Some("http://env.example"), Some("t")).unwrap();
    let TransportChoice::Remote(ControlAddr::HttpOrigin { origin, .. }) = blank_flag else {
        panic!("expected the environment's origin");
    };
    assert_eq!(origin, "http://env.example");

    let blank_both = pick(false, Some(""), Some(" "), Some("t")).unwrap();
    assert_eq!(kind(&blank_both), "in-process");
}

#[test]
fn a_remote_origin_without_a_token_is_refused_not_downgraded() {
    for token in [None, Some(""), Some("   ")] {
        assert_eq!(
            pick(true, Some("https://box.example"), None, token).unwrap_err(),
            SelectError::MissingToken
        );
    }
}

#[test]
fn a_token_with_no_origin_is_ignored() {
    let choice = pick(false, None, None, Some("tgc1_x")).unwrap();
    assert_eq!(kind(&choice), "in-process");
}

#[test]
fn origins_normalise_to_a_scheme_and_authority() {
    let tcp = pick(true, Some("10.0.0.5:5390"), None, Some("t")).unwrap();
    let TransportChoice::Remote(ControlAddr::Tcp { addr, token }) = tcp else {
        panic!("host:port is a socket address");
    };
    assert_eq!((addr.as_str(), token.as_str()), ("10.0.0.5:5390", "t"));

    let trailing = pick(true, Some("https://box.example/"), None, Some("t")).unwrap();
    let TransportChoice::Remote(ControlAddr::HttpOrigin { origin, .. }) = trailing else {
        panic!("https is an origin");
    };
    assert_eq!(origin, "https://box.example");
}

#[test]
fn malformed_origins_are_named_in_the_error() {
    for bad in [
        "ftp://box.example",
        "https://",
        "https://box.example/path",
        "https://user@box.example",
        "box.example",
        ":5390",
        "box.example:",
        "http://box example",
    ] {
        assert_eq!(
            pick(true, Some(bad), None, Some("t")).unwrap_err(),
            SelectError::BadOrigin(bad.to_owned()),
            "{bad:?}"
        );
    }
}

#[test]
fn the_remote_choice_never_prints_its_token() {
    let choice = pick(true, Some("https://box.example"), None, Some("tgc1_secret")).unwrap();
    assert!(!format!("{choice:?}").contains("tgc1_secret"));
}

#[test]
fn a_command_line_caller_never_hosts_a_service_even_with_the_daemon_disabled() {
    // The H7 case: `[daemon] enabled = false` used to mean "in-process", so a
    // CLI verb would build its own empty service and report no sessions.
    let refused = select_transport(&cli(false, None)).unwrap_err();
    assert_eq!(refused, SelectError::NoService);
    let message = refused.to_string();
    assert!(message.contains("thegn serve"), "names the fix: {message}");
    assert!(message.contains("[daemon]"), "names the fix: {message}");
}

#[test]
fn a_command_line_caller_never_starts_a_daemon_either() {
    assert_eq!(
        select_transport(&cli(true, None)).unwrap_err(),
        SelectError::NoService,
        "a daemon that is enabled but not running is not started for a read verb"
    );
}

#[test]
fn a_command_line_caller_uses_the_live_service_it_found_whatever_the_config_says() {
    for enabled in [true, false] {
        let choice = select_transport(&cli(enabled, Some("/run/ui/tui-1-0.sock"))).unwrap();
        let TransportChoice::Existing(ControlAddr::Unix(path)) = choice else {
            panic!("expected the live socket");
        };
        assert_eq!(path, std::path::Path::new("/run/ui/tui-1-0.sock"));
    }
}

#[test]
fn a_remote_origin_still_wins_for_a_command_line_caller() {
    let mut remote = cli(false, Some("/run/ui/tui-1-0.sock"));
    remote.remote = Some(ControlAddr::HttpOrigin {
        origin: "https://box.example".into(),
        token: "t".into(),
    });
    assert_eq!(kind(&select_transport(&remote).unwrap()), "remote-origin");
}

#[test]
fn the_terminal_ui_ignores_a_live_service_and_picks_by_config() {
    for (enabled, expected) in [(true, "local-daemon"), (false, "in-process")] {
        let mut ui = inputs(enabled, None);
        ui.live_service = Some(ControlAddr::Unix("/run/other/tui-9-0.sock".into()));
        assert_eq!(kind(&select_transport(&ui).unwrap()), expected);
    }
}

#[test]
fn an_unspecified_caller_is_the_safe_one() {
    assert_eq!(SelectInputs::default().caller, Caller::Cli);
    assert_eq!(
        select_transport(&SelectInputs::default()).unwrap_err(),
        SelectError::NoService
    );
}

fn alias() -> ControlAddr {
    ControlAddr::Tcp {
        addr: "127.0.0.1:4242".into(),
        token: "alias-token".into(),
    }
}

fn resolve(
    flag: Option<&str>,
    env: Option<&str>,
    alias: Option<ControlAddr>,
    token: Option<&str>,
) -> Result<Option<ControlAddr>, SelectError> {
    let connect = ConnectInputs {
        connect_flag: flag.map(str::to_owned),
        connect_env: env.map(str::to_owned),
        alias,
    };
    resolve_connect(&connect, || token.map(str::to_owned), fixture_peer)
}

fn addr_of(addr: &ControlAddr) -> String {
    match addr {
        ControlAddr::Tcp { addr, .. } => format!("tcp:{addr}"),
        ControlAddr::HttpOrigin { origin, .. } => format!("origin:{origin}"),
        ControlAddr::Unix(path) => format!("unix:{}", path.display()),
        #[cfg(feature = "iroh")]
        ControlAddr::Iroh { endpoint, .. } => format!("iroh:{}", endpoint.id),
    }
}

#[test]
fn the_flag_beats_thegn_connect_which_beats_the_control_addr_alias() {
    let flag = resolve(
        Some("peer:fly"),
        Some("https://env.example"),
        Some(alias()),
        Some("t"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(addr_of(&flag), "tcp:fly.peer.invalid:1");

    let env = resolve(None, Some("https://env.example"), Some(alias()), Some("t"))
        .unwrap()
        .unwrap();
    assert_eq!(addr_of(&env), "origin:https://env.example");

    let aliased = resolve(Some(" "), Some(""), Some(alias()), None)
        .unwrap()
        .unwrap();
    let ControlAddr::Tcp { addr, token } = aliased else {
        panic!("the alias is a TCP address");
    };
    assert_eq!(
        (addr.as_str(), token.as_str()),
        ("127.0.0.1:4242", "alias-token")
    );

    assert!(resolve(None, None, None, Some("t")).unwrap().is_none());
}

#[test]
fn a_peer_selection_reads_its_own_profile_never_the_origin_token() {
    let connect = ConnectInputs {
        connect_flag: Some("peer:fly".into()),
        ..ConnectInputs::default()
    };
    let mut asked_for = None;
    let addr = resolve_connect(
        &connect,
        || panic!("a peer carries its own credential; THEGN_CONNECT_TOKEN is not read"),
        |name| {
            asked_for = Some(name.to_owned());
            fixture_peer(name)
        },
    )
    .unwrap();
    assert_eq!(asked_for.as_deref(), Some("fly"));
    assert!(addr.is_some());

    // An origin never consults the peer store.
    let origin = ConnectInputs {
        connect_env: Some("box.example:5390".into()),
        ..ConnectInputs::default()
    };
    let addr = resolve_connect(
        &origin,
        || Some("t".into()),
        |_| panic!("an origin is not a peer"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(addr_of(&addr), "tcp:box.example:5390");
}

#[test]
fn a_peer_resolution_failure_is_the_selection_error_not_a_local_fallback() {
    let connect = ConnectInputs {
        connect_flag: Some("peer:gone".into()),
        alias: Some(alias()),
        ..ConnectInputs::default()
    };
    let refused = resolve_connect(
        &connect,
        || None,
        |name| {
            Err(SelectError::Peer {
                name: name.to_owned(),
                reason: "no direct peer profile named gone".into(),
            })
        },
    )
    .unwrap_err();
    let message = refused.to_string();
    assert!(message.contains("gone"), "{message}");
    assert!(
        message.contains("thegn pair direct redeem gone"),
        "{message}"
    );
}

#[test]
fn malformed_peer_names_are_refused_before_any_profile_is_read() {
    for bad in [
        "peer:",
        "peer:../etc",
        "peer:a b",
        "peer:fly.json",
        "peer:x/y",
    ] {
        let connect = ConnectInputs {
            connect_flag: Some(bad.into()),
            ..ConnectInputs::default()
        };
        let refused =
            resolve_connect(&connect, || None, |_| panic!("not a valid name: {bad}")).unwrap_err();
        assert_eq!(
            refused,
            SelectError::BadPeer(bad.trim_start_matches(PEER_PREFIX).to_owned()),
            "{bad:?}"
        );
    }
    assert!(is_peer_name("fly"));
    assert!(is_peer_name("build-host-1_b"));
    assert!(!is_peer_name(&"x".repeat(65)));
}

#[test]
fn a_peer_selection_beats_the_daemon_switch_and_is_remote() {
    for enabled in [true, false] {
        let choice = pick(enabled, None, Some("peer:fly"), None).unwrap();
        assert_eq!(kind(&choice), "remote-tcp", "enabled={enabled}");
    }
}

#[cfg(not(feature = "iroh"))]
#[test]
fn the_production_peer_resolver_without_iroh_refuses_with_the_build_fix() {
    let refused = super::super::startup::resolve_peer("fly").unwrap_err();
    assert_eq!(refused, SelectError::PeerUnsupported("fly".into()));
    assert!(refused.to_string().contains("--features iroh"), "{refused}");
}
