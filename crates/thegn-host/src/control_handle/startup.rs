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
//!   token from `THEGN_CONNECT_TOKEN` or `THEGN_CONNECT_TOKEN_FILE`.
//!
//! **Async and off the loop.** Both branches do blocking work (a daemon probe or
//! spawn, a database open). The caller runs [`open_for_tui`] on the runtime, not
//! on the UI thread, and the first frame never waits for it.

use std::sync::Arc;

use thegn_core::config::Config;
use thegn_svc::control::client::{ControlAddr, ControlClient};
use thegn_ui_core::Waker;

use super::{
    Caller, ControlHandle, HandleError, HandleResult, NoWake, SelectInputs, TransportChoice,
    select_transport,
};

/// The handle for the transport `cfg` selects. `waker` is pulsed by every
/// stream opened from the handle, when a frame is queued for the UI loop.
pub(crate) async fn open_for_tui(
    cfg: &Config,
    waker: Arc<dyn Waker>,
    connect_flag: Option<&str>,
) -> HandleResult<ControlHandle> {
    // An unset or blank variable is no origin; `Err` is simply absent.
    let connect_env = std::env::var("THEGN_CONNECT")
        .ok()
        .filter(|origin| !origin.trim().is_empty());
    let needs_token = connect_flag
        .into_iter()
        .chain(connect_env.as_deref())
        .any(|origin| !origin.trim().is_empty());
    let token = if needs_token {
        if let Ok(token) = std::env::var("THEGN_CONNECT_TOKEN") {
            Some(token)
        } else if let Some(path) = std::env::var_os("THEGN_CONNECT_TOKEN_FILE") {
            tokio::task::spawn_blocking(move || {
                crate::secret::resolve(&format!(
                    "file:{}",
                    std::path::PathBuf::from(path).display()
                ))
            })
            .await
            .map_err(|error| HandleError::Transport(error.into()))?
        } else {
            None
        }
    } else {
        None
    };
    open_for_tui_with_inputs(cfg, waker, connect_flag, connect_env.as_deref(), token).await
}

/// Testable production selection path with ambient environment resolved by the
/// caller. The token remains scoped to the selected remote transport.
pub(crate) async fn open_for_tui_with_inputs(
    cfg: &Config,
    waker: Arc<dyn Waker>,
    connect_flag: Option<&str>,
    connect_env: Option<&str>,
    token: Option<String>,
) -> HandleResult<ControlHandle> {
    let choice = select_transport(&tui_inputs(cfg, connect_flag, connect_env, token))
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
fn tui_inputs(
    cfg: &Config,
    connect_flag: Option<&str>,
    connect_env: Option<&str>,
    token: Option<String>,
) -> SelectInputs {
    SelectInputs {
        caller: Caller::Tui,
        daemon_enabled: crate::handlers::startup::daemon_active(cfg),
        connect_flag: connect_flag.map(str::to_owned),
        connect_env: connect_env.map(str::to_owned),
        token,
        ..SelectInputs::default()
    }
}

/// The handle a command-line verb uses: the service that is already running, or
/// an error that names the fix. Never hosts a service and never starts a daemon.
///
/// The service is the socket `THEGN_CONTROL_SOCKET` names (a pane's own service,
/// whether the daemon's or the terminal UI's host) when it answers, else the
/// local daemon found the way every CLI verb finds it (registry discovery, then
/// the configured socket, scope-checked).
pub(crate) async fn open_for_cli(cfg: &Config) -> HandleResult<ControlHandle> {
    open_for_cli_with(
        cfg,
        control_socket_addr(std::env::var_os("THEGN_CONTROL_SOCKET")),
    )
    .await
}

/// [`open_for_cli`] with the environment's control socket passed in, so a test
/// does not depend on the shell it runs in.
pub(crate) async fn open_for_cli_with(
    cfg: &Config,
    env_socket: Option<ControlAddr>,
) -> HandleResult<ControlHandle> {
    let live = live_service(cfg, env_socket).await;
    let inputs = SelectInputs {
        caller: Caller::Cli,
        daemon_enabled: cfg.daemon.enabled,
        live_service: live.as_ref().map(|client| client.addr().clone()),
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
            assert!(!tui_inputs(&cfg, None, None, None).daemon_enabled, "{var}");
            assert!(
                matches!(
                    select_transport(&tui_inputs(&cfg, None, None, None)),
                    Ok(TransportChoice::InProcess)
                ),
                "{var}"
            );
        }
        let _state = IsolatedState::new();
        cfg.daemon.enabled = false;
        assert!(matches!(
            select_transport(&tui_inputs(&cfg, None, None, None)),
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
            let Err(error) = open_for_cli_with(&cfg, None).await else {
                panic!("nothing is running, so there is nothing to open (enabled={enabled})");
            };
            let message = error.to_string();
            assert!(message.contains("thegn serve"), "{message}");
        }
    }

    /// A control socket that does not answer is not a service: the environment's
    /// path left behind by a dead UI must not be mistaken for one.
    #[tokio::test]
    async fn a_dead_control_socket_in_the_environment_is_not_a_service() {
        let state = IsolatedState::new();
        let dead = ControlAddr::Unix(state.root().join("gone").join("tui-1-0.sock"));
        let error = open_for_cli_with(&Config::default(), Some(dead))
            .await
            .err()
            .expect("a dead socket is not a service");
        assert!(error.to_string().contains("thegn serve"), "{error}");
    }
}
