//! The native network thread: `thegn-gui-net` owns a current-thread tokio
//! runtime and a `LocalSet`, and runs the live or demo driver on it. The UI
//! thread only ever sends commands down an unbounded channel and drains
//! events when woken.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use futures::channel::mpsc;
use thegn_client::{Client, Endpoint, ReconnectPolicy};

use crate::net::{ChannelDriver, ConnState, NetCmd, NetDriver, NetEvent, NetSink};
use crate::{demo, live};

/// Which driver to run.
#[derive(Clone, Debug)]
pub enum NetKind {
    /// Built-in fake data.
    Demo,
    /// A daemon's control socket.
    Live {
        /// Socket path.
        socket: PathBuf,
        /// The socket is forwarded from another machine
        /// (`--forwarded-socket`), so the daemon does not share this one's
        /// programs.
        forwarded: bool,
    },
    /// A `thegn serve` daemon over the network (`--connect`).
    Remote {
        /// Its origin (`http(s)://host[:port]`), already vetted by
        /// [`crate::cli::check_remote`].
        origin: String,
        /// The bearer token.
        token: String,
        /// The user passed `--allow-plaintext-remote`.
        allow_plaintext_remote: bool,
    },
}

impl NetKind {
    /// What new sessions run on this daemon. `env` (this machine's
    /// environment) is asked only when the daemon runs here too: a `--connect`
    /// origin may be an SSH forward even when its address is loopback.
    pub(crate) fn programs(&self, env: impl Fn(&str) -> Option<OsString>) -> live::Programs {
        match self {
            Self::Live {
                forwarded: false, ..
            } => live::Programs::local(env),
            Self::Demo | Self::Live { .. } | Self::Remote { .. } => live::Programs::remote(),
        }
    }
}

/// How long shutdown waits for the net thread (every pane detaching) before
/// leaving it behind: a stuck daemon must not keep the window from closing.
pub const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(3);

/// The running net thread.
pub struct NetThread {
    driver: ChannelDriver,
    thread: Option<JoinHandle<()>>,
    /// Signalled (by sending or by dropping) when the thread's work is over.
    done: std_mpsc::Receiver<()>,
}

/// Tells [`NetThread::shutdown`] the thread is finished, however it ends.
struct Done(std_mpsc::Sender<()>);
impl Drop for Done {
    fn drop(&mut self) {
        // best-effort: the receiver is gone only if shutdown already gave up.
        let _ = self.0.send(());
    }
}

impl NetThread {
    /// Start the thread; returns its command handle.
    pub fn spawn(kind: NetKind, sink: NetSink) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::unbounded();
        let (done_tx, done) = std_mpsc::channel();
        // TODO(qos): declare a thread class once `platform::qos` moves to a
        // leaf crate the GUI can link.
        let thread = std::thread::Builder::new()
            .name("thegn-gui-net".into())
            .spawn(move || {
                let _done = Done(done_tx);
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        sink.send(NetEvent::Conn(ConnState::Failed(format!(
                            "tokio runtime: {e}"
                        ))));
                        return;
                    }
                };
                let local = tokio::task::LocalSet::new();
                let programs = kind.programs(|name| std::env::var_os(name));
                match kind {
                    NetKind::Demo => local.block_on(&rt, demo::run(rx, sink)),
                    NetKind::Remote {
                        origin,
                        token,
                        allow_plaintext_remote,
                    } => {
                        let options = thegn_client::TransportOptions {
                            allow_plaintext_remote,
                        };
                        match Endpoint::web(&origin, token)
                            .and_then(|e| Client::connect_with(e, options))
                        {
                            Ok(c) => {
                                let client = c.with_reconnect(ReconnectPolicy::default());
                                local.block_on(&rt, live::run(client, rx, sink, programs));
                            }
                            Err(e) => sink
                                .send(NetEvent::Conn(ConnState::Failed(format!("{origin}: {e}")))),
                        }
                    }
                    NetKind::Live { socket, .. } => {
                        match crate::cli::local_endpoint(&socket)
                            .map_err(thegn_client::ClientError::Connect)
                            .and_then(Client::connect)
                        {
                            Ok(c) => {
                                let client = c.with_reconnect(ReconnectPolicy::default());
                                local.block_on(&rt, live::run(client, rx, sink, programs));
                            }
                            Err(e) => sink.send(NetEvent::Conn(ConnState::Failed(format!(
                                "{}: {e}",
                                socket.display()
                            )))),
                        }
                    }
                }
            })?;
        Ok(Self {
            driver: ChannelDriver(tx),
            thread: Some(thread),
            done,
        })
    }

    /// The command handle.
    pub fn driver(&self) -> ChannelDriver {
        self.driver.clone()
    }

    /// Detach every pane and join the thread, waiting at most
    /// [`SHUTDOWN_DEADLINE`]; a thread still busy after that is left to die
    /// with the process.
    pub fn shutdown(&mut self) {
        self.driver.send(NetCmd::Shutdown);
        let Some(t) = self.thread.take() else { return };
        match self.done.recv_timeout(SHUTDOWN_DEADLINE) {
            // best-effort: a panicked net thread was already reported by the
            // panic hook; exiting must not block on it.
            Ok(()) | Err(std_mpsc::RecvTimeoutError::Disconnected) => drop(t.join()),
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                log::error!(
                    "the network thread did not stop within {SHUTDOWN_DEADLINE:?}; leaving it"
                );
            }
        }
    }
}

impl Drop for NetThread {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;
    use thegn_ui_core::Waker;

    struct Quiet;
    impl Waker for Quiet {
        fn wake(&self) {}
    }

    #[test]
    fn shutdown_returns_promptly_and_joins_the_thread() {
        let (sink, _rx) = NetSink::new(Arc::new(Quiet));
        let mut t = NetThread::spawn(NetKind::Demo, sink).expect("thread");
        t.driver().send(NetCmd::Refresh);
        let started = Instant::now();
        t.shutdown();
        assert!(
            started.elapsed() < SHUTDOWN_DEADLINE,
            "the demo driver detaches at once"
        );
        assert!(t.thread.is_none(), "joined");
        t.shutdown();
    }
}
