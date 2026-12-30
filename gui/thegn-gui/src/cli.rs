//! Desktop command line.

use std::path::{Path, PathBuf};

/// The usage text.
pub const USAGE: &str = "usage: thegn-gui [--demo] [--profile <name>] [--socket <path> | --forwarded-socket <path>] [--session <id>] [--interactive] [--tui] [--theme <name>]\n\
                 [--connect <http[s]://host[:port]> [--token-file <path>] [--allow-plaintext-remote]]\n\
                 [--config <path>] [--option-as-meta] [--app-first] [--osc52-write]\n\
\n\
  --demo          built-in fake worktrees, sessions and scripted output (no daemon)\n\
  --profile NAME  use the isolated native client for a service profile\n\
  --socket PATH   the daemon's control socket (default: $THEGN_CONTROL_SOCKET, else the\n\
                  only $XDG_RUNTIME_DIR/thegn/*/daemon.sock)\n\
  --forwarded-socket PATH  an explicit Unix socket forwarded from another host; skips local scope matching\n\
  --connect URL   a `thegn serve` daemon over the network (https://host[:port], or\n\
                  http://host:port) instead of the socket; the token is read from --token-file or $THEGN_TOKEN\n\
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
    /// Process profile (service endpoint, credentials, and client state root).
    pub profile: Option<String>,
    /// Control socket (live mode).
    pub socket: Option<PathBuf>,
    /// Explicit Unix socket forwarded from a different host.
    pub forwarded_socket: Option<PathBuf>,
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
    /// A `thegn serve` daemon's origin (`http(s)://host[:port]`), instead of a socket.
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
            "--profile" => a.profile = Some(value(arg)?),
            "--socket" => a.socket = Some(PathBuf::from(value(arg)?)),
            "--forwarded-socket" => a.forwarded_socket = Some(PathBuf::from(value(arg)?)),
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
    if a.socket.is_some() && a.forwarded_socket.is_some() {
        return Err("use either --socket or --forwarded-socket, not both".into());
    }
    Ok(a)
}

