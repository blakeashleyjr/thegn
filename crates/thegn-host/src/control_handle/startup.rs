//! How a frontend obtains its [`ControlHandle`]: the terminal UI at launch
//! ([`open_for_tui`]) and a command-line verb ([`open_for_cli`]).
//!
//! The two differ in one way that matters: the UI may host the service in its
//! own process or start the daemon; a CLI verb may only talk to a service that
//! is already running (see `select`).
//!
//! The decision is the pure [`select_transport`]; this module only carries it
//! out, so the compositor holds a handle and never asks which transport is
//! behind it:
//!
//! - `[daemon] enabled = true` — the local daemon on its unix socket, found or
//!   started by the same `ensure_daemon` the panes use;
//! - `[daemon] enabled = false` — the service hosted in this process, seeded by
//!   [`crate::daemon::tui_seed`] (its own database connection, opened off the
//!   loop);
//! - `--connect <origin>` or `THEGN_CONNECT` — a remote daemon with the scoped
//!   token from `THEGN_CONNECT_TOKEN` or `THEGN_CONNECT_TOKEN_FILE`; a
//!   command-line verb honours `THEGN_CONNECT` too, through the same resolver;
//! - `--connect peer:NAME` — the saved direct Iroh peer `NAME`;
//! - `THEGN_CONTROL_ADDR` + `THEGN_CONTROL_TOKEN` — the legacy TCP alias.
//!
//! **Async and off the loop.** Both branches do blocking work (a daemon probe or
//! spawn, a database open). The caller runs [`open_for_tui`] on the runtime, not
//! on the UI thread, and the first frame never waits for it.

use std::sync::Arc;

use thegn_core::config::Config;
use thegn_core::secretref::{BareAs, SecretRef};
use thegn_svc::control::client::{ControlAddr, ControlClient};
use thegn_ui_core::Waker;

use crate::secret::SecretResolveFailure;

use super::{
    Caller, ConnectInputs, ControlHandle, HandleError, HandleResult, NoWake, SelectError,
    SelectInputs, TransportChoice, resolve_connect, select_transport,
};

/// The remote selection this process resolved at startup, shared by the panes
/// ([`crate::cmd::session::selected_control_addr`]) and the view stream
/// ([`open_for_tui`]). Unset in processes that never installed one (CLI verbs,
/// tests), which then read the environment as before.
static CONNECT_SELECTION: std::sync::OnceLock<Option<ControlAddr>> = std::sync::OnceLock::new();

/// Resolve the remote selection from `--connect` and the environment, and keep
/// it for the life of the process. Blocking (a token file, a saved peer
/// profile, a keyring lookup): the compositor calls it before the terminal
/// enters the alternate screen, so a refusal is a plain error on the user's
/// terminal and no pane or view ever starts against the wrong service.
pub(crate) fn install_connect_selection(connect_flag: Option<&str>) -> Result<(), SelectError> {
    let selection = resolve_ambient_connect(connect_flag)?;
    // A second install (never expected) keeps the first answer: panes that
    // already started used it.
    if CONNECT_SELECTION.set(selection).is_err() {
        tracing::debug!(target: "thegn::startup", "remote selection already installed; keeping the first");
    }
    Ok(())
}

/// The selection [`install_connect_selection`] kept: `None` when nothing was
/// installed, `Some(None)` for "installed, and it is local".
pub(crate) fn installed_connect_selection() -> Option<Option<ControlAddr>> {
    CONNECT_SELECTION.get().cloned()
}

/// The raw selection inputs from `connect_flag` and the process environment.
pub(crate) fn ambient_connect_inputs(connect_flag: Option<&str>) -> ConnectInputs {
    ConnectInputs {
        connect_flag: connect_flag.map(str::to_owned),
        connect_env: std::env::var("THEGN_CONNECT").ok(),
        alias: crate::cmd::session::env_control_addr(&|key| std::env::var(key).ok()),
    }
}

/// [`resolve_connect`] over the ambient inputs, with the production credential
/// readers. Blocking.
pub(crate) fn resolve_ambient_connect(
    connect_flag: Option<&str>,
) -> Result<Option<ControlAddr>, SelectError> {
    let mut token_error = None;
    let resolved = resolve_connect(
        &ambient_connect_inputs(connect_flag),
        || {
            read_connect_token(
                std::env::var("THEGN_CONNECT_TOKEN").ok(),
                std::env::var_os("THEGN_CONNECT_TOKEN_FILE"),
            )
            .unwrap_or_else(|error| {
                token_error = Some(error);
                None
            })
        },
        resolve_peer,
    );
    // An unreadable token file reaches `resolve_connect` as "no token"; report
    // the file, not a request to set the variable the user already set.
    match (resolved, token_error) {
        (Err(SelectError::MissingToken), Some(error)) => Err(error),
        (resolved, _) => resolved,
    }
}

