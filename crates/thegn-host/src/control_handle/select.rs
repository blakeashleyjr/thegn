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
//! 1. an explicit remote selection (see [`resolve_connect`]): the frontend is a
//!    thin client of that daemon, with its token. Nothing in the frontend
//!    branches on "remote" after this point; it is another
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
//!
//! The remote selection itself is parsed once ([`resolve_connect`]), first match
//! wins:
//!
//! 1. `--connect <origin|peer:NAME>`;
//! 2. `THEGN_CONNECT` (same grammar);
//! 3. the legacy alias `THEGN_CONTROL_ADDR` + `THEGN_CONTROL_TOKEN` (a TCP
//!    socket address with its bearer token).
//!
//! An origin (`http(s)://host[:port]` or `host:port`) takes its token from
//! `THEGN_CONNECT_TOKEN` / `THEGN_CONNECT_TOKEN_FILE`. `peer:NAME` names a
//! direct Iroh profile saved by `thegn pair direct redeem NAME`, which carries
//! its own endpoint and token reference. The terminal UI resolves this once per
//! process and both its panes and its view stream read that one answer, so
//! they can never talk to different services.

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
    /// The parsed remote selection ([`resolve_connect`]), if any.
    pub remote: Option<ControlAddr>,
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

/// The raw remote-selection inputs, read by the caller from the flag and the
/// environment. Credentials are read lazily by [`resolve_connect`]'s callers.
#[derive(Debug, Clone, Default)]
pub(crate) struct ConnectInputs {
    /// The `--connect` flag.
    pub connect_flag: Option<String>,
    /// `THEGN_CONNECT`.
    pub connect_env: Option<String>,
    /// The `THEGN_CONTROL_ADDR` + `THEGN_CONTROL_TOKEN` alias, when both are set.
    pub alias: Option<ControlAddr>,
}

/// Which remote the inputs name, before any credential is read.
#[derive(Debug, Clone)]
pub(crate) enum ConnectTarget {
    /// An origin or socket address that takes the `THEGN_CONNECT_TOKEN` token.
    Origin(String),
    /// `peer:NAME`: a saved direct Iroh profile.
    Peer(String),
    /// The legacy `THEGN_CONTROL_ADDR` alias, already complete.
    Alias(ControlAddr),
}

/// The prefix that selects a saved direct peer profile.
pub(crate) const PEER_PREFIX: &str = "peer:";

/// Which remote, if any, the inputs select. Pure: no credential is read.
pub(crate) fn connect_target(inputs: &ConnectInputs) -> Result<Option<ConnectTarget>, SelectError> {
    let chosen = [&inputs.connect_flag, &inputs.connect_env]
        .into_iter()
        .flatten()
        .map(|origin| origin.trim())
        .find(|origin| !origin.is_empty());
    let Some(chosen) = chosen else {
        return Ok(inputs.alias.clone().map(ConnectTarget::Alias));
    };
    match chosen.strip_prefix(PEER_PREFIX) {
        Some(name) if is_peer_name(name) => Ok(Some(ConnectTarget::Peer(name.to_owned()))),
        Some(name) => Err(SelectError::BadPeer(name.to_owned())),
        None => Ok(Some(ConnectTarget::Origin(chosen.to_owned()))),
    }
}

/// Resolve the remote selection to one address. `token` is asked only for an
/// origin; `peer` only for `peer:NAME` (it reads the saved profile and its
/// credential, so the caller runs this off the UI loop).
pub(crate) fn resolve_connect(
    inputs: &ConnectInputs,
    token: impl FnOnce() -> Option<String>,
    peer: impl FnOnce(&str) -> Result<ControlAddr, SelectError>,
) -> Result<Option<ControlAddr>, SelectError> {
    match connect_target(inputs)? {
        None => Ok(None),
        Some(ConnectTarget::Alias(addr)) => Ok(Some(addr)),
        Some(ConnectTarget::Peer(name)) => peer(&name).map(Some),
        Some(ConnectTarget::Origin(origin)) => {
            let token = token()
                .as_deref()
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .map(str::to_owned)
                .ok_or(SelectError::MissingToken)?;
            remote_addr(&origin, &token).map(Some)
        }
    }
}

/// A profile name as `thegn pair direct redeem` accepts it.
pub(crate) fn is_peer_name(name: &str) -> bool {
    crate::cmd::pair::is_valid_profile_name(name)
}

/// Why no transport could be chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SelectError {
    /// A remote origin was given without a credential.
    MissingToken,
    /// The origin is not `http(s)://host[:port]` or `host:port`.
    BadOrigin(String),
    /// `peer:NAME` with a name no profile can have.
    BadPeer(String),
    /// `peer:NAME` could not be turned into an address: no such profile, a
    /// profile whose token reference is not keyring- or file-backed, or a
    /// credential that does not resolve.
    Peer { name: String, reason: String },
    /// `peer:NAME` in a build without the Iroh transport.
    PeerUnsupported(String),
    /// A command-line caller found no running service, and must not make one.
    NoService,
    /// `THEGN_CONNECT_TOKEN_FILE` names a file that could not be read. Carries
    /// the path and a value-free reason, never the file's contents.
    TokenFile { path: String, reason: String },
}

impl std::fmt::Display for SelectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingToken => f.write_str(
                "a remote origin needs a token: set THEGN_CONNECT_TOKEN or point THEGN_CONNECT_TOKEN_FILE at one",
            ),
            Self::BadOrigin(origin) => write!(
                f,
                "cannot connect to {origin:?}: expected http://host:port, https://host, host:port or peer:NAME"
            ),
            Self::BadPeer(name) => write!(
                f,
                "cannot connect to peer {name:?}: a peer name is 1–64 ASCII letters, digits, '-' or '_' (see `thegn pair direct redeem`)"
            ),
            Self::Peer { name, reason } => write!(
                f,
                "cannot connect to peer {name:?}: {reason} (re-pair with `thegn pair direct redeem {name}`)"
            ),
            Self::PeerUnsupported(name) => write!(
                f,
                "cannot connect to peer {name:?}: this thegn was built without the Iroh transport (build with `--features iroh`)"
            ),
            Self::TokenFile { path, reason } => write!(
                f,
                "cannot read the remote token from THEGN_CONNECT_TOKEN_FILE ({path}): {reason}"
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
    if let Some(remote) = &inputs.remote {
        return Ok(TransportChoice::Remote(remote.clone()));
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
