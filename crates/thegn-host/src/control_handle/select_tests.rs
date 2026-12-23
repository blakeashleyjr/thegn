use super::*;

fn inputs(
    enabled: bool,
    flag: Option<&str>,
    env: Option<&str>,
    token: Option<&str>,
) -> SelectInputs {
    SelectInputs {
        caller: Caller::Tui,
        daemon_enabled: enabled,
        connect_flag: flag.map(str::to_owned),
        connect_env: env.map(str::to_owned),
        token: token.map(str::to_owned),
        live_service: None,
    }
}

/// A command-line caller, with `live` as the service it found.
fn cli(enabled: bool, live: Option<&str>) -> SelectInputs {
    SelectInputs {
        caller: Caller::Cli,
        live_service: live.map(|path| ControlAddr::Unix(path.into())),
        ..inputs(enabled, None, None, None)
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
    let on = select_transport(&inputs(true, None, None, None)).unwrap();
    let off = select_transport(&inputs(false, None, None, None)).unwrap();
    assert_eq!(kind(&on), "local-daemon");
    assert_eq!(kind(&off), "in-process");
}

#[test]
fn a_remote_origin_beats_the_daemon_switch_either_way() {
    for enabled in [true, false] {
        let choice = select_transport(&inputs(
            enabled,
            Some("https://box.example"),
            None,
            Some("tgc1_x"),
        ))
        .unwrap();
        assert_eq!(kind(&choice), "remote-origin", "enabled={enabled}");
    }
}

#[test]
fn the_flag_beats_the_environment_and_blank_values_are_absent() {
    let both = select_transport(&inputs(
        true,
        Some("http://flag.example:8080"),
        Some("http://env.example:9090"),
        Some("t"),
    ))
    .unwrap();
    let TransportChoice::Remote(ControlAddr::HttpOrigin { origin, .. }) = both else {
        panic!("expected an origin");
    };
    assert_eq!(origin, "http://flag.example:8080");

    let blank_flag = select_transport(&inputs(
        true,
        Some("  "),
        Some("http://env.example"),
        Some("t"),
    ))
    .unwrap();
    let TransportChoice::Remote(ControlAddr::HttpOrigin { origin, .. }) = blank_flag else {
        panic!("expected the environment's origin");
    };
    assert_eq!(origin, "http://env.example");

    let blank_both = select_transport(&inputs(false, Some(""), Some(" "), Some("t"))).unwrap();
    assert_eq!(kind(&blank_both), "in-process");
}

#[test]
fn a_remote_origin_without_a_token_is_refused_not_downgraded() {
    for token in [None, Some(""), Some("   ")] {
        assert_eq!(
            select_transport(&inputs(true, Some("https://box.example"), None, token)).unwrap_err(),
            SelectError::MissingToken
        );
    }
}

#[test]
fn a_token_with_no_origin_is_ignored() {
    let choice = select_transport(&inputs(false, None, None, Some("tgc1_x"))).unwrap();
    assert_eq!(kind(&choice), "in-process");
}

#[test]
fn origins_normalise_to_a_scheme_and_authority() {
    let tcp = select_transport(&inputs(true, Some("10.0.0.5:5390"), None, Some("t"))).unwrap();
    let TransportChoice::Remote(ControlAddr::Tcp { addr, token }) = tcp else {
        panic!("host:port is a socket address");
    };
    assert_eq!((addr.as_str(), token.as_str()), ("10.0.0.5:5390", "t"));

    let trailing =
        select_transport(&inputs(true, Some("https://box.example/"), None, Some("t"))).unwrap();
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
            select_transport(&inputs(true, Some(bad), None, Some("t"))).unwrap_err(),
            SelectError::BadOrigin(bad.to_owned()),
            "{bad:?}"
        );
    }
}

#[test]
fn the_remote_choice_never_prints_its_token() {
    let choice = select_transport(&inputs(
        true,
        Some("https://box.example"),
        None,
        Some("tgc1_secret"),
    ))
    .unwrap();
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
    remote.connect_flag = Some("https://box.example".into());
    remote.token = Some("t".into());
    assert_eq!(kind(&select_transport(&remote).unwrap()), "remote-origin");
}

#[test]
fn the_terminal_ui_ignores_a_live_service_and_picks_by_config() {
    for (enabled, expected) in [(true, "local-daemon"), (false, "in-process")] {
        let mut ui = inputs(enabled, None, None, None);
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
