//! thegn desktop client.
//!
//! `thegn-gui [--demo] [--socket P] [--session ID] [--interactive] [--theme NAME]`
//! — see `gui/README.md` for the keymap and design rules.
//!
//! Env: `THEGN_GUI_STATS=1` logs a frame-stats summary every 240 frames;
//! `THEGN_GUI_LATENCY=low|balanced|power`; `THEGN_GUI_POWER=low` prefers the
//! integrated GPU; `THEGN_GUI_ALLOW_SOFTWARE=1` permits a software
//! rasteriser (logged loudly).

#[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios")))]
use thegn_gui::shell;

#[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios")))]
fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.is_empty() && v != "0")
}

#[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios")))]
#[allow(clippy::disallowed_macros)] // CLI usage errors: stderr is the channel.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use thegn_gfx::LatencyMode;
    use thegn_gui::cli;

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = match cli::parse(&argv) {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("thegn-gui: {msg}");
            std::process::exit(2);
        }
    };
    let profile = match cli::resolve_profile(args.profile.as_deref()) {
        Ok(name) => name,
        Err(error) => {
            eprintln!("thegn-gui: could not initialize profile: {error}");
            std::process::exit(2);
        }
    };
    // `--connect`: the plaintext policy and the token are settled before any
    // window opens, so a refusal is a message on stderr, not a blank client.
    let remote = match args.connect.as_deref().filter(|_| !args.demo) {
        None => None,
        Some(origin) => {
            let allow = args.allow_plaintext_remote
                || thegn_client::TransportOptions::from_env().allow_plaintext_remote;
            let checked = cli::check_remote(origin, allow).and_then(|()| {
                cli::read_token(
                    args.token_file.as_deref(),
                    std::env::var("THEGN_TOKEN").ok().as_deref(),
                )
            });
            match checked {
                Ok(token) => Some(shell::RemoteTarget {
                    origin: origin.to_string(),
                    token,
                    allow_plaintext_remote: allow,
                }),
                Err(msg) => {
                    eprintln!("thegn-gui: {msg}");
                    std::process::exit(2);
                }
            }
        }
    };
    // A shell inside a thegn pane inherits its daemon's socket. An explicit
    // `--profile` or `--socket` outranks that: connecting to the pane's
    // daemon while saving this profile's files would push one profile's
    // session state into another's daemon.
    let explicit_target = args.profile.is_some() || args.socket.is_some();
    let inherited_socket = cli::hosted_forwarded_socket();
    if explicit_target && args.forwarded_socket.is_none() && inherited_socket.is_some() {
        eprintln!(
            "thegn-gui: {} given inside a thegn pane: using {}, not this pane's daemon",
            if args.profile.is_some() {
                "--profile"
            } else {
                "--socket"
            },
            if args.profile.is_some() {
                "that profile's own daemon"
            } else {
                "that socket"
            },
        );
    }
    let forwarded_socket = args
        .forwarded_socket
        .clone()
        .or_else(|| inherited_socket.filter(|_| !explicit_target));
    let socket = if args.demo || remote.is_some() {
        None
    } else if let Some(path) = forwarded_socket.as_deref() {
        match cli::resolve_forwarded_socket(path) {
            Ok(s) => Some(s),
            Err(msg) => {
                eprintln!("thegn-gui: {msg}");
                std::process::exit(2);
            }
        }
    } else {
        // An explicit `--profile` ignores the inherited `THEGN_CONTROL_SOCKET`.
        let inherited = if args.profile.is_some() {
            None
        } else {
            std::env::var_os("THEGN_CONTROL_SOCKET")
        };
        match cli::resolve_profile_socket_with(&profile, args.socket.as_deref(), inherited) {
            Ok(s) => Some(s),
            Err(msg) => {
                eprintln!("thegn-gui: {msg}");
                std::process::exit(2);
            }
        }
    };
    let config = load_config(&args, &profile);
    let config_file = args
        .config
        .clone()
        .or_else(|| Some(profile.config_dir().join("gui.toml")));
    let setup_first_run = first_run_eligible(
        args.demo,
        args.tui,
        config_file.as_ref().is_some_and(|p| p.exists()),
    );
    let profile_picker = cli::profile_picker_model(&profile);
    // A sibling window for another profile must not inherit this window's
    // forwarded transport: it resolves its own profile's daemon.
    let profile_environment = profile.child_environment().to_vec();
    let opts = shell::Options {
        demo: args.demo,
        banner: args
            .demo
            .then(|| "Demo mode: fake data, no daemon.".to_string()),
        socket,
        // An inherited pane socket belongs to a daemon on this machine.
        socket_forwarded: args.forwarded_socket.is_some(),
        remote,
        session: args.session,
        interactive: args.interactive,
        tui: args.tui,
        theme: args.theme,
        log_stats: env_flag("THEGN_GUI_STATS"),
        // The environment outranks the saved setting.
        latency: match std::env::var("THEGN_GUI_LATENCY").as_deref() {
            Ok("low") => LatencyMode::LowLatency,
            Ok("power") => LatencyMode::PowerSaver,
            Ok("balanced") => LatencyMode::Balanced,
            _ => config.latency.unwrap_or_default(),
        },
        low_power: std::env::var("THEGN_GUI_POWER").as_deref() == Ok("low"),
        allow_software: env_flag("THEGN_GUI_ALLOW_SOFTWARE"),
        config,
        launch_overrides: shell::ClientConfig {
            option_as_meta: args.option_as_meta,
            app_first: args.app_first,
            osc52_write: args.osc52_write,
            reduced_motion: env_flag("THEGN_GUI_REDUCED_MOTION"),
            ..shell::ClientConfig::default()
        },
        profile_picker,
        profile_environment,
        window: None,
        window_store: Some(profile.window_file())
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| shell::WindowGeometryStore::from_json(&s))
            .unwrap_or_default(),
        window_file: Some(profile.window_file()),
        session_doc: (!args.demo)
            .then(|| profile.session_file())
            .and_then(|p| std::fs::read_to_string(p).ok()),
        session_file: Some(profile.session_file()),
        config_file,
        setup_first_run,
    };
    shell::run(opts)
}

