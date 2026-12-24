//! The in-process transport: the service called directly, as the local admin.
//!
//! There is no second code path. The service is the same [`DaemonService`]
//! behind the same [`ControlApi`] a socket client reaches; what this adds is
//! what the socket adapter does *around* the trait, so a call cannot be cheaper
//! or less accountable for being in-process:
//!
//! - **authority** is [`AuthCtx::local_admin`], the grant a unix peer with the
//!   daemon's euid gets. Every call still passes through [`InProcessHost::authorize`],
//!   which checks the verb's required scope against it; nothing asks "am I
//!   in-process?" to skip the check.
//! - **audit** is the same record on the same `thegn::control::audit` target the
//!   HTTP adapter emits for an authorised mutating call.
//! - **the greeting** (`Hello`) is built from the same inputs a listener uses.
//! - **panes' `THEGN_CONTROL_SOCKET`** stays truthful: the control socket is
//!   bound lazily, on the first session open, by [`serve_local`] — the same
//!   router a daemon's local listener serves — so a program in a pane reaches
//!   the service that owns it. It is bound at a **private per-process path**
//!   ([`private_socket_path`]), never the daemon's canonical one, so it cannot
//!   collide with a daemon or another frontend's host, and a program in a pane
//!   cannot be handed someone else's service. Only the path actually bound is
//!   ever offered to panes ([`InProcessHost::bound_socket`]); a failure to bind
//!   is logged once, does not stop the session opening, and leaves panes with
//!   no control socket rather than a wrong one. The listener refuses
//!   `daemon.shutdown`: stopping the service is the UI's to do.
//! - **producers** are started only through [`InProcessHost::start_producers`],
//!   which makes a second start of the same producer a no-op.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use thegn_core::control::{Scope, Verb, required_scope};
use thegn_core::control_audit::{AuditOutcome, AuditRecord, is_audited};
use thegn_core::control_wire::{EventFrame, FEATURE_INPUT_ACK_V1, Hello, PROTO_VERSION};
use thegn_svc::control::ControlApi;
use thegn_svc::control::auth::AuthCtx;

use super::HandleError;
pub(crate) use crate::daemon::in_process::Producer;
use crate::daemon::in_process::{
    InProcessSeed, LocalListener, next_private_ordinal, private_socket_path, serve_local,
    server_label, spawn_producer, sweep_dead_private_sockets,
};
use crate::daemon::service::DaemonService;

/// Where the host's control socket stands.
enum Listener {
    /// Not tried yet; the first session open binds it.
    Unbound,
    Bound(LocalListener),
    /// Could not bind, or the host was shut down. Not retried: the failure is
    /// logged once and panes simply have no control socket.
    Unavailable,
}

/// A [`DaemonService`] hosted in this process and the authority it is called
/// with.
pub(super) struct InProcessHost {
    svc: Arc<DaemonService>,
    authority: AuthCtx,
    /// The private path this host binds (and nothing else's).
    socket: PathBuf,
    /// Bound on the first session open. The lock serialises two opens racing
    /// to be first.
    listener: tokio::sync::Mutex<Listener>,
    /// Producers already started on this host; see [`Self::start_producers`].
    producers: Mutex<HashSet<Producer>>,
}

impl InProcessHost {
    /// Build the service and its (still unbound) host. Spawns nothing and
    /// touches no file.
    pub(super) fn new(mut seed: InProcessSeed) -> Self {
        // The seed names the daemon's canonical socket; the host binds its own
        // sibling of it, and the service must be told that one.
        seed.socket = private_socket_path(&seed.socket, std::process::id(), next_private_ordinal());
        let socket = seed.socket.clone();
        Self {
            svc: DaemonService::new_in_process(seed),
            authority: AuthCtx::local_admin(),
            socket,
            listener: tokio::sync::Mutex::new(Listener::Unbound),
            producers: Mutex::new(HashSet::new()),
        }
    }

    /// The same host called with a narrower authority than the local admin, so
    /// a test can see what a scoped token would be refused.
    #[cfg(test)]
    pub(super) fn with_authority(mut self, authority: AuthCtx) -> Self {
        self.authority = authority;
        self
    }

    /// The hosted service itself, for tests that look inside it.
    #[cfg(test)]
    pub(super) fn service(&self) -> &Arc<DaemonService> {
        &self.svc
    }

    pub(super) fn api(&self) -> &dyn ControlApi {
        &*self.svc
    }

    /// The state the router needs to serve this host's service as the local
    /// admin. For the verbs that are router handlers over the pairing store
    /// rather than `ControlApi` methods; everything else calls [`Self::api`].
    pub(super) fn control_state(&self) -> thegn_svc::control::http::ControlState {
        thegn_svc::control::http::ControlState {
            api: self.svc.clone(),
            store: self.svc.db.clone() as Arc<Mutex<dyn thegn_core::store::ControlStore + Send>>,
            shutdown: self.svc.shutdown.clone(),
            local_admin: true,
            daemon_euid: thegn_svc::ipc::effective_uid(),
            require_approval: false,
            server_label: server_label(),
            cors_origins: Vec::new(),
            event_streams: Default::default(),
            input_idempotency: Default::default(),
            lead_listener: false,
            lead_token_ttl_secs: 0,
            device_token_idle_secs: 0,
            device_token_max_secs: 0,
        }
    }

