//! Desktop command line.

use std::path::{Path, PathBuf};

/// The usage text.
pub const USAGE: &str = "usage: thegn-gui [--demo] [--socket <path>] [--session <id>] [--interactive] [--tui] [--theme <name>]\n\
                 [--connect <http://host:port> [--token-file <path>] [--allow-plaintext-remote]]\n\
                 [--config <path>] [--option-as-meta] [--app-first] [--osc52-write]\n\
\n\
  --demo          built-in fake worktrees, sessions and scripted output (no daemon)\n\
  --socket PATH   the daemon's control socket (default: $THEGN_CONTROL_SOCKET, else the\n\
                  only $XDG_RUNTIME_DIR/thegn/*/daemon.sock)\n\
  --connect URL   a `thegn serve` daemon over the network (http://host:port) instead of the\n\
                  socket; the token is read from --token-file or $THEGN_TOKEN\n\
  --allow-plaintext-remote  let --connect send the token and every keystroke UNENCRYPTED\n\
                  to a non-loopback address (a trusted tailnet or WireGuard only; an SSH\n\
                  forward to a loopback address needs no flag). Also THEGN_ALLOW_PLAINTEXT_REMOTE=1\n\
  --session ID    attach this session on start (observer unless --interactive)\n\
  --interactive   with --session: type into and resize it\n\
  --tui           start in TUI mode: thegn's whole terminal UI, full-window (leader returns)\n\
  --theme NAME    a thegn theme preset (default: prism)\n\
  --config PATH   client settings (default: $XDG_CONFIG_HOME/thegn/gui.toml)\n\
  --option-as-meta  macOS: Option sends Meta instead of typing its layer\n\
  --app-first     app chords win over a program in an interactive pane\n\
  --osc52-write   let a program set the system clipboard (off: output is untrusted)\n\
\n\
`thegn-gui attach …` is accepted as an alias.";

/// Parsed options.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Args {
    /// Demo mode.
    pub demo: bool,
    /// Control socket (live mode).
    pub socket: Option<PathBuf>,
    /// Session to attach on start.
    pub session: Option<String>,
    /// Attach it interactively.
    pub interactive: bool,
    /// Start in TUI mode.
    pub tui: bool,
    /// Theme preset.
    pub theme: Option<String>,
    /// Client settings file (default: the config directory's `gui.toml`).
    pub config: Option<PathBuf>,
    /// macOS: Option sends Meta.
    pub option_as_meta: bool,
    /// App chords win over a program in an interactive pane.
    pub app_first: bool,
    /// A program may set the system clipboard (OSC 52).
    pub osc52_write: bool,
    /// A `thegn serve` daemon's origin (`http://host:port`), instead of a socket.
    pub connect: Option<String>,
    /// The file the `--connect` token is read from (else `$THEGN_TOKEN`).
    pub token_file: Option<PathBuf>,
    /// Allow `--connect` to a non-loopback address over plaintext HTTP.
    pub allow_plaintext_remote: bool,
}

/// Parse argv (after the binary name). The socket is not resolved here.
pub fn parse(argv: &[String]) -> Result<Args, String> {
    let mut it = argv.iter().map(String::as_str).peekable();
    if it.peek() == Some(&"attach") {
        it.next();
    }
    let mut a = Args::default();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| {
            it.next()
                .map(str::to_string)
                .ok_or_else(|| format!("{name} needs a value\n{USAGE}"))
        };
        match arg {
            "--demo" => a.demo = true,
            "--socket" => a.socket = Some(PathBuf::from(value(arg)?)),
            "--session" => a.session = Some(value(arg)?),
            "--interactive" => a.interactive = true,
            "--tui" => a.tui = true,
            "--theme" => a.theme = Some(value(arg)?),
            "--config" => a.config = Some(PathBuf::from(value(arg)?)),
            "--option-as-meta" => a.option_as_meta = true,
            "--app-first" => a.app_first = true,
            "--osc52-write" => a.osc52_write = true,
            "--connect" => a.connect = Some(value(arg)?),
            "--token-file" => a.token_file = Some(PathBuf::from(value(arg)?)),
            "--allow-plaintext-remote" => a.allow_plaintext_remote = true,
            "-h" | "--help" => return Err(USAGE.to_string()),
            other => return Err(format!("unknown option {other:?}\n{USAGE}")),
        }
    }
    Ok(a)
}