/// The token for an origin: a non-blank `THEGN_CONNECT_TOKEN`, else the file
/// `THEGN_CONNECT_TOKEN_FILE` names. A file that is set but unreadable is an
/// error naming its path. Blocking (reads the file).
fn read_connect_token(
    env_token: Option<String>,
    token_file: Option<std::ffi::OsString>,
) -> Result<Option<String>, SelectError> {
    if let Some(token) = env_token.filter(|token| !token.trim().is_empty()) {
        return Ok(Some(token));
    }
    let Some(path) = token_file.filter(|path| !path.is_empty()) else {
        return Ok(None);
    };
    let path = std::path::PathBuf::from(path).display().to_string();
    let reference = SecretRef::parse(&format!("file:{path}"), BareAs::Literal);
    match crate::secret::resolve_ref_for_outcome(&reference, "connect") {
        Ok(Some(token)) => Ok(Some(token)),
        Ok(None) | Err(SecretResolveFailure::Missing) => Err(SelectError::TokenFile {
            path,
            reason: "the file does not exist or is empty".to_owned(),
        }),
        Err(failure) => Err(SelectError::TokenFile {
            path,
            reason: failure.to_string(),
        }),
    }
}

/// `peer:NAME` → the saved direct profile's Iroh address. Blocking.
#[cfg(feature = "iroh")]
pub(crate) fn resolve_peer(name: &str) -> Result<ControlAddr, SelectError> {
    crate::cmd::pair::peer_control_addr(name).map_err(|error| SelectError::Peer {
        name: name.to_owned(),
        reason: format!("{error:#}"),
    })
}

/// `peer:NAME` needs the Iroh transport, which this build lacks.
#[cfg(not(feature = "iroh"))]
pub(crate) fn resolve_peer(name: &str) -> Result<ControlAddr, SelectError> {
    Err(SelectError::PeerUnsupported(name.to_owned()))
}

/// The handle for the transport `cfg` selects. `waker` is pulsed by every
/// stream opened from the handle, when a frame is queued for the UI loop.
///
/// The remote selection is the one [`install_connect_selection`] kept, so the
/// view stream reaches the same service as the panes. A process that installed
/// none resolves `connect_flag` and the environment here, off the loop.
pub(crate) async fn open_for_tui(
    cfg: &Config,
    waker: Arc<dyn Waker>,
    connect_flag: Option<&str>,
) -> HandleResult<ControlHandle> {
    let remote = match installed_connect_selection() {
        Some(selection) => selection,
        None => {
            let flag = connect_flag.map(str::to_owned);
            tokio::task::spawn_blocking(move || resolve_ambient_connect(flag.as_deref()))
                .await
                .map_err(|error| HandleError::Transport(error.into()))?
                .map_err(|error| HandleError::Transport(error.into()))?
        }
    };
    open_for_tui_with_inputs(cfg, waker, remote).await
}

/// Testable production selection path with the remote selection resolved by
/// the caller. Its token stays scoped to the selected remote transport.
pub(crate) async fn open_for_tui_with_inputs(
    cfg: &Config,
    waker: Arc<dyn Waker>,
    remote: Option<ControlAddr>,
) -> HandleResult<ControlHandle> {
    let choice = select_transport(&tui_inputs(cfg, remote))
        .map_err(|error| HandleError::Transport(error.into()))?;
    // Keep the production TUI entry point on the same constructor used by the
    // transport-selection tests. Only the selected branch's dependency runs:
    // disabled mode opens its DB seed off-loop; enabled mode finds/starts the
    // daemon; an explicit remote choice needs neither.
    let cfg_for_seed = cfg.clone();
    let seed = if matches!(&choice, TransportChoice::InProcess) {
        Some(
            tokio::task::spawn_blocking(move || crate::daemon::tui_seed::seed(&cfg_for_seed))
                .await
                .map_err(|error| HandleError::Transport(error.into()))?
                .map_err(HandleError::Transport)?,
        )
    } else {
        None
    };
    ControlHandle::from_choice(
        choice,
        waker,
        || seed.expect("the in-process choice prepares its seed"),
        || async { crate::daemon::client::ensure_daemon(&cfg.daemon).await },
    )
    .await
}