    /// The service as the trait object streams hold on to.
    pub(super) fn shared_api(&self) -> Arc<dyn ControlApi> {
        self.svc.clone()
    }

    /// The path this host binds its control socket at. It names a socket only
    /// once [`Self::listening`]; use [`Self::bound_socket`] to decide what to
    /// export.
    pub(super) fn socket(&self) -> &Path {
        &self.socket
    }

    /// Whether the control socket is bound right now.
    pub(super) async fn listening(&self) -> bool {
        matches!(*self.listener.lock().await, Listener::Bound(_))
    }

    /// The socket to export to panes as `THEGN_CONTROL_SOCKET`: the path this
    /// host actually bound, or `None` (export nothing) when it is not bound.
    pub(super) async fn bound_socket(&self) -> Option<PathBuf> {
        self.listening().await.then(|| self.socket.clone())
    }

    /// The `Hello.features` this service offers, as a client would read them.
    ///
    /// A listener's greeting leaves out `input-ack.v1`: it is an attach-only
    /// feature a client negotiates through `caps`, and an in-process caller
    /// never attaches over the wire, so both transports greet identically.
    pub(super) fn features(&self) -> Vec<String> {
        let mut features = self.svc.features();
        features.retain(|feature| feature != FEATURE_INPUT_ACK_V1);
        features
    }

    /// Start the daemon's background producers named in `which` on this
    /// service, each at most once for the life of the host, and say which were
    /// started now. A producer already started is skipped, so every producer
    /// has one owner per process however many slices ask for it. Starts nothing
    /// by itself: nothing calls this until a migration slice moves a producer
    /// behind the service. Must be called inside a tokio runtime.
    pub(super) fn start_producers(&self, which: &[Producer]) -> Vec<Producer> {
        self.start_producers_with(which, |producer| spawn_producer(&self.svc, producer))
    }

    fn start_producers_with(
        &self,
        which: &[Producer],
        mut spawn: impl FnMut(Producer),
    ) -> Vec<Producer> {
        let mut started = self
            .producers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut now = Vec::new();
        for &producer in which {
            if started.insert(producer) {
                spawn(producer);
                now.push(producer);
            }
        }
        now
    }

    /// Check `verb` against the host's authority, then audit it the way the
    /// HTTP adapter does. `need` is the verb's required scope except for an
    /// attach, whose requirement follows its mode.
    pub(super) fn authorize(
        &self,
        verb: Verb,
        need: Scope,
        target: &str,
    ) -> Result<(), HandleError> {
        if let Err(error) = self.authority.require(need) {
            self.audit(verb, target, AuditOutcome::NoScope);
            return Err(HandleError::from_control(error));
        }
        if is_audited(verb) {
            self.audit(verb, target, AuditOutcome::Ok);
        }
        Ok(())
    }

    /// Authorise and audit one `actions.invoke` through the same step the HTTP
    /// route takes ([`thegn_svc::control::action_authz::authorize_invoke`]):
    /// `write` plus the scope of the capability the action maps to, then one
    /// record for the action and one for the mapped verb against its resource.
    pub(super) fn authorize_action(
        &self,
        req: &thegn_svc::control::ActionInvokeReq,
    ) -> Result<(), HandleError> {
        thegn_svc::control::action_authz::authorize_invoke(
            &self.authority,
            req,
            &mut |verb, target, outcome| self.audit(verb, target, outcome),
        )
        .map_err(HandleError::from_control)
    }

    /// Whether the host's authority may read the whole Info report: the local
    /// admin, or an authority holding `admin` (the rule the HTTP route applies
    /// to a caller). A narrower in-process authority gets the redacted report.
    pub(super) fn info_full(&self) -> bool {
        self.authority.is_local_owner() || self.authority.scopes.allows(Scope::Admin)
    }

    /// Refuse `verb` when the host's authority lacks its catalogue scope,
    /// auditing only the refusal: for the router handlers that run (and audit)
    /// the call themselves, so a granted call is not recorded twice.
    pub(super) fn require_verb(&self, verb: Verb, target: &str) -> Result<(), HandleError> {
        if let Err(error) = self.authority.require(required_scope(verb)) {
            self.audit(verb, target, AuditOutcome::NoScope);
            return Err(HandleError::from_control(error));
        }
        Ok(())
    }

    /// [`Self::authorize`] for a verb whose scope is the catalogue's.
    pub(super) fn authorize_verb(&self, verb: Verb, target: &str) -> Result<(), HandleError> {
        self.authorize(verb, required_scope(verb), target)
    }

