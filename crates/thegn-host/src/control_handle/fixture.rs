//! Shared test scaffolding: hosted services on an isolated state root.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_svc::control::client::{ControlAddr, ControlClient};
use thegn_ui_core::Waker;

use super::{ControlHandle, InProcessSeed, Transport};
use crate::testenv::IsolatedState;

/// A waker that counts its pulses.
#[derive(Default)]
pub(super) struct CountingWaker(AtomicUsize);

impl CountingWaker {
    pub(super) fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl Waker for CountingWaker {
    fn wake(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// The seed for a service hosted under `name` inside `state`: an in-memory
/// database, a private profile root and a control socket path that has not been
/// bound.
pub(super) fn seed(state: &IsolatedState, name: &str) -> InProcessSeed {
    InProcessSeed {
        config: Arc::new(Config::default()),
        db: Arc::new(Mutex::new(Db::open_memory().expect("in-memory db"))),
        socket: state.root().join(name).join("ctl").join("c.sock"),
        profile_root: state.root().join(name).join("profile"),
    }
}

/// An in-process handle on a fresh service.
pub(super) fn hosted(state: &IsolatedState, name: &str) -> (ControlHandle, Arc<CountingWaker>) {
    let waker = Arc::new(CountingWaker::default());
    (
        ControlHandle::in_process(seed(state, name), waker.clone()),
        waker,
    )
}

/// An in-process handle whose caller holds exactly `scopes` — what a remote
/// token with that grant would be allowed, without a pairing store.
pub(super) fn hosted_with_scopes(
    state: &IsolatedState,
    name: &str,
    scopes: &[thegn_core::control::Scope],
) -> ControlHandle {
    let authority = thegn_svc::control::auth::AuthCtx {
        pairing_id: "0123456789abcdef".into(),
        label: "scoped test token".into(),
        scopes: thegn_core::control::ScopeSet::of(scopes),
        lead_confined: false,
        allow_topics: Vec::new(),
    };
    ControlHandle {
        transport: Arc::new(Transport::InProcess(
            super::in_process::InProcessHost::new(seed(state, name)).with_authority(authority),
        )),
        waker: Arc::new(CountingWaker::default()),
        features: Arc::default(),
    }
}

impl ControlHandle {
    /// The service behind an in-process handle.
    pub(super) fn hosted_service(&self) -> &Arc<crate::daemon::service::DaemonService> {
        match &*self.transport {
            Transport::InProcess(host) => host.service(),
            Transport::Socket(_) => panic!("not an in-process handle"),
        }
    }

    /// Try to bind the hosted service's control socket now, as the first session
    /// open would, without insisting that it succeeds.
    pub(super) async fn try_bind(&self) {
        let Transport::InProcess(host) = &*self.transport else {
            panic!("not an in-process handle");
        };
        host.ensure_listener().await;
    }

    /// Bind the hosted service's control socket now and return a socket-transport
    /// handle on it: the same service, reached the way a program in a pane (or a
    /// thin client on this machine) reaches it.
    pub(super) async fn over_its_socket(&self, waker: Arc<dyn Waker>) -> ControlHandle {
        let Transport::InProcess(host) = &*self.transport else {
            panic!("not an in-process handle");
        };
        host.ensure_listener().await;
        assert!(host.listening().await, "the control socket must bind");
        ControlHandle::socket(
            ControlClient::new(ControlAddr::Unix(host.socket().to_path_buf())),
            waker,
        )
    }
}