/// The selection inputs of the terminal UI. The daemon route is the one rule
/// the panes follow ([`crate::handlers::startup::daemon_active`]): `[daemon]
/// enabled`, and not `THEGN_NO_DAEMON` / `THEGN_BENCH_FIRST_FRAME_EXIT`, and a
/// usable private socket. Reading only `cfg.daemon.enabled` here started a
/// background daemon for a `THEGN_NO_DAEMON=1` run (every perf harness sets
/// it) and left it running after the UI exited.
fn tui_inputs(cfg: &Config, remote: Option<ControlAddr>) -> SelectInputs {
    SelectInputs {
        caller: Caller::Tui,
        daemon_enabled: crate::handlers::startup::daemon_active(cfg),
        remote,
        ..SelectInputs::default()
    }
}

/// The handle a command-line verb uses: the remote service `THEGN_CONNECT` names
/// (with its token), else the service that is already running, else an error
/// that names the fix. Never hosts a service and never starts a daemon.
///
/// A remote wins over the local socket, as it does for the terminal UI. Without
/// one, the service is the socket `THEGN_CONTROL_SOCKET` names (a pane's own
/// service, whether the daemon's or the terminal UI's host) when it answers,
/// else the local daemon found the way every CLI verb finds it (registry
/// discovery, then the configured socket, scope-checked).
pub(crate) async fn open_for_cli(cfg: &Config) -> HandleResult<ControlHandle> {
    let remote = tokio::task::spawn_blocking(|| resolve_ambient_connect(None))
        .await
        .map_err(|error| HandleError::Transport(error.into()))?
        .map_err(|error| HandleError::Transport(error.into()))?;
    open_for_cli_with(
        cfg,
        control_socket_addr(std::env::var_os("THEGN_CONTROL_SOCKET")),
        remote,
    )
    .await
}

/// [`open_for_cli`] pinned to the local service, ignoring `THEGN_CONNECT`: for
/// verbs that must act on this machine's own daemon (pairing approvals).
pub(crate) async fn open_for_cli_local(cfg: &Config) -> HandleResult<ControlHandle> {
    open_for_cli_with(
        cfg,
        control_socket_addr(std::env::var_os("THEGN_CONTROL_SOCKET")),
        None,
    )
    .await
}

/// [`open_for_cli`] with the environment's control socket and the resolved
/// remote selection passed in, so a test does not depend on the shell it runs
/// in.
pub(crate) async fn open_for_cli_with(
    cfg: &Config,
    env_socket: Option<ControlAddr>,
    remote: Option<ControlAddr>,
) -> HandleResult<ControlHandle> {
    // A remote wins over everything, so probing local services is wasted.
    let live = if remote.is_some() {
        None
    } else {
        live_service(cfg, env_socket).await
    };
    let inputs = SelectInputs {
        caller: Caller::Cli,
        daemon_enabled: cfg.daemon.enabled,
        live_service: live.as_ref().map(|client| client.addr().clone()),
        remote,
        ..SelectInputs::default()
    };
    match select_transport(&inputs).map_err(|error| HandleError::Transport(error.into()))? {
        TransportChoice::Existing(_) => {
            let client = live.expect("Existing is chosen only for a service that was found");
            Ok(ControlHandle::socket(client, Arc::new(NoWake)))
        }
        TransportChoice::Remote(addr) => Ok(ControlHandle::socket(
            ControlClient::new(addr),
            Arc::new(NoWake),
        )),
        TransportChoice::InProcess | TransportChoice::LocalDaemon => {
            Err(HandleError::Transport(anyhow::anyhow!(
                "a command-line verb was offered a service it would have to host or start"
            )))
        }
    }
}

/// The `THEGN_CONTROL_SOCKET` value as a control address, when it is set to
/// something.
pub(super) fn control_socket_addr(value: Option<std::ffi::OsString>) -> Option<ControlAddr> {
    value
        .filter(|path| !path.is_empty())
        .map(|path| ControlAddr::Unix(path.into()))
}