    fn audit(&self, verb: Verb, target: &str, outcome: AuditOutcome) {
        let record = AuditRecord::for_verb(
            &self.authority.pairing_id,
            &self.authority.label,
            verb,
            target,
            outcome,
        );
        tracing::info!(
            target: "thegn::control::audit",
            pairing_id = record.pairing_id,
            label = record.label,
            capability = record.capability,
            scope = record.scope.as_str(),
            resource = record.target,
            outcome = record.outcome.as_str(),
        );
    }

    /// The `Hello` a stream opens with: what a listener would send this caller.
    pub(super) fn hello(&self) -> EventFrame {
        let scopes = [
            Scope::Read,
            Scope::Write,
            Scope::Git,
            Scope::MergeAdd,
            Scope::Exec,
            Scope::Admin,
        ]
        .into_iter()
        .filter(|scope| self.authority.scopes.contains(*scope))
        .collect();
        EventFrame::Hello(Hello {
            proto: PROTO_VERSION,
            proto_min: PROTO_VERSION,
            proto_max: PROTO_VERSION,
            server: server_label(),
            features: self.features(),
            scopes,
            limits: Box::new(thegn_svc::control::http::shipped_limits()),
        })
    }

    /// Bind the control socket if it is not bound yet. Best-effort by design:
    /// a session must open even where a socket cannot be bound (too long a
    /// path, a read-only filesystem). A failure is logged once and not retried.
    pub(super) async fn ensure_listener(&self) {
        let mut listener = self.listener.lock().await;
        if !matches!(*listener, Listener::Unbound) {
            return;
        }
        if let Some(dir) = self.socket.parent().map(Path::to_path_buf) {
            // Tidy what a crashed host left, off the runtime's worker threads.
            match tokio::task::spawn_blocking(move || sweep_dead_private_sockets(&dir)).await {
                Ok(removed) if removed > 0 => {
                    tracing::debug!(target: "thegn::control_handle", removed, "removed a dead host's control sockets");
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::debug!(target: "thegn::control_handle", %error, "stale control socket sweep did not finish");
                }
            }
        }
        *listener = match serve_local(&self.svc, &self.socket).await {
            Ok(bound) => Listener::Bound(bound),
            Err(error) => {
                tracing::warn!(target: "thegn::control_handle", socket = %self.socket.display(), error = %format!("{error:#}"), "in-process control socket not bound; programs in panes get no THEGN_CONTROL_SOCKET");
                Listener::Unavailable
            }
        };
    }

    /// Stop the service: kill its sessions and unbind the socket. The hosting
    /// process is going away; a daemon's sessions would outlive their UI, an
    /// in-process host's do not.
    pub(super) async fn shutdown(&self) {
        self.svc.shutdown().await;
        // Dropping the listener unlinks the socket and stops accepting.
        *self.listener.lock().await = Listener::Unavailable;
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::control_handle::fixture;
    use crate::testenv::IsolatedState;

    #[test]
    fn a_producer_is_started_once_however_often_it_is_asked_for() {
        let state = IsolatedState::new();
        let host = InProcessHost::new(fixture::seed(&state, "producers"));
        let started = RefCell::new(Vec::new());
        let spawn = |producer| started.borrow_mut().push(producer);

        let first =
            host.start_producers_with(&[Producer::PipelineReaper, Producer::PipelineReaper], spawn);
        assert_eq!(first, vec![Producer::PipelineReaper], "duplicates collapse");

        let second = host.start_producers_with(
            &[Producer::PipelineReaper, Producer::PushInbox],
            |producer| started.borrow_mut().push(producer),
        );
        assert_eq!(second, vec![Producer::PushInbox], "only the new one starts");

        let third = host.start_producers_with(&Producer::ALL, |producer| {
            started.borrow_mut().push(producer);
        });
        assert_eq!(
            third,
            vec![Producer::PipelineRetry, Producer::AutomationEvents]
        );
        let mut all = started.into_inner();
        all.sort();
        assert_eq!(
            all,
            {
                let mut every = Producer::ALL.to_vec();
                every.sort();
                every
            },
            "each producer was spawned exactly once"
        );
    }

    #[test]
    fn a_new_host_starts_no_producer() {
        let state = IsolatedState::new();
        let host = InProcessHost::new(fixture::seed(&state, "none"));
        assert!(host.producers.lock().unwrap().is_empty());
    }

    #[test]
    fn the_host_binds_a_private_path_beside_the_canonical_one_never_the_canonical_path() {
        let state = IsolatedState::new();
        let seed = fixture::seed(&state, "private");
        let canonical = seed.socket.clone();
        let host = InProcessHost::new(seed);
        assert_ne!(host.socket(), canonical);
        assert_eq!(host.socket().parent(), canonical.parent());
        let name = host.socket().file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with(&format!("tui-{}-", std::process::id())),
            "{name}"
        );
        // The service exports nothing to its sessions until that socket is
        // actually bound (`daemon::in_process::serve_local` publishes it).
        assert_eq!(host.service().endpoint(), "");
        // Two hosts in one process never share a path.
        let other = InProcessHost::new(fixture::seed(&state, "private"));
        assert_ne!(other.socket(), host.socket());
    }
}