/// Whether `--connect <origin>` may proceed. The native client has no TLS, so
/// the only safe targets are loopback (an SSH forward, a local daemon) and,
/// when the user opts in with `--allow-plaintext-remote` (or the environment
/// variable), a trusted private network. The refusal names the flag, so the
/// user can tell a switch exists and what it costs.
pub fn check_remote(origin: &str, allow_plaintext_remote: bool) -> Result<(), String> {
    use thegn_client::platform::WebOrigin;
    let parsed = WebOrigin::parse(origin).map_err(|e| format!("--connect {origin}: {e}"))?;
    if parsed.secure() {
        return Err(format!(
            "--connect {origin}: https:// needs TLS, which this client does not have; \
             use http:// over an SSH forward to a loopback address, or a private network with --allow-plaintext-remote"
        ));
    }
    if !parsed.is_loopback() && !allow_plaintext_remote {
        return Err(format!(
            "--connect {origin}: plaintext http:// to a non-loopback address is refused \
             (the token and every keystroke would cross the network unencrypted). \
             Use an SSH forward to a loopback address, or on a trusted private network \
             (tailnet, WireGuard) pass --allow-plaintext-remote"
        ));
    }
    Ok(())
}

/// The `--connect` token: the file named by `--token-file`, else
/// `$THEGN_TOKEN`; trimmed, and never empty.
pub fn read_token(file: Option<&Path>, env: Option<&str>) -> Result<String, String> {
    let raw = match file {
        Some(p) => {
            std::fs::read_to_string(p).map_err(|e| format!("--token-file {}: {e}", p.display()))?
        }
        None => env
            .map(str::to_string)
            .ok_or("--connect needs a token: pass --token-file <path> or set THEGN_TOKEN")?,
    };
    let token = raw.trim();
    if token.is_empty() {
        return Err("the --connect token is empty".into());
    }
    Ok(token.to_string())
}

/// The control socket: explicit, then `$THEGN_CONTROL_SOCKET`, then the
/// single `daemon.sock` under `$XDG_RUNTIME_DIR/thegn/`.
pub fn resolve_socket(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Some(s) = std::env::var_os("THEGN_CONTROL_SOCKET").filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(s));
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let found: Vec<PathBuf> = runtime
        .map(|r| r.join("thegn"))
        .and_then(|d| std::fs::read_dir(d).ok())
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path().join("daemon.sock"))
        .filter(|p| p.exists())
        .collect();
    match found.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(format!(
            "no daemon socket found: pass --socket <path>, set THEGN_CONTROL_SOCKET, or run with --demo\n{USAGE}"
        )),
        many => Err(format!(
            "several daemon sockets found; pick one with --socket:\n{}\n",
            many.iter()
                .map(|p| format!("  {}", p.display()))
                .collect::<Vec<_>>()
                .join("\n")
        )),
    }
}