/// The first running service that answers: the environment's socket, then the
/// local daemon. `None` when nothing is listening.
async fn live_service(cfg: &Config, env_socket: Option<ControlAddr>) -> Option<ControlClient> {
    if let Some(addr) = env_socket {
        let client = ControlClient::new(addr);
        if client.health().await.is_ok() {
            return Some(client);
        }
    }
    crate::cmd::session::connect(cfg).await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testenv::IsolatedState;

    #[test]
    fn an_empty_or_missing_control_socket_variable_names_nothing() {
        assert!(control_socket_addr(None).is_none());
        assert!(control_socket_addr(Some("".into())).is_none());
        let Some(ControlAddr::Unix(path)) = control_socket_addr(Some("/run/x/tui-1-0.sock".into()))
        else {
            panic!("a path is a unix control address");
        };
        assert_eq!(path, std::path::Path::new("/run/x/tui-1-0.sock"));
    }

    /// `THEGN_NO_DAEMON=1` hosts the service in-process: the terminal UI must
    /// not start (or attach to) a daemon for it, whatever `[daemon] enabled` says.
    #[test]
    fn the_tui_hosts_in_process_when_the_daemon_route_is_switched_off_by_the_environment() {
        let mut cfg = Config::default();
        cfg.daemon.enabled = true;
        for var in ["THEGN_NO_DAEMON", "THEGN_BENCH_FIRST_FRAME_EXIT"] {
            let _state = IsolatedState::with_env(&[(var, "1")]);
            assert!(!tui_inputs(&cfg, None).daemon_enabled, "{var}");
            assert!(
                matches!(
                    select_transport(&tui_inputs(&cfg, None)),
                    Ok(TransportChoice::InProcess)
                ),
                "{var}"
            );
        }
        let _state = IsolatedState::new();
        cfg.daemon.enabled = false;
        assert!(matches!(
            select_transport(&tui_inputs(&cfg, None)),
            Ok(TransportChoice::InProcess)
        ));
    }

    /// With no service anywhere, a CLI verb fails and names the fix, under
    /// either `[daemon]` setting: it must not host an empty private service
    /// (disabled) nor start a daemon (enabled).
    #[tokio::test]
    async fn a_command_line_open_without_a_service_fails_and_names_the_fix() {
        let _state = IsolatedState::new();
        for enabled in [false, true] {
            let mut cfg = Config::default();
            cfg.daemon.enabled = enabled;
            let Err(error) = open_for_cli_with(&cfg, None, None).await else {
                panic!("nothing is running, so there is nothing to open (enabled={enabled})");
            };
            let message = error.to_string();
            assert!(message.contains("thegn serve"), "{message}");
        }
    }

    /// A remote selection beats every local service for a CLI verb. Building the
    /// client does not dial, so no server is needed.
    #[tokio::test]
    async fn a_command_line_open_with_an_origin_and_token_in_the_environment_goes_remote() {
        let _state = IsolatedState::with_env(&[
            ("THEGN_CONNECT", "http://127.0.0.1:5380"),
            ("THEGN_CONNECT_TOKEN", "tok"),
        ]);
        let remote = resolve_ambient_connect(None).unwrap();
        assert!(remote.is_some());
        let handle = open_for_cli_with(&Config::default(), None, remote)
            .await
            .unwrap();
        assert_eq!(handle.transport_kind(), super::super::TransportKind::Remote);
    }

    #[test]
    fn a_blank_token_variable_does_not_shadow_the_token_file() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        let file = temp.path().join("connect.tok");
        std::fs::write(&file, "tok-from-file\n").unwrap();
        thegn_core::fsperm::restrict_to_owner(&file).unwrap();
        let token = read_connect_token(Some("  ".into()), Some(file.into())).unwrap();
        assert_eq!(token.as_deref().map(str::trim), Some("tok-from-file"));
    }

    #[test]
    fn an_unreadable_token_file_is_its_own_error_naming_the_path() {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        for path in [temp.path().to_path_buf(), temp.path().join("missing")] {
            let named = path.display().to_string();
            let error = read_connect_token(None, Some(path.into())).unwrap_err();
            assert!(matches!(error, SelectError::TokenFile { .. }), "{error}");
            assert!(error.to_string().contains(&named), "{error}");
        }
    }

    #[test]
    fn no_token_file_means_no_token() {
        assert_eq!(read_connect_token(None, None), Ok(None));
        assert_eq!(read_connect_token(None, Some("".into())), Ok(None));
    }

    /// A control socket that does not answer is not a service: the environment's
    /// path left behind by a dead UI must not be mistaken for one.
    #[tokio::test]
    async fn a_dead_control_socket_in_the_environment_is_not_a_service() {
        let state = IsolatedState::new();
        let dead = ControlAddr::Unix(state.root().join("gone").join("tui-1-0.sock"));
        let error = open_for_cli_with(&Config::default(), Some(dead), None)
            .await
            .err()
            .expect("a dead socket is not a service");
        assert!(error.to_string().contains("thegn serve"), "{error}");
    }
}