/// `gui.toml` (or `--config`) under the flags: a flag only ever turns a
/// setting on. A missing default file is normal; an unreadable or invalid one
/// is reported and ignored (the client must start).
#[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios")))]
fn load_config(
    args: &thegn_gui::cli::Args,
    profile: &thegn_gui::cli::ResolvedProfile,
) -> shell::ClientConfig {
    let explicit = args.config.is_some();
    let path = args
        .config
        .clone()
        .or_else(|| Some(profile.config_dir().join("gui.toml")));
    let from_file = path.and_then(|p| match std::fs::read_to_string(&p) {
        Ok(src) => match shell::ClientConfig::parse_toml(&src) {
            Ok(c) => Some(c),
            Err(e) => {
                log::error!("{}: {e}", p.display());
                // Keep the independently readable setup checkpoint even
                // when another preference makes the whole file invalid.
                Some(shell::ClientConfig::setup_progress_from_toml(&src))
            }
        },
        Err(e) if explicit => {
            log::error!("{}: {e}", p.display());
            None
        }
        Err(_) => None,
    });
    let flags = shell::ClientConfig {
        option_as_meta: args.option_as_meta,
        app_first: args.app_first,
        osc52_write: args.osc52_write,
        reduced_motion: env_flag("THEGN_GUI_REDUCED_MOTION"),
        keybinds: Vec::new(),
        ..shell::ClientConfig::default()
    };
    from_file.unwrap_or_default().merged(&flags)
}

/// Demo runs can create window/session state, which says nothing about
/// whether the user has seen the real first-run walkthrough.
#[cfg(not(target_arch = "wasm32"))]
fn first_run_eligible(demo: bool, tui: bool, config_exists: bool) -> bool {
    !demo && !tui && !config_exists
}

/// The browser build starts from `lib.rs`'s `#[wasm_bindgen(start)]`.
#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::first_run_eligible;

    #[test]
    fn a_demo_before_the_first_normal_launch_does_not_consume_first_run() {
        assert!(
            !first_run_eligible(true, false, false),
            "demo never opens setup"
        );
        // A demo may have written window/session state, but those files do
        // not make an otherwise fresh normal launch ineligible.
        assert!(first_run_eligible(false, false, false));
    }

    #[test]
    fn a_saved_profile_or_tui_launch_does_not_auto_open_setup() {
        assert!(!first_run_eligible(false, false, true));
        assert!(!first_run_eligible(false, true, false));
    }

    #[test]
    fn launcher_keeps_a_saved_setup_checkpoint_when_another_preference_is_invalid() {
        let path = std::env::temp_dir().join(format!(
            "thegn-gui-launch-config-{}.toml",
            std::process::id()
        ));
        std::fs::write(
            &path,
            "setup_step = 3\nsetup_started = true\nfont_px = nope\n",
        )
        .unwrap();
        let args = thegn_gui::cli::Args {
            config: Some(path.clone()),
            ..Default::default()
        };
        // The default profile touches no directory and no environment.
        let profile = thegn_gui::cli::resolve_profile(Some("default")).unwrap();
        let config = super::load_config(&args, &profile);
        assert_eq!(config.setup_step, 3);
        assert!(config.setup_started);
        std::fs::remove_file(path).unwrap();
    }
}
