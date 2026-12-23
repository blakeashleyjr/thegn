//! Serve a test daemon's control router over the transport under test: the
//! local unix socket, or (`--features iroh`) a direct Iroh endpoint, the way
//! `thegn serve` exposes it to a paired GUI. The Iroh listener never grants
//! implicit admin, so that daemon mints an admin token and the client sends
//! it on every request, exactly as a paired device does.
//!
//! [`over_each_transport!`] turns each `async fn name(via: Via)` into one
//! test per transport: `over_unix::name` and `over_iroh::name`.

use std::sync::Arc;

use thegn_client::{Endpoint, Transport};
use thegn_svc::control::http::{ControlState, router};
use thegn_svc::ipc::{BindOutcome, IpcConnectInfo, IpcEndpoint, IpcListener};

/// The transport a test runs over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Unix,
    #[cfg(feature = "iroh")]
    Iroh,
}

/// A running control server and how to reach it.
pub struct Served {
    connect: Box<dyn Fn() -> Arc<dyn Transport> + Send + Sync>,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Served {
    /// A fresh client transport to this server.
    pub fn transport(&self) -> Arc<dyn Transport> {
        (self.connect)()
    }
}

/// Serve `state`'s router over `via`.
pub async fn serve(via: Via, state: ControlState) -> Served {
    let dir = tempfile::tempdir().unwrap();
    match via {
        Via::Unix => {
            let socket = dir.path().join("control.sock");
            let BindOutcome::Bound(listener) =
                IpcListener::bind_exclusive(&IpcEndpoint::for_socket_path(&socket))
                    .await
                    .unwrap()
            else {
                panic!("a fresh temp socket cannot already be served");
            };
            let app = router(state).into_make_service_with_connect_info::<IpcConnectInfo>();
            let server = tokio::spawn(async move {
                if let Err(e) = axum::serve(listener, app).await {
                    panic!("control server: {e}");
                }
            });
            Served {
                connect: Box::new(move || {
                    thegn_client::default_transport(Endpoint::Unix(socket.clone())).unwrap()
                }),
                server,
                _dir: dir,
            }
        }
        #[cfg(feature = "iroh")]
        Via::Iroh => {
            use thegn_core::control::{ScopeSet, TokenKind};
            use thegn_svc::control::{auth, iroh};

            let minted = auth::mint(
                TokenKind::Control,
                ScopeSet::parse("admin"),
                "iroh-test",
                None,
                None,
                1_000,
            );
            let mut secret = [0u8; 32];
            getrandom::fill(&mut secret).unwrap();
            let endpoint = iroh::bind_direct(secret).await.unwrap();
            let client_key = iroh::SecretKey::from_bytes(&[23; 32]);
            let mut row = minted.row;
            row.bound_peer = Some(client_key.public().to_string());
            state.store.lock().unwrap().put_pairing(&row).unwrap();
            let addr = iroh::direct_address(&endpoint).unwrap();
            let server = tokio::spawn(async move {
                if let Err(e) = iroh::serve(endpoint, state).await {
                    panic!("Iroh control server: {e}");
                }
            });
            let token = minted.token;
            Served {
                connect: Box::new(move || {
                    thegn_client::platform::iroh_transport(
                        addr.clone(),
                        token.clone(),
                        thegn_client::platform::IrohRelay::Disabled,
                        client_key.clone(),
                    )
                    .unwrap()
                }),
                server,
                _dir: dir,
            }
        }
    }
}

/// One test per transport for each named `async fn name(via: Via)`, all with
/// the given test attribute.
macro_rules! over_each_transport {
    (#[$attr:meta] $($name:ident),+ $(,)?) => {
        mod over_unix {
            $( #[$attr] async fn $name() { super::$name(super::Via::Unix).await } )+
        }
        #[cfg(feature = "iroh")]
        mod over_iroh {
            $( #[$attr] async fn $name() { super::$name(super::Via::Iroh).await } )+
        }
    };
}