/// Whether `--connect <origin>` may proceed. `https://` may, in a build with
/// TLS (every desktop build); the certificate is verified on connect. For
/// plaintext the only safe targets are loopback (an SSH forward, a local
/// daemon) and, when the user opts in with `--allow-plaintext-remote` (or the environment
/// variable), a trusted private network. The refusal names the flag, so the
/// user can tell a switch exists and what it costs.
pub fn check_remote(origin: &str, allow_plaintext_remote: bool) -> Result<(), String> {
    use thegn_client::platform::{NATIVE_TLS, WebOrigin};
    let parsed = WebOrigin::parse(origin).map_err(|e| format!("--connect {origin}: {e}"))?;
    if parsed.secure() {
        if NATIVE_TLS {
            return Ok(());
        }
        return Err(format!(
            "--connect {origin}: https:// needs TLS, which this build does not have; \
             use http:// over an SSH forward to a loopback address, or a private network with --allow-plaintext-remote"
        ));
    }
    if !parsed.is_loopback() && !allow_plaintext_remote {
        return Err(format!(
            "--connect {origin}: plaintext http:// to a non-loopback address is refused \
             (the token and every keystroke would cross the network unencrypted). \
             Use an https:// origin, an SSH forward to a loopback address, or on a trusted private network \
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

/// Whether `path` is a Windows named-pipe name (`\\.\pipe\thegn-…`).
#[cfg(not(target_arch = "wasm32"))]
fn is_pipe_name(path: &Path) -> bool {
    path.to_str().is_some_and(|s| s.starts_with(r"\\"))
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

/// Resolve and validate a local endpoint for an initialized process profile.
/// An explicit socket is allowed, but must still belong to this profile;
/// otherwise use its configured endpoint instead of scanning every profile.
#[cfg(not(target_arch = "wasm32"))]
pub fn resolve_profile_socket(
    profile: &ResolvedProfile,
    explicit: Option<&Path>,
) -> Result<PathBuf, String> {
    resolve_profile_socket_with(profile, explicit, std::env::var_os("THEGN_CONTROL_SOCKET"))
}

/// [`resolve_profile_socket`] with the inherited `THEGN_CONTROL_SOCKET` passed
/// in. A window opened for an explicit `--profile` passes `None`: that choice
/// outranks whatever daemon the launching shell happens to belong to.
#[cfg(not(target_arch = "wasm32"))]
pub fn resolve_profile_socket_with(
    profile: &ResolvedProfile,
    explicit: Option<&Path>,
    inherited: Option<std::ffi::OsString>,
) -> Result<PathBuf, String> {
    let state_dir = &profile.roots.state_dir;
    let configured = configured_socket(&profile.roots);
    let socket = if let Some(path) = explicit {
        path.to_path_buf()
    } else if let Some(path) = inherited.filter(|v| !v.is_empty()) {
        PathBuf::from(path)
    } else if let Some(path) = configured.filter(|path| !path.as_os_str().is_empty()) {
        path
    } else {
        discover_profile_socket(state_dir)
            .ok_or_else(|| format!("no daemon socket found for profile {}: start that profile's daemon or configure [daemon].socket", profile.name))?
    };
    // A Windows pipe name is not a filesystem path to stat; the connection in
    // `verify_profile_socket` is its existence check.
    if !is_pipe_name(&socket) && !socket.exists() {
        return Err(format!(
            "no daemon socket found for profile {} at {}: start that profile's daemon or configure [daemon].socket",
            profile.name,
            socket.display()
        ));
    }
    verify_profile_socket(&socket, state_dir, &profile.name)?;
    Ok(socket)
}

/// Explicit forwarded transports are intentionally not compared with local
/// profile state: the remote daemon's state root cannot equal this client's.
#[cfg(not(target_arch = "wasm32"))]
pub fn resolve_forwarded_socket(explicit: &Path) -> Result<PathBuf, String> {
    if !explicit.exists() {
        return Err(format!(
            "forwarded daemon socket does not exist at {}",
            explicit.display()
        ));
    }
    Ok(explicit.to_path_buf())
}

/// A daemon-hosted process receives both values as an explicit connection to
/// its owner. Treat this like a forwarded socket across sibling profile windows.
#[cfg(not(target_arch = "wasm32"))]
pub fn hosted_forwarded_socket() -> Option<PathBuf> {
    let session = std::env::var("THEGN_SESSION_ID").ok()?;
    let socket = std::env::var("THEGN_CONTROL_SOCKET").ok()?;
    (!session.is_empty() && !socket.is_empty() && Path::new(&socket).is_absolute())
        .then(|| PathBuf::from(socket))
}

/// Refuse a socket whose daemon belongs to another profile. GUI startup is a
/// frontend seam, so use the same `/daemon/scope` identity the host checks
/// before accepting a discovered local daemon.
#[cfg(not(target_arch = "wasm32"))]
fn verify_profile_socket(socket: &Path, state_dir: &Path, profile: &str) -> Result<(), String> {
    // The same endpoint the client will dial: a pipe name is a pipe, not a
    // Unix socket path.
    let endpoint = local_endpoint(socket).map_err(|error| format!("profile {profile}: {error}"))?;
    let client = thegn_client::Client::connect(endpoint).map_err(|error| {
        format!("profile {profile}: could not connect to daemon endpoint: {error}")
    })?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("profile {profile}: could not create endpoint check: {error}"))?;
    let reply = runtime.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_millis(750),
            client.call_json("GET", "/daemon/scope".into(), None),
        )
        .await
        .map_err(|_| "daemon scope check timed out".to_string())?
        .map_err(|error| format!("daemon scope check failed: {error}"))
    })?;
    let expected = state_scope_identity(state_dir);
    let actual = reply
        .get("scope")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("profile {profile}: daemon returned no state scope"))?;
    if actual != expected {
        return Err(format!(
            "profile {profile}: daemon endpoint belongs to a different state directory (expected {expected}, found {actual})"
        ));
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct ProfileRoots {
    name: String,
    base: PathBuf,
    root: PathBuf,
    state_dir: PathBuf,
    config_home: PathBuf,
}

/// All profile-scoped paths and the clean environment used to launch sibling
/// profile windows. Resolve this once, before applying profile variables.
#[derive(Clone, Debug)]
pub struct ResolvedProfile {
    name: String,
    roots: ProfileRoots,
    child_environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

impl ResolvedProfile {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn config_dir(&self) -> PathBuf {
        if self.name == "default" {
            self.roots.config_home.join("thegn")
        } else {
            self.roots.root.join("config")
        }
    }
    pub fn window_file(&self) -> PathBuf {
        self.roots.state_dir.join("gui-window.json")
    }
    pub fn session_file(&self) -> PathBuf {
        self.roots.state_dir.join("gui-session.json")
    }
    pub fn child_environment(&self) -> &[(std::ffi::OsString, std::ffi::OsString)] {
        &self.child_environment
    }
}

/// `$XDG_CONFIG_HOME` when it is set and not empty, else `~/.config`.
fn config_home_from(xdg_config_home: Option<&std::ffi::OsStr>, home: &Path) -> PathBuf {
    xdg_config_home
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"))
}

fn profile_roots(name: &str, default_state_home: &Path) -> Result<ProfileRoots, String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let current_root = std::env::var_os("THEGN_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".thegn"));
    let base = match std::env::var_os("THEGN_PROFILE") {
        Some(profile)
            if profile != "default"
                && current_root.ends_with(Path::new("profiles").join(&profile)) =>
        {
            current_root
                .parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .unwrap_or(current_root)
        }
        _ => current_root,
    };
    let root = if name == "default" {
        base.clone()
    } else {
        base.join("profiles").join(name)
    };
    let state_dir = if name == "default" {
        default_state_home.join("thegn")
    } else {
        root.join("state").join("thegn")
    };
    let config_home = config_home_from(std::env::var_os("XDG_CONFIG_HOME").as_deref(), &home);
    Ok(ProfileRoots {
        name: name.to_owned(),
        base,
        root,
        state_dir,
        config_home,
    })
}

/// Resolve and apply the canonical process-profile roots before any client
/// thread or runtime starts. Existing profile directories keep their names;
/// new names are normalized and bounded exactly as the host profile layout.
pub fn resolve_profile(cli_profile: Option<&str>) -> Result<ResolvedProfile, String> {
    let inherited_env: Vec<_> = std::env::vars_os().collect();
    let inherited = std::env::var("THEGN_PROFILE").ok();
    let raw = cli_profile
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(inherited.as_deref())
        .unwrap_or("default");
    if raw.len() > 4096 {
        return Err("profile selector exceeds its bounded length".into());
    }
    let normalized = if raw.trim().is_empty() || raw.trim().eq_ignore_ascii_case("default") {
        "default".to_owned()
    } else {
        let mut slug = String::new();
        let mut previous_dash = false;
        for c in raw.trim().chars() {
            if c.is_ascii_alphanumeric() {
                slug.push(c.to_ascii_lowercase());
                previous_dash = false;
            } else if !previous_dash {
                slug.push('-');
                previous_dash = true;
            }
        }
        let slug = slug.trim_matches('-').to_owned();
        if slug.is_empty() {
            return Err("profile selector contains no letters or numbers".into());
        }
        slug
    };
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let inherited_root = std::env::var_os("THEGN_DIR").map(PathBuf::from);
    let inherited_name = std::env::var_os("THEGN_PROFILE");
    let from_named_root = inherited_name.as_ref().is_some_and(|p| p != "default")
        && inherited_root.as_ref().is_some_and(|root| {
            inherited_name
                .as_ref()
                .is_some_and(|p| root.ends_with(Path::new("profiles").join(p)))
        });
    let default_state_home = resolve_default_state_home(
        &home,
        std::env::var_os("THEGN_DEFAULT_STATE_HOME").as_deref(),
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        from_named_root,
    );
    let preliminary = profile_roots("default", &default_state_home)?;
    let root_candidate = preliminary.base.join("profiles").join(&normalized);
    let name = if root_candidate.exists() || normalized.len() <= 32 {
        normalized
    } else {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in normalized.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        let suffix: String = (0..6)
            .rev()
            .map(|i| {
                b"0123456789abcdefghijklmnopqrstuvwxyz"[((hash / 36u64.pow(i)) % 36) as usize]
                    as char
            })
            .collect();
        format!("{}-{suffix}", &normalized[..25])
    };
    let roots = profile_roots(&name, &default_state_home)?;
    let came_from_named = std::env::var_os("THEGN_PROFILE").is_some_and(|p| p != "default");
    let child_environment = sibling_environment(
        inherited_env,
        came_from_named,
        &roots.base,
        &default_state_home,
    );
    if name != "default" {
        for path in [
            roots.base.join("profiles"),
            roots.root.clone(),
            roots.state_dir.clone(),
            roots.root.join("config"),
            roots.root.join("config/git"),
            roots.root.join("config/gh"),
            roots.root.join("gnupg"),
        ] {
            std::fs::create_dir_all(&path).map_err(|e| {
                format!(
                    "could not initialize profile directory {}: {e}",
                    path.display()
                )
            })?;
        }
        unsafe {
            if std::env::var_os("THEGN_DEFAULT_STATE_HOME").is_none() {
                let default_state = std::env::var_os("XDG_STATE_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| default_state_home.clone());
                std::env::set_var("THEGN_DEFAULT_STATE_HOME", default_state);
            }
            std::env::set_var("THEGN_DIR", &roots.root);
            std::env::set_var("XDG_STATE_HOME", roots.root.join("state"));
            std::env::set_var("THEGN_PROFILE", &name);
            std::env::set_var("GIT_CONFIG_GLOBAL", roots.root.join("config/git/config"));
            std::env::set_var("GH_CONFIG_DIR", roots.root.join("config/gh"));
            std::env::set_var("GNUPGHOME", roots.root.join("gnupg"));
            std::env::remove_var("GIT_SSH_COMMAND");
            for key in [
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "AWS_ACCESS_KEY_ID",
                "AWS_SESSION_TOKEN",
                "AWS_SECRET_ACCESS_KEY",
                "GOOGLE_APPLICATION_CREDENTIALS",
                "AZURE_CLIENT_SECRET",
                "NPM_TOKEN",
                "NODE_AUTH_TOKEN",
                "CARGO_REGISTRY_TOKEN",
                "DOCKER_AUTH_CONFIG",
            ] {
                std::env::remove_var(key);
            }
            let credential_names: Vec<_> = std::env::vars_os()
                .filter_map(|(name, _)| name.into_string().ok())
                .filter(|name| credential_shaped(name))
                .collect();
            for name in credential_names {
                std::env::remove_var(name);
            }
        }
    } else {
        let inherited_state = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
        let inherited_root = std::env::var_os("THEGN_DIR").map(PathBuf::from);
        let was_profiled_state = inherited_root
            .as_ref()
            .is_some_and(|root| inherited_state.as_ref() == Some(&root.join("state")));
        let was_named_profile = std::env::var_os("THEGN_PROFILE").is_some();
        unsafe {
            std::env::set_var("THEGN_DIR", &roots.base);
            std::env::remove_var("THEGN_PROFILE");
            if was_profiled_state {
                std::env::set_var("XDG_STATE_HOME", &default_state_home);
            }
            if was_named_profile {
                for key in [
                    "GIT_CONFIG_GLOBAL",
                    "GIT_SSH_COMMAND",
                    "GH_CONFIG_DIR",
                    "GNUPGHOME",
                ] {
                    std::env::remove_var(key);
                }
            }
        }
    }
    Ok(ResolvedProfile {
        name,
        roots,
        child_environment,
    })
}

fn resolve_default_state_home(
    home: &Path,
    explicit_default: Option<&std::ffi::OsStr>,
    inherited_xdg: Option<&std::ffi::OsStr>,
    from_named_root: bool,
) -> PathBuf {
    // An empty value is "unset" (as XDG says): it must not name the working
    // directory.
    explicit_default
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            (!from_named_root)
                .then(|| inherited_xdg.filter(|s| !s.is_empty()).map(PathBuf::from))
                .flatten()
        })
        .unwrap_or_else(|| home.join(".local/state"))
}

fn sibling_environment(
    mut environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    came_from_named: bool,
    base: &Path,
    default_state_home: &Path,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    environment.retain(|(key, _)| {
        let Some(name) = key.to_str() else {
            return false;
        };
        !matches!(
            name,
            "THEGN_PROFILE"
                | "THEGN_CONTROL_SOCKET"
                | "THEGN_SESSION_ID"
                | "THEGN_TOKEN"
                | "THEGN_GUI_PROFILE_READY_FILE"
                | "SSH_AUTH_SOCK"
                | "GPG_AGENT_INFO"
        ) && !credential_shaped(name)
    });
    if came_from_named {
        environment.retain(|(key, _)| {
            !matches!(
                key.to_str(),
                Some(
                    "THEGN_DIR"
                        | "XDG_STATE_HOME"
                        | "GIT_CONFIG_GLOBAL"
                        | "GIT_SSH_COMMAND"
                        | "GH_CONFIG_DIR"
                        | "GNUPGHOME"
                )
            )
        });
        environment.push(("THEGN_DIR".into(), base.as_os_str().to_owned()));
        environment.push((
            "XDG_STATE_HOME".into(),
            default_state_home.as_os_str().to_owned(),
        ));
    }
    if !environment
        .iter()
        .any(|(key, _)| key == "THEGN_DEFAULT_STATE_HOME")
    {
        environment.push((
            "THEGN_DEFAULT_STATE_HOME".into(),
            default_state_home.as_os_str().to_owned(),
        ));
    }
    environment
}

fn credential_shaped(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    !upper.starts_with("THEGN_")
        && (matches!(
            upper.as_str(),
            "SSH_AUTH_SOCK"
                | "GPG_AGENT_INFO"
                | "GOOGLE_APPLICATION_CREDENTIALS"
                | "AWS_ACCESS_KEY_ID"
                | "AWS_SESSION_TOKEN"
                | "AWS_SECRET_ACCESS_KEY"
                | "AZURE_CLIENT_SECRET"
                | "NPM_TOKEN"
                | "NODE_AUTH_TOKEN"
                | "CARGO_REGISTRY_TOKEN"
                | "DOCKER_AUTH_CONFIG"
        ) || [
            "_API_KEY",
            "_TOKEN",
            "_SECRET",
            "_PASSWORD",
            "_ACCESS_KEY",
            "_KEY",
            "_AUTH",
            "_CREDENTIAL",
            "_CREDENTIALS",
            "_PASSPHRASE",
        ]
        .iter()
        .any(|suffix| upper.ends_with(suffix))
            || (upper.starts_with("CARGO_REGISTRIES_") && upper.ends_with("_TOKEN")))
}

fn configured_socket(roots: &ProfileRoots) -> Option<PathBuf> {
    let base = roots.config_home.join("thegn/config.toml");
    let overlay = roots
        .config_home
        .join("thegn/profiles")
        .join(&roots.name)
        .join("config.toml");
    let files = if roots.name == "default" {
        vec![base]
    } else {
        vec![base, overlay]
    };
    files
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .filter_map(|raw| raw.parse::<toml::Value>().ok())
        .filter_map(|value| {
            value
                .get("daemon")
                .and_then(|d| d.get("socket"))
                .and_then(toml::Value::as_str)
                .map(PathBuf::from)
        })
        .next_back()
}

fn discover_profile_socket(state_dir: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    let scope = state_scope_identity(state_dir);
    let endpoint = &scope[3..35];
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        let root = PathBuf::from(runtime).join("thegn");
        candidates.push(root.join(endpoint).join("daemon.sock"));
    }
    #[cfg(target_os = "linux")]
    {
        let uid = unsafe { libc::geteuid() };
        candidates.push(PathBuf::from(format!(
            "/run/user/{uid}/thegn-{endpoint}.sock"
        )));
        candidates.push(PathBuf::from(format!(
            "/tmp/thegn-{uid}-{endpoint}/daemon.sock"
        )));
    }
    // The host relocates overlong or unset-runtime endpoints below a private
    // temporary directory. Probe the host's namespace and authenticate every
    // candidate with /daemon/scope before returning it.
    let tempdir = std::env::var_os("TMPDIR").map(PathBuf::from);
    #[cfg(unix)]
    if let Ok(uid) = std::fs::metadata(state_dir).map(|meta| {
        use std::os::unix::fs::MetadataExt;
        meta.uid()
    }) {
        let locator = state_dir.join("run/tmp-fallback-dir");
        let name = std::fs::symlink_metadata(&locator)
            .ok()
            .filter(|meta| meta.file_type().is_file() && meta.len() <= 128)
            .and_then(|_| {
                use std::io::Read;
                let file = std::fs::File::open(&locator).ok()?;
                let mut name = String::new();
                file.take(129).read_to_string(&mut name).ok()?;
                (name.len() <= 128).then_some(name)
            });
        if let Some(name) = name {
            let name = name.trim();
            let prefix = format!("thegn-{uid}-{endpoint}-");
            if name.starts_with(&prefix)
                && name.len() == prefix.len() + 32
                && name[prefix.len()..]
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                candidates.push(PathBuf::from("/tmp").join(name).join("daemon.sock"));
            }
        }
    }
    if let Some(tempdir) = &tempdir {
        candidates.push(tempdir.join(format!("thegn-{endpoint}.sock")));
    }
    // Pick by existence only. The caller authenticates the one it chose with
    // `/daemon/scope`; dialling every candidate here (up to five, each with a
    // timeout) put seconds of blocking I/O ahead of the first frame.
    candidates
        .into_iter()
        .find(|p| std::fs::symlink_metadata(p).is_ok())
}

