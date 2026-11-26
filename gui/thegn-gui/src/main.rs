//! thegn desktop client.
//!
//! `thegn-gui [--demo] [--socket P] [--session ID] [--interactive] [--theme NAME]`
//! — see `gui/README.md` for the keymap and design rules.
//!
//! Env: `THEGN_GUI_STATS=1` logs a frame-stats summary every 240 frames;
//! `THEGN_GUI_LATENCY=low|balanced|power`; `THEGN_GUI_POWER=low` prefers the
//! integrated GPU; `THEGN_GUI_ALLOW_SOFTWARE=1` permits a software
//! rasteriser (logged loudly).

#[cfg(not(target_arch = "wasm32"))]
use thegn_gui::shell;

#[cfg(not(target_arch = "wasm32"))]
fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.is_empty() && v != "0")
}

#[cfg(not(target_arch = "wasm32"))]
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
    let socket = if args.demo || remote.is_some() {
        None
    } else {
        match cli::resolve_socket(args.socket.as_deref()) {
            Ok(s) => Some(s),
            Err(msg) => {
                eprintln!("thegn-gui: {msg}");
                std::process::exit(2);
            }
        }
    };
    let config = load_config(&args);
    let opts = shell::Options {
        demo: args.demo,
        banner: args
            .demo
            .then(|| "Demo mode: fake data, no daemon.".to_string()),
        socket,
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
        window: None,
        window_store: window_file()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| shell::WindowGeometryStore::from_json(&s))
            .unwrap_or_default(),
        window_file: window_file(),
        session_doc: (!args.demo)
            .then(session_file)
            .flatten()
            .and_then(|p| std::fs::read_to_string(p).ok()),
        session_file: session_file(),
        config_file: args
            .config
            .clone()
            .or_else(|| config_dir().map(|d| d.join("gui.toml"))),
    };
    shell::run(opts)
}

/// `gui.toml` (or `--config`) under the flags: a flag only ever turns a
/// setting on. A missing default file is normal; an unreadable or invalid one
/// is reported and ignored (the client must start).
#[cfg(not(target_arch = "wasm32"))]
fn load_config(args: &thegn_gui::cli::Args) -> shell::ClientConfig {
    let explicit = args.config.is_some();
    let path = args
        .config
        .clone()
        .or_else(|| config_dir().map(|d| d.join("gui.toml")));
    let from_file = path.and_then(|p| match std::fs::read_to_string(&p) {
        Ok(src) => match shell::ClientConfig::parse_toml(&src) {
            Ok(c) => Some(c),
            Err(e) => {
                log::error!("{}: {e}", p.display());
                None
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

/// `$XDG_CONFIG_HOME/thegn` (else `~/.config/thegn`).
#[cfg(not(target_arch = "wasm32"))]
fn config_dir() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("thegn"))
}

/// Where the window geometry is remembered: `$XDG_STATE_HOME/thegn/gui-window.json`.
#[cfg(not(target_arch = "wasm32"))]
fn window_file() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/state"))
        })?;
    Some(base.join("thegn/gui-window.json"))
}

/// Where the session (tabs, panes, the client's place in them) is kept:
/// `$XDG_STATE_HOME/thegn/gui-session.json`.
#[cfg(not(target_arch = "wasm32"))]
fn session_file() -> Option<std::path::PathBuf> {
    window_file().map(|p| p.with_file_name("gui-session.json"))
}

/// The browser build starts from `lib.rs`'s `#[wasm_bindgen(start)]`.
#[cfg(target_arch = "wasm32")]
fn main() {}
