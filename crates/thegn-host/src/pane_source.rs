//! The exec-session source seam: where a `Stream` pane's bytes come from.
//!
//! `pane.rs`'s relay (`relay_exec`) bridges an [`ExecSession`] to the shared
//! `PaneEvent` channel and owns the reconnect ladder (reattach the same
//! session → reopen fresh via the fallback spec). This trait abstracts *what*
//! it reconnects to, so the same relay serves:
//!   - [`ProviderSource`] — a managed-sandbox provider's native exec API
//!     (Sprites/Daytona/Fly/iroh call-home), the original hard-coded case, and
//!   - the pane daemon's client (control-plane warm-reattach), which slots in
//!     as another impl without touching the relay or the event loop.

use anyhow::Result;
use futures::future::BoxFuture;

use thegn_svc::provider::{ExecSession, ExecSpec, Provider};

/// A source of interactive exec sessions for one sandbox/daemon target.
/// Captures its target identity (sandbox id, socket, …) at construction so the
/// relay stays transport-blind.
pub(crate) trait ExecSource: Send + Sync {
    /// Open a fresh exec (the login shell etc.).
    fn open<'a>(&'a self, spec: &'a ExecSpec) -> BoxFuture<'a, Result<ExecSession>>;
    /// Whether an `open` error proves the source did not launch a session and
    /// that retrying the fresh open is safe. Unknown outcomes must not be
    /// retried because the source may have launched an unowned shell.
    fn retry_open_after_error(&self, _error: &anyhow::Error) -> bool {
        false
    }
    /// Reattach to a persisted session id (the server replays scrollback or a
    /// screen snapshot). The source itself delivers `cols` x `rows` to the
    /// session when it may not have that size yet, so the relay never repeats it.
    fn attach<'a>(
        &'a self,
        session: &'a str,
        cols: u16,
        rows: u16,
    ) -> BoxFuture<'a, Result<ExecSession>>;
    /// Whether a failed attach names a session that is authoritatively absent.
    ///
    /// A transport error is not evidence that the shell died: opening a fresh
    /// exec in that case would fork a second live shell. Sources that can query
    /// an authoritative roster override this; the conservative default keeps
    /// the attach error visible and never duplicates work.
    fn session_absent<'a>(&'a self, _session: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async { Ok(false) })
    }
    /// The relay's cached session pid (0 = unknown). A source that learns that
    /// the session's process is gone clears it at once, before any recovery it
    /// waits for; the relay publishes the next pid itself. Default: ignored.
    fn share_pid_cell(&self, _cell: &std::sync::Arc<std::sync::atomic::AtomicU32>) {}
    /// The daemon outage that ended this pane's session, once. The relay calls
    /// it when a session proved absent, so the loop can name the cause.
    fn take_daemon_outage(&self) -> Option<std::sync::Arc<crate::pane_recovery::DaemonOutage>> {
        None
    }
    /// Health feedback after an open/attach outcome (e.g. flips `exec=auto`
    /// panes to the CLI fallback during a cooldown). Default: no-op.
    fn report_health(&self, _ok: bool) {}
    /// Kill a persisted session server-side. The relay fires this on pane drop
    /// when the pane was NOT marked detached — an explicitly closed pane must
    /// not leak a live process into a relay lease. Default: no-op. A provider
    /// pane's explicit close ends its remote shell, as a local close does.
    fn kill_session<'a>(&'a self, _session: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
    /// Whether the sessions behind this source keep running while it cannot be
    /// reached, so a transport failure must be retried for as long as the
    /// outage lasts. True for a selected remote peer; the default keeps the
    /// bounded reconnect budget.
    fn outlives_outage(&self) -> bool {
        false
    }
    /// The session's PTY child pid on the *local* host, when the source can
    /// know it (the pane daemon). A same-host pid lets persist-time
    /// cwd/foreground-command capture work for daemon panes. Default: `None`
    /// (remote/provider sessions have no host-meaningful pid).
    fn session_pid<'a>(&'a self, _session: &'a str) -> BoxFuture<'a, Option<u32>> {
        Box::pin(async { None })
    }
}

/// The managed-sandbox case: a [`Provider`] + sandbox id.
pub(crate) struct ProviderSource {
    pub provider: Provider,
    pub provider_name: String,
    pub sandbox_id: String,
}

impl ProviderSource {
    /// If this sandbox has dialed home over the iroh call-home reach, carry its
    /// interactive exec over iroh instead of the underlying provider's
    /// transport. Exec-only — lifecycle/fs still go through the real provider.
    /// Resolved per call (not once at relay start) so a reconnect picks up a
    /// sandbox that dialed home in the meantime; `Provider::Iroh` holds the
    /// home (not a specific connection), so it survives reconnects either way.
    fn iroh_override(&self) -> Option<Provider> {
        match crate::iroh_home::current() {
            Some(home) if home.is_connected(&self.sandbox_id) => Some(Provider::Iroh {
                home,
                sandbox: self.sandbox_id.clone(),
            }),
            _ => None,
        }
    }
}

impl ExecSource for ProviderSource {
    fn open<'a>(&'a self, spec: &'a ExecSpec) -> BoxFuture<'a, Result<ExecSession>> {
        Box::pin(async move {
            match self.iroh_override() {
                Some(iroh) => iroh.open_exec(&self.sandbox_id, spec).await,
                None => self.provider.open_exec(&self.sandbox_id, spec).await,
            }
        })
    }

    fn attach<'a>(
        &'a self,
        session: &'a str,
        cols: u16,
        rows: u16,
    ) -> BoxFuture<'a, Result<ExecSession>> {
        Box::pin(async move {
            // Iroh streams never announce a persistent session id. A named id
            // therefore belongs to the native provider, even if call-home
            // connectivity changed since it was opened.
            self.provider
                .attach_exec(&self.sandbox_id, session, cols, rows)
                .await
        })
    }

    fn session_absent<'a>(&'a self, session: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            self.provider
                .exec_session_absent(&self.sandbox_id, session)
                .await
        })
    }

    fn report_health(&self, ok: bool) {
        crate::agent::native_exec_report(&self.provider_name, ok);
    }

    fn kill_session<'a>(&'a self, session: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.provider
                .kill_exec_session(&self.sandbox_id, session)
                .await
        })
    }
}
