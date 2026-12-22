//! Which transport a frontend gets. Pure: config and flags in, a decision out.
//!
//! The caller kind matters as much as the config. **Only the terminal UI hosts
//! a service in its own process.** A command-line invocation (`thegn views
//! tail`, `thegn sessions list`) that built an in-process service would get a
//! private, empty one: it would report "no sessions" while the UI that launched
//! it had ten. So a CLI caller is a client or it fails, and never starts or
//! hosts anything.
//!
//! Precedence, first match wins:
//!
//! 1. an explicit remote origin (`--connect <origin>`, else `THEGN_CONNECT`):
//!    the frontend is a thin client of that daemon, with its token. Nothing in
//!    the frontend branches on "remote" after this point; it is another
//!    [`ControlHandle`](super::ControlHandle) over the same calls.
//! 2. **a command-line caller** ([`Caller::Cli`]): the live service the caller
//!    found (the socket `THEGN_CONTROL_SOCKET` names, else the daemon's) —
//!    [`TransportChoice::Existing`] — or [`SelectError::NoService`], which names
//!    the fix. Never a daemon it starts, never an in-process host.
//! 3. **the terminal UI** ([`Caller::Tui`]): with `[daemon] enabled = false`, the
//!    service hosted in this process; otherwise the local daemon on its unix
//!    socket (found or started by the existing `ensure_daemon`).
//!
//! A remote origin wins over everything because it is an explicit request for
//! this invocation, while the config key describes the machine's default. A
//! token without an origin is ignored rather than guessed at.

use thegn_svc::control::client::ControlAddr;

/// Who is asking, which decides whether a service may be hosted or started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Caller {
    /// A command-line verb. May only use a service that is already running.
    /// The default, so a caller that forgets to say gets the safe behaviour.
    #[default]
    Cli,
    /// The terminal UI: the one process that may host the service itself or
    /// start the daemon.
    Tui,
}

/// What the selection saw. Built by the caller from the ambient environment, so
/// the decision itself touches none of it.
#[derive(Debug, Clone, Default)]
pub(crate) struct SelectInputs {
    pub caller: Caller,
    /// `[daemon] enabled`.
    pub daemon_enabled: bool,
    /// The `--connect` flag.
    pub connect_flag: Option<String>,
    /// `THEGN_CONNECT`.
    pub connect_env: Option<String>,
    /// The credential for a remote origin, already read from wherever it lives
    /// (a flag is a poor place for a secret; the caller reads an env var or a
    /// file).
    pub token: Option<String>,
    /// A service this caller already found alive and verified: the socket
    /// `THEGN_CONTROL_SOCKET` names, else the local daemon's. Only a
    /// [`Caller::Cli`] consults it.
    pub live_service: Option<ControlAddr>,
}

/// The decision.
#[derive(Debug, Clone)]
pub(crate) enum TransportChoice {
    /// Host the service in this process (the terminal UI only).
    InProcess,
    /// The daemon on the local unix socket, found or started by
    /// `daemon::client::ensure_daemon` (the terminal UI only).
    LocalDaemon,
    /// A remote daemon.
    Remote(ControlAddr),
    /// A service that is already running, reached at this address; nothing is
    /// started or hosted for it (a command-line caller).
    Existing(ControlAddr),
}

/// Why no transport could be chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SelectError {
    /// A remote origin was given without a credential.
    MissingToken,
    /// The origin is not `http(s)://host[:port]` or `host:port`.
    BadOrigin(String),
    /// A command-line caller found no running service, and must not make one.
    NoService,
}

impl std::fmt::Display for SelectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingToken => f.write_str(
                "a remote origin needs a token: set THEGN_CONNECT_TOKEN or point THEGN_CONNECT_TOKEN_FILE at one",
            ),
            Self::BadOrigin(origin) => write!(
                f,
                "cannot connect to {origin:?}: expected http://host:port, https://host or host:port"
            ),
            Self::NoService => f.write_str(
                "no thegn service is running to talk to — start the pane daemon with `thegn serve` \
                 (or enable `[daemon]` in config so the terminal UI keeps one warm), or run this \
                 from a pane inside the terminal UI",
            ),
        }
    }
}

impl std::error::Error for SelectError {}

/// Decide the transport. See the module docs for the precedence.
pub(crate) fn select_transport(inputs: &SelectInputs) -> Result<TransportChoice, SelectError> {
    let origin = [&inputs.connect_flag, &inputs.connect_env]
        .into_iter()
        .flatten()
        .map(|origin| origin.trim())
        .find(|origin| !origin.is_empty());
    if let Some(origin) = origin {
        let token = inputs
            .token
            .as_deref()
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or(SelectError::MissingToken)?;
        return remote_addr(origin, token).map(TransportChoice::Remote);
    }
    match inputs.caller {
        Caller::Cli => inputs
            .live_service
            .clone()
            .map(TransportChoice::Existing)
            .ok_or(SelectError::NoService),
        Caller::Tui if inputs.daemon_enabled => Ok(TransportChoice::LocalDaemon),
        Caller::Tui => Ok(TransportChoice::InProcess),
    }
}

/// A client-facing HTTP(S) origin, or a plain `host:port` socket address.
fn remote_addr(origin: &str, token: &str) -> Result<ControlAddr, SelectError> {
    let bad = || SelectError::BadOrigin(origin.to_owned());
    if let Some((scheme, rest)) = origin.split_once("://") {
        let authority = rest.trim_end_matches('/');
        if !matches!(scheme, "http" | "https") || !is_authority(authority) {
            return Err(bad());
        }
        return Ok(ControlAddr::HttpOrigin {
            origin: format!("{scheme}://{authority}"),
            token: token.to_owned(),
        });
    }
    if !is_authority(origin) || !origin.contains(':') {
        return Err(bad());
    }
    Ok(ControlAddr::Tcp {
        addr: origin.to_owned(),
        token: token.to_owned(),
    })
}

/// `host` or `host:port`, with no path, query, credentials or whitespace.
fn is_authority(text: &str) -> bool {
    !text.is_empty()
        && !text.contains(['/', '?', '#', '@', ' ', '\t'])
        && !text.starts_with(':')
        && !text.ends_with(':')
}

#[cfg(test)]
#[path = "select_tests.rs"]
mod tests;