/// Build the local endpoint from an explicit socket setting. Windows daemon
/// endpoints are passed as their stable `\\.\pipe\thegn-...` name.
///
/// Anything that starts with `\\` is meant as a pipe and must be a *local*
/// pipe the daemon could have derived ([`thegn_client::validate_pipe_name`]):
/// the client types into whatever answers a pipe without a token, and
/// `\\.\pipe\..\UNC\host\pipe\x` would reach a remote SMB pipe. The name
/// comes from `--socket` or `THEGN_CONTROL_SOCKET`, so it is checked here, with
/// the reason, rather than dialled.
pub fn local_endpoint(path: &Path) -> Result<thegn_client::Endpoint, String> {
    match path.to_str().filter(|s| s.starts_with(r"\\")) {
        Some(name) => thegn_client::Endpoint::pipe(name).map_err(|e| e.to_string()),
        None => Ok(thegn_client::Endpoint::Unix(path.to_path_buf())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn parses_flags_and_the_attach_alias() {
        assert_eq!(parse(&[]).unwrap(), Args::default());
        let a = parse(&argv(
            "attach --socket /s --session abc --interactive --theme nord",
        ))
        .unwrap();
        assert_eq!(a.socket.as_deref(), Some(Path::new("/s")));
        assert_eq!(a.session.as_deref(), Some("abc"));
        assert!(a.interactive && !a.demo);
        assert_eq!(a.theme.as_deref(), Some("nord"));
        assert!(parse(&argv("--demo")).unwrap().demo);
        let c = parse(&argv(
            "--config /c.toml --option-as-meta --app-first --osc52-write",
        ))
        .unwrap();
        assert_eq!(c.config.as_deref(), Some(Path::new("/c.toml")));
        assert!(c.option_as_meta && c.app_first && c.osc52_write);
        assert!(
            !parse(&[]).unwrap().osc52_write,
            "clipboard writes are opt-in"
        );
        assert!(parse(&argv("--tui")).unwrap().tui);
        assert!(!parse(&[]).unwrap().tui, "TUI mode is opt-in");
        assert!(parse(&argv("--session")).is_err());
        assert!(parse(&argv("--bogus")).is_err());
    }

    #[test]
    fn local_endpoint_preserves_windows_named_pipe_names() {
        let pipe = Path::new(r"\\.\pipe\thegn-gui-fixture");
        assert_eq!(
            local_endpoint(pipe),
            Ok(thegn_client::Endpoint::Pipe(
                pipe.to_string_lossy().into_owned()
            ))
        );
        assert_eq!(
            local_endpoint(Path::new("/tmp/thegn.sock")),
            Ok(thegn_client::Endpoint::Unix(PathBuf::from(
                "/tmp/thegn.sock"
            )))
        );
    }

    #[test]
    fn local_endpoint_refuses_pipe_names_that_leave_the_local_namespace() {
        for bad in [
            r"\\.\pipe\..\UNC\host\pipe\x",
            r"\\.\pipe\thegn-..\x",
            r"\\server\pipe\thegn-x",
            r"\\.\pipe\other-x",
            r"\\.\pipe\thegn-a/b",
            r"\\.\pipe\",
        ] {
            let refused = local_endpoint(Path::new(bad));
            assert!(
                refused.as_ref().is_err_and(|why| why.contains("refusing pipe endpoint")),
                "{bad}: {refused:?}"
            );
        }
        // A unix path that merely mentions a pipe is still a unix path.
        assert!(local_endpoint(Path::new("/run/thegn/pipe/thegn-x")).is_ok());
    }

    #[test]
    fn connect_flags_parse_and_plaintext_is_opt_in() {
        let a = parse(&argv(
            "--connect http://box:8484 --token-file /t --allow-plaintext-remote",
        ))
        .unwrap();
        assert_eq!(a.connect.as_deref(), Some("http://box:8484"));
        assert_eq!(a.token_file.as_deref(), Some(Path::new("/t")));
        assert!(a.allow_plaintext_remote);
        let d = parse(&argv("--connect http://box:8484")).unwrap();
        assert!(
            !d.allow_plaintext_remote,
            "plaintext to a network is never the default"
        );
        assert!(parse(&argv("--connect")).is_err());
    }

    #[test]
    fn a_non_loopback_http_origin_is_refused_by_default_with_a_message_naming_the_flag() {
        let refused = check_remote("http://100.64.0.7:8484", false).unwrap_err();
        assert!(refused.contains("--allow-plaintext-remote"), "{refused}");
        assert!(refused.contains("unencrypted"), "{refused}");
        assert!(check_remote("http://100.64.0.7:8484", true).is_ok());
        assert!(
            check_remote("http://127.0.0.1:8484", false).is_ok(),
            "an SSH forward"
        );
        assert!(check_remote("http://localhost:8484", false).is_ok());
    }

    #[test]
    fn https_is_refused_even_with_the_flag_because_there_is_no_tls() {
        let e = check_remote("https://box.example", true).unwrap_err();
        assert!(e.contains("TLS"), "{e}");
        assert!(check_remote("not a url", true).is_err());
    }

    #[test]
    fn the_token_comes_from_the_file_or_the_environment_and_is_never_empty() {
        assert_eq!(read_token(None, Some("  abc\n")).unwrap(), "abc");
        assert!(read_token(None, None).unwrap_err().contains("THEGN_TOKEN"));
        assert!(read_token(None, Some("  ")).is_err());
        assert!(read_token(Some(Path::new("/definitely/not/here")), None).is_err());
    }

    #[test]
    fn an_explicit_socket_wins() {
        assert_eq!(
            resolve_socket(Some(Path::new("/x.sock"))).unwrap(),
            PathBuf::from("/x.sock")
        );
    }
}