fn state_scope_identity(state_dir: &Path) -> String {
    use sha2::Digest;
    let mut digest = sha2::Sha256::new();
    digest.update(b"thegn/daemon-scope/v1\0");
    digest.update(state_dir.as_os_str().as_encoded_bytes());
    format!(
        "v1-{}",
        digest
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

/// The startup child writes this marker only after profile resolution and the
/// daemon scope probe succeed. The parent removes it after observing readiness.
#[cfg(not(target_arch = "wasm32"))]
pub const PROFILE_READY_FILE_ENV: &str = "THEGN_GUI_PROFILE_READY_FILE";

#[cfg(not(target_arch = "wasm32"))]
pub fn signal_profile_ready() -> Result<(), String> {
    let Some(path) = std::env::var_os(PROFILE_READY_FILE_ENV) else {
        return Ok(());
    };
    std::fs::write(&path, b"ready")
        .map_err(|error| format!("could not signal profile startup readiness: {error}"))
}

/// Build the profile picker model on the native shell side. The app state
/// machine receives only IDs and never inspects process environment or disk.
pub fn profile_picker_model(profile: &ResolvedProfile) -> (String, Vec<crate::actions::UiAction>) {
    let config_profiles = Some(profile.roots.config_home.join("thegn/profiles"));
    let names = profile_names(
        Some(profile.roots.base.as_path()),
        config_profiles.as_deref(),
    );
    (
        profile.name.clone(),
        names
            .into_iter()
            .map(crate::actions::UiAction::SwitchProfileTo)
            .collect(),
    )
}

fn profile_names(
    base: Option<&Path>,
    config_profiles: Option<&Path>,
) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::from(["default".to_owned()]);
    if let Some(base) = base
        && let Ok(entries) = std::fs::read_dir(base.join("profiles"))
    {
        names.extend(entries.flatten().filter_map(|entry| {
            entry
                .file_type()
                .ok()
                .filter(|kind| kind.is_dir())
                .and_then(|_| entry.file_name().into_string().ok())
        }));
    }
    if let Some(path) = config_profiles
        && let Ok(entries) = std::fs::read_dir(path)
    {
        names.extend(entries.flatten().filter_map(|entry| {
            (entry.path().join("config.toml").is_file())
                .then(|| entry.file_name().into_string().ok())
                .flatten()
        }));
    }
    if let Some(config_profiles) = config_profiles
        && let Some(config_root) = config_profiles.parent()
        && let Ok(raw) = std::fs::read_to_string(config_root.join("config.toml"))
        && let Ok(config) = raw.parse::<toml::Value>()
        && let Some(profiles) = config.get("profiles").and_then(toml::Value::as_table)
    {
        names.extend(profiles.keys().filter(|name| !name.is_empty()).cloned());
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn profile_picker_includes_default_storage_profiles_and_config_only_profiles() {
        let root =
            std::env::temp_dir().join(format!("thegn-gui-profile-picker-{}", std::process::id()));
        let storage = root.join("thegn/profiles/storage-only");
        let config = root.join("config/thegn/profiles/config-only");
        std::fs::create_dir_all(&storage).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("config.toml"), "[daemon]\nenabled = true\n").unwrap();
        std::fs::write(
            root.join("config/thegn/config.toml"),
            "[profiles.declared-only]\ndefault_mode = \"emacs\"\n",
        )
        .unwrap();
        let names = profile_names(
            Some(&root.join("thegn")),
            Some(&root.join("config/thegn/profiles")),
        );
        assert!(names.contains("default"));
        assert!(names.contains("storage-only"));
        assert!(names.contains("config-only"));
        assert!(names.contains("declared-only"));
        let roots = ProfileRoots {
            name: "default".into(),
            base: root.join("thegn"),
            root: root.join("thegn"),
            state_dir: root.join("state/thegn"),
            config_home: root.join("config"),
        };
        let context = ResolvedProfile {
            name: "default".into(),
            roots,
            child_environment: Vec::new(),
        };
        let (selected, actions) = profile_picker_model(&context);
        assert_eq!(selected, "default");
        let listed: std::collections::BTreeSet<_> = actions
            .into_iter()
            .map(|action| match action {
                crate::actions::UiAction::SwitchProfileTo(name) => name,
                other => panic!("unexpected profile picker action: {other:?}"),
            })
            .collect();
        assert!(listed.contains("default"));
        assert!(listed.contains("storage-only"));
        assert!(listed.contains("config-only"));
        assert!(listed.contains("declared-only"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn socket_modes_are_mutually_exclusive() {
        assert!(parse(&argv("--socket local.sock --forwarded-socket remote.sock")).is_err());
    }

    #[test]
    fn sibling_environment_drops_source_session_and_credentials() {
        let env = vec![
            ("THEGN_DIR".into(), "/state/profiles/a".into()),
            ("THEGN_PROFILE".into(), "a".into()),
            ("THEGN_CONTROL_SOCKET".into(), "/tmp/forward.sock".into()),
            ("THEGN_SESSION_ID".into(), "source-session".into()),
            ("THEGN_TOKEN".into(), "source-token".into()),
            ("GITHUB_TOKEN".into(), "source-credential".into()),
            ("PATH".into(), "/bin".into()),
        ];
        let sibling =
            sibling_environment(env, true, Path::new("/state"), Path::new("/default-state"));
        for key in [
            "THEGN_PROFILE",
            "THEGN_CONTROL_SOCKET",
            "THEGN_SESSION_ID",
            "THEGN_TOKEN",
            "GITHUB_TOKEN",
        ] {
            assert!(!sibling.iter().any(|(name, _)| name == key), "{key} leaked");
        }
        assert!(
            sibling
                .iter()
                .any(|(name, value)| name == "THEGN_DIR" && value == "/state")
        );
        assert!(
            sibling
                .iter()
                .any(|(name, value)| name == "PATH" && value == "/bin")
        );
    }

    #[test]
    fn a_named_parent_keeps_its_custom_default_state_root_for_the_default_child() {
        let home = Path::new("/home/tester");
        let custom_default = Path::new("/mnt/private-state");
        let named_profile_state = Path::new("/srv/thegn/profiles/work/state");
        let resolved = resolve_default_state_home(
            home,
            Some(custom_default.as_os_str()),
            Some(named_profile_state.as_os_str()),
            true,
        );
        assert_eq!(resolved, custom_default);
        let default_state_dir = resolved.join("thegn");
        assert_eq!(
            default_state_dir.join("gui-session.json"),
            Path::new("/mnt/private-state/thegn/gui-session.json")
        );
        let child = sibling_environment(
            vec![
                ("THEGN_DIR".into(), "/srv/thegn/profiles/work".into()),
                ("THEGN_PROFILE".into(), "work".into()),
                (
                    "XDG_STATE_HOME".into(),
                    named_profile_state.as_os_str().to_owned(),
                ),
                (
                    "THEGN_DEFAULT_STATE_HOME".into(),
                    custom_default.as_os_str().to_owned(),
                ),
            ],
            true,
            Path::new("/srv/thegn"),
            &resolved,
        );
        let value = |key: &str| {
            child
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| PathBuf::from(value))
        };
        assert_eq!(value("THEGN_DIR").as_deref(), Some(Path::new("/srv/thegn")));
        assert_eq!(value("XDG_STATE_HOME").as_deref(), Some(custom_default));
        assert_eq!(
            value("THEGN_DEFAULT_STATE_HOME").as_deref(),
            Some(custom_default)
        );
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
    fn xdg_config_and_state_are_kept_in_their_respective_roots() {
        use std::ffi::OsStr;
        let home = Path::new("/home/tester");
        assert_eq!(
            config_home_from(Some(OsStr::new("/tmp/config")), home),
            PathBuf::from("/tmp/config")
        );
        assert_eq!(
            resolve_default_state_home(home, None, Some(OsStr::new("/tmp/state")), false),
            PathBuf::from("/tmp/state")
        );
    }

    #[test]
    fn empty_xdg_values_fall_back_to_home_conventions() {
        use std::ffi::OsStr;
        let home = Path::new("/home/tester");
        assert_eq!(
            config_home_from(Some(OsStr::new("")), home),
            PathBuf::from("/home/tester/.config")
        );
        assert_eq!(
            config_home_from(None, home),
            PathBuf::from("/home/tester/.config")
        );
        assert_eq!(
            resolve_default_state_home(home, None, Some(OsStr::new("")), false),
            PathBuf::from("/home/tester/.local/state")
        );
        assert_eq!(
            resolve_default_state_home(home, Some(OsStr::new("")), None, false),
            PathBuf::from("/home/tester/.local/state")
        );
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
                refused
                    .as_ref()
                    .is_err_and(|why| why.contains("refusing pipe endpoint")),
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
    fn an_https_origin_needs_a_build_with_tls_not_the_plaintext_flag() {
        let a = parse(&argv("--connect https://host")).unwrap();
        assert_eq!(a.connect.as_deref(), Some("https://host"));
        assert!(!a.allow_plaintext_remote);
        // Cargo.toml enables TLS on every native target but these two. Keyed on
        // the target, not on `NATIVE_TLS`, so a desktop build that lost the
        // feature fails here.
        let tls_free = cfg!(any(target_os = "ios", target_os = "android"));
        for origin in ["https://host", "https://box.example:8443", "wss://host"] {
            if tls_free {
                for allow_plaintext in [false, true] {
                    let refused = check_remote(origin, allow_plaintext).unwrap_err();
                    assert!(refused.contains("needs TLS"), "{refused}");
                }
            } else {
                assert_eq!(check_remote(origin, false), Ok(()));
            }
        }
        assert!(check_remote("https://host/path", false).is_err());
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
