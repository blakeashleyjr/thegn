//! The compositor's home side of the iroh call-home reach.
//!
//! [`IrohHome`] owns a persistent iroh `Endpoint` with a **stable** EndpointId
//! (its secret key is persisted by the host in the OS keyring), runs an accept
//! loop, and keeps a registry of live per-sandbox connections. Sandboxes dial in
//! (the `thegn-agent` binary), authenticate with a per-sandbox token, and
//! then the compositor opens an exec bi-stream per shell — bridged to the same
//! transport-blind [`ExecSession`] channels the pane machinery already consumes,
//! so no pane code changes.
//!
//! Security: iroh is E2E-encrypted (QUIC+TLS by pubkey). The sandbox pins the
//! home EndpointId (can't be MITM'd); the compositor gates every incoming
//! connection on a [`TokenVerifier`] (unminted/unknown tokens are rejected).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use thegn_core::iroh_wire::{
    ALPN, ExecReq, Hello, MAX_WIRE_PAYLOAD, Wire, WireDecoder, WireError, encode,
};
use tokio::sync::{Semaphore, mpsc, watch};

use crate::provider::{ExecControl, ExecFrame, ExecSession, ExecSpec};

/// Whether this build includes the iroh call-home transport.
pub const BUILT: bool = true;

/// Derive the stable endpoint id string from its persisted secret bytes.
pub fn endpoint_id_for_secret(secret: &[u8; 32]) -> Result<String> {
    Ok(iroh::SecretKey::from_bytes(secret).public().to_string())
}

/// Bound on how long an accepted-but-unauthenticated connection may take to send
/// its [`Hello`]. A peer that completes the QUIC handshake (any holder of the
/// home EndpointId, which is injected into every sandbox env) but then goes
/// silent would otherwise pin a task + Connection forever (pre-auth resource
/// hold). On expiry we close the connection and drop the task.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Keep stalled token lookups from filling the shared Tokio blocking pool.
const MAX_CONCURRENT_TOKEN_VERIFIERS: usize = 2;

/// Cap on connections that are mid-handshake (accepted but not yet
/// authenticated) at once. `HANDSHAKE_TIMEOUT` bounds how long each one may
/// stall, but without a count cap any holder of the home EndpointId could open
/// many silent connections, each pinning a task + Connection for the full
/// timeout. Incoming connections beyond the cap are refused before the QUIC
/// handshake completes. Legitimate sandboxes send their Hello immediately, so
/// the cap is only ever reached under abuse.
const MAX_PENDING_HANDSHAKES: usize = 32;

/// QUIC application close code sent to a registered connection that a newer
/// registration for the same sandbox replaced.
const CLOSE_SUPERSEDED: u32 = 3;

/// Authorizes an incoming sandbox connection. Returns the sandbox id the caller
/// is authorized to serve (the registry key), or `None` to reject the connection.
/// The production impl checks the minted-token store; tests use a stub.
///
/// `verify` may block (the production impl opens the database and runs a
/// query), so the accept loop calls it on the blocking pool, never on an async
/// worker.
pub trait TokenVerifier: Send + Sync + 'static {
    fn verify(&self, hello: &Hello) -> Option<String>;
}

/// A [`TokenVerifier`] backed by a simple closure.
pub struct FnVerifier<F>(pub F);

impl<F> TokenVerifier for FnVerifier<F>
where
    F: Fn(&Hello) -> Option<String> + Send + Sync + 'static,
{
    fn verify(&self, hello: &Hello) -> Option<String> {
        (self.0)(hello)
    }
}

type Registry = Arc<Mutex<HashMap<String, Connection>>>;

/// The compositor's home endpoint + connection registry.
pub struct IrohHome {
    endpoint: iroh::Endpoint,
    conns: Registry,
    /// Emitted (sandbox id) whenever a sandbox registers, so the host can wake
    /// its loop and mark the sandbox ready (replaces the sshd-reachability poll).
    registered_tx: mpsc::UnboundedSender<String>,
}

impl IrohHome {
    /// Bind the home endpoint. Pass `secret` to pin a stable EndpointId across
    /// restarts (the host loads it from the keyring); `None` ⇒ ephemeral (tests).
    /// Returns the home plus a receiver that fires each time a sandbox registers.
    pub async fn bind(
        secret: Option<[u8; 32]>,
        verifier: Arc<dyn TokenVerifier>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<String>)> {
        let mut builder =
            iroh::Endpoint::builder(iroh::endpoint::presets::N0).alpns(vec![ALPN.to_vec()]);
        if let Some(bytes) = secret {
            builder = builder.secret_key(iroh::SecretKey::from_bytes(&bytes));
        }
        let endpoint = builder.bind().await.context("bind home endpoint")?;
        Ok(Self::serve(endpoint, verifier))
    }

    /// Start serving on an already-bound endpoint. The production path uses
    /// [`bind`](Self::bind); tests inject a `presets::Minimal` endpoint so two
    /// local endpoints connect directly (offline, no relay).
    pub fn serve(
        endpoint: iroh::Endpoint,
        verifier: Arc<dyn TokenVerifier>,
    ) -> (Self, mpsc::UnboundedReceiver<String>) {
        Self::serve_with_limits(
            endpoint,
            verifier,
            HANDSHAKE_TIMEOUT,
            MAX_PENDING_HANDSHAKES,
        )
    }

    /// [`serve`](Self::serve) with an explicit pre-auth handshake timeout and
    /// pending-handshake cap. Only the defaults are used in production; tests
    /// inject small values to prove those paths without long waits.
    fn serve_with_limits(
        endpoint: iroh::Endpoint,
        verifier: Arc<dyn TokenVerifier>,
        handshake_timeout: Duration,
        max_pending: usize,
    ) -> (Self, mpsc::UnboundedReceiver<String>) {
        let conns: Registry = Arc::new(Mutex::new(HashMap::new()));
        let (registered_tx, registered_rx) = mpsc::unbounded_channel();
        let verifier_slots = Arc::new(Semaphore::new(MAX_CONCURRENT_TOKEN_VERIFIERS));

        tokio::spawn(accept_loop(
            endpoint.clone(),
            verifier,
            verifier_slots,
            conns.clone(),
            registered_tx.clone(),
            handshake_timeout,
            max_pending,
        ));

        (
            Self {
                endpoint,
                conns,
                registered_tx,
            },
            registered_rx,
        )
    }

    /// This compositor's stable home EndpointId — the value injected into a
    /// sandbox as `THEGN_HOME_NODE`.
    pub fn endpoint_id(&self) -> iroh::EndpointId {
        self.endpoint.id()
    }

    /// The full addr (id + direct/relay transport addrs). Used offline in tests to
    /// dial without discovery; production sandboxes dial by id alone.
    pub fn addr(&self) -> iroh::EndpointAddr {
        self.endpoint.addr()
    }

    /// Whether a given sandbox currently has a live home connection. Sync (std
    /// Mutex) so the sandbox-provider factory can consult it off the async path.
    pub fn is_connected(&self, sandbox: &str) -> bool {
        self.conns
            .lock()
            .map(|m| m.contains_key(sandbox))
            .unwrap_or(false)
    }

    /// Open an interactive exec session (PTY) in a connected sandbox over iroh,
    /// returning the same channel-based [`ExecSession`] the pane machinery drives.
    pub async fn open_exec(&self, sandbox: &str, spec: ExecSpec) -> Result<ExecSession> {
        // Clone the connection out under the (fast, std) lock, then drop the guard
        // before any await.
        let conn = {
            let guard = self
                .conns
                .lock()
                .map_err(|_| anyhow!("registry poisoned"))?;
            guard
                .get(sandbox)
                .cloned()
                .ok_or_else(|| anyhow!("sandbox '{sandbox}' is not connected home"))?
        };

        let req = ExecReq {
            argv: spec.argv,
            tty: spec.tty,
            cols: spec.cols,
            rows: spec.rows,
            env: spec.env,
            cwd: spec.cwd,
        };
        let frame = encode_exec_request(req)?;
        let (mut send, recv) = conn.open_bi().await.context("open exec stream")?;
        send.write_all(&frame).await.context("send exec request")?;

        let (frames_tx, frames_rx) = mpsc::channel::<ExecFrame>(256);
        let (control_tx, control_rx) = mpsc::channel::<ExecControl>(256);
        // Session id is a native-provider concept (reattach); iroh has no server
        // session id, so it stays `None`.
        let (_sid_tx, session_id) = watch::channel::<Option<String>>(None);

        tokio::spawn(drive_frames(recv, frames_tx));
        tokio::spawn(drive_control(send, control_rx));

        Ok(ExecSession {
            frames: frames_rx,
            control: control_tx,
            session_id,
        })
    }

    /// Drop a sandbox's connection from the registry (on teardown).
    pub fn forget(&self, sandbox: &str) {
        let removed = self.conns.lock().ok().and_then(|mut m| m.remove(sandbox));
        if let Some(conn) = removed {
            conn.close(0u32.into(), b"forgotten");
        }
    }

    /// Handle for other subsystems to observe registrations without owning the home.
    pub fn registered_sender(&self) -> mpsc::UnboundedSender<String> {
        self.registered_tx.clone()
    }
}

/// Accept incoming sandbox connections, authenticate, and register them.
async fn accept_loop(
    endpoint: iroh::Endpoint,
    verifier: Arc<dyn TokenVerifier>,
    verifier_slots: Arc<Semaphore>,
    conns: Registry,
    registered_tx: mpsc::UnboundedSender<String>,
    handshake_timeout: Duration,
    max_pending: usize,
) {
    let pending = Arc::new(tokio::sync::Semaphore::new(max_pending));
    while let Some(incoming) = endpoint.accept().await {
        // Admission control for the pre-auth phase: each in-flight handshake
        // holds a permit until it authenticates or is rejected. With every
        // permit taken, refuse the new connection outright rather than
        // spawning another task for it.
        let Ok(permit) = pending.clone().try_acquire_owned() else {
            tracing::debug!("home: too many pending handshakes; refusing incoming connection");
            incoming.refuse();
            continue;
        };
        let verifier = verifier.clone();
        let verifier_slots = verifier_slots.clone();
        let conns = conns.clone();
        let registered_tx = registered_tx.clone();
        tokio::spawn(async move {
            let conn = match incoming.await {
                Ok(c) => c,
                Err(e) => {
                    tracing::debug!("home: incoming failed: {e}");
                    return;
                }
            };
            // The agent's first bi-stream carries the Hello handshake. Bound the
            // whole pre-auth exchange (accept_bi + Hello read) so a peer that
            // completes the QUIC handshake and then stalls can't pin this task +
            // connection indefinitely.
            let hello = match tokio::time::timeout(handshake_timeout, async {
                let mut recv = match conn.accept_bi().await {
                    Ok((_send, recv)) => recv,
                    Err(_) => return None,
                };
                let mut dec = WireDecoder::new();
                match read_frame(&mut recv, &mut dec).await {
                    Ok(Some(Wire::Hello(h))) => Some(h),
                    _ => None,
                }
            })
            .await
            {
                Ok(Some(h)) => h,
                Ok(None) => {
                    conn.close(1u32.into(), b"no hello");
                    return;
                }
                Err(_) => {
                    tracing::debug!("home: handshake timed out; closing pre-auth connection");
                    conn.close(1u32.into(), b"handshake timeout");
                    return;
                }
            };
            let verifier_permit = match verifier_slots.clone().try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    tracing::debug!("home: token verifier capacity reached; rejecting connection");
                    conn.close(3u32.into(), b"verifier busy");
                    return;
                }
            };
            // The verifier does blocking I/O (DB open + token lookup); keep it
            // off the async worker so a slow disk can't stall every other
            // connection, exec stream, and timer on this runtime.
            // The permit moves into the closure so it remains held until the
            // blocking verifier has actually returned, even if this task exits.
            let verdict = tokio::task::spawn_blocking(move || {
                let _permit = verifier_permit;
                verifier.verify(&hello)
            })
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("home: token verifier failed: {e}");
                None
            });
            // Pre-auth phase is over either way; free the slot.
            drop(permit);
            match verdict {
                Some(sandbox) => {
                    tracing::info!("home: sandbox '{sandbox}' registered over iroh");
                    let replaced = conns
                        .lock()
                        .ok()
                        .and_then(|mut m| m.insert(sandbox.clone(), conn.clone()));
                    // A re-register (agent reconnected while its old connection
                    // is still alive at the QUIC level) supersedes the old one.
                    // Close it so it and its watcher don't linger until the idle
                    // timeout; exec streams on it belong to the agent instance
                    // that just redialed, and the pane relay reconnects onto the
                    // new connection. The old watcher's identity guard keeps it
                    // from evicting the replacement.
                    if let Some(old) = replaced
                        && old.stable_id() != conn.stable_id()
                    {
                        tracing::debug!(
                            "home: sandbox '{sandbox}' re-registered; closing superseded connection"
                        );
                        old.close(CLOSE_SUPERSEDED.into(), b"superseded");
                    }
                    let _ = registered_tx.send(sandbox.clone()); // best-effort: waiter may be gone
                    // Evict the registry entry when the connection dies (agent
                    // crash, machine stopped, path lost) so `is_connected` stops
                    // reporting a dead sandbox reachable and the pane path falls
                    // back to ssh. Guard on connection identity so a replacement
                    // from a later re-register isn't evicted by the old close.
                    let watch_conns = conns.clone();
                    let watch_conn = conn.clone();
                    tokio::spawn(async move {
                        watch_conn.closed().await;
                        if let Ok(mut m) = watch_conns.lock()
                            && m.get(&sandbox)
                                .is_some_and(|cur| cur.stable_id() == watch_conn.stable_id())
                        {
                            m.remove(&sandbox);
                        }
                    });
                }
                None => {
                    conn.close(2u32.into(), b"unauthorized");
                }
            }
        });
    }
}

/// Bridge the sandbox→compositor half of an exec stream into [`ExecFrame`]s.
///
/// Stops as soon as the consumer drops its frame receiver, even while the
/// sandbox is silent, so a closed pane releases this task and its stream
/// instead of holding them until the whole connection dies.
async fn drive_frames(mut recv: RecvStream, frames_tx: mpsc::Sender<ExecFrame>) {
    let mut dec = WireDecoder::new();
    loop {
        let next = tokio::select! {
            frame = read_frame(&mut recv, &mut dec) => frame,
            () = frames_tx.closed() => break,
        };
        match next {
            Ok(Some(Wire::Stdout(b))) => {
                if frames_tx.send(ExecFrame::Stdout(b)).await.is_err() {
                    break;
                }
            }
            Ok(Some(Wire::Exit(code))) => {
                let _ = frames_tx.send(ExecFrame::Exit(code)).await; // best-effort: caller may have dropped the stream
                break;
            }
            Ok(Some(_)) => {} // ignore stray control frames on this half
            Ok(None) | Err(_) => break,
        }
    }
}

/// Encode an [`ExecReq`], refusing one the agent's decoder would reject as over
/// [`MAX_WIRE_PAYLOAD`] (a huge argv/env) with a clear error instead of an
/// opaque stream teardown.
fn encode_exec_request(req: ExecReq) -> Result<Vec<u8>> {
    encode(&Wire::Exec(req)).map_err(|error| match error {
        WireError::PayloadTooLarge(len) => anyhow!(
            "exec request too large: {len} bytes encoded, limit {MAX_WIRE_PAYLOAD} (shrink argv/env)"
        ),
        other => anyhow!("encode exec request: {other}"),
    })
}

/// Bridge the compositor→sandbox half: [`ExecControl`] messages → wire frames.
async fn drive_control(mut send: SendStream, mut control_rx: mpsc::Receiver<ExecControl>) {
    while let Some(ctl) = control_rx.recv().await {
        let w = match ctl {
            ExecControl::Stdin(b) => Wire::Stdin(b),
            ExecControl::Resize { cols, rows } => Wire::Resize { cols, rows },
            ExecControl::Close => Wire::Close,
        };
        let closing = matches!(w, Wire::Close);
        // An oversized frame would make the agent's decoder tear the stream
        // down; stop here just as for a failed write.
        let Ok(frame) = encode(&w) else {
            break;
        };
        if send.write_all(&frame).await.is_err() {
            break;
        }
        if closing {
            let _ = send.finish(); // best-effort: peer may be gone
            break;
        }
    }
}

/// Read the next [`Wire`] frame from an iroh recv stream, or `None` at end.
async fn read_frame(recv: &mut RecvStream, dec: &mut WireDecoder) -> Result<Option<Wire>> {
    loop {
        if let Some(w) = dec.next_frame()? {
            return Ok(Some(w));
        }
        let mut buf = [0u8; 16 * 1024];
        match recv.read(&mut buf).await.context("read frame")? {
            None => return Ok(dec.next_frame()?),
            Some(0) => continue,
            Some(n) => dec.push(&buf[..n]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn oversized_exec_request_reports_too_large() {
        let req = ExecReq {
            argv: vec!["/bin/sh".into()],
            tty: true,
            cols: 80,
            rows: 24,
            env: vec![("BIG".into(), "x".repeat(MAX_WIRE_PAYLOAD))],
            cwd: None,
        };
        let error = encode_exec_request(req).expect_err("oversized exec must be refused");
        assert!(
            error.to_string().contains("exec request too large"),
            "{error}"
        );

        let small = ExecReq {
            argv: vec!["/bin/sh".into()],
            tty: true,
            cols: 80,
            rows: 24,
            env: Vec::new(),
            cwd: None,
        };
        assert!(encode_exec_request(small).is_ok());
    }

    /// Bind a local, relay-free iroh endpoint for the test (offline loopback).
    async fn local_endpoint() -> iroh::Endpoint {
        iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .expect("bind local endpoint")
    }

    /// Poll `f` until it returns true or the deadline passes.
    async fn wait_until(mut f: impl FnMut() -> bool, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        f()
    }

    /// Dial `home` and send a `Hello` for `sandbox`, returning the connection.
    async fn dial_addr_and_hello(
        dialer: &iroh::Endpoint,
        home: iroh::EndpointAddr,
        sandbox: &str,
    ) -> Connection {
        let conn = dialer.connect(home, ALPN).await.expect("dial home");
        let (mut send, _recv) = conn.open_bi().await.expect("open bi");
        send.write_all(
            &encode(&Wire::Hello(Hello {
                token: "tok".into(),
                sandbox: sandbox.into(),
            }))
            .expect("hello fits"),
        )
        .await
        .expect("send hello");
        send.finish().expect("finish hello");
        conn
    }

    /// Regression (THE-3438): a sandbox that re-registers while its old
    /// connection is still alive must not leave the superseded connection (and
    /// its watcher) open until the idle timeout. The home closes the old one
    /// with the "superseded" code and keeps the new one registered.
    #[tokio::test]
    async fn reregister_closes_superseded_connection() {
        let verifier: Arc<dyn TokenVerifier> =
            Arc::new(FnVerifier(|h: &Hello| Some(h.sandbox.clone())));
        let (home, mut registered) = IrohHome::serve(local_endpoint().await, verifier);

        let dialer_old = local_endpoint().await;
        let old = dial_addr_and_hello(&dialer_old, home.addr(), "wt-re").await;
        let first = tokio::time::timeout(Duration::from_secs(5), registered.recv())
            .await
            .expect("first registration timed out");
        assert_eq!(first.as_deref(), Some("wt-re"));

        // Same sandbox dials again (agent restart) while `old` is still alive.
        let dialer_new = local_endpoint().await;
        let new = dial_addr_and_hello(&dialer_new, home.addr(), "wt-re").await;
        let second = tokio::time::timeout(Duration::from_secs(5), registered.recv())
            .await
            .expect("second registration timed out");
        assert_eq!(second.as_deref(), Some("wt-re"));

        // The superseded connection is closed by the home, promptly.
        let reason = tokio::time::timeout(Duration::from_secs(5), old.closed())
            .await
            .expect("superseded connection was left open");
        match reason {
            iroh::endpoint::ConnectionError::ApplicationClosed(close) => {
                assert_eq!(close.error_code, CLOSE_SUPERSEDED.into());
            }
            other => panic!("unexpected close reason: {other:?}"),
        }

        // The replacement stays registered and open: the old watcher's
        // identity guard must not evict it.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(home.is_connected("wt-re"));
        assert!(new.close_reason().is_none(), "replacement must stay open");
    }

    /// Regression (THE-3438): pre-auth connections are capped. With every
    /// pending-handshake slot held by a silent peer, a further incoming
    /// connection is refused instead of pinning another task + Connection; once
    /// the silent peer authenticates its slot frees and new dials succeed.
    #[tokio::test]
    async fn pending_handshake_cap_refuses_excess_connections() {
        let verifier: Arc<dyn TokenVerifier> =
            Arc::new(FnVerifier(|h: &Hello| Some(h.sandbox.clone())));
        // Long timeout so only authentication (not expiry) frees the slot.
        let (home, mut registered) = IrohHome::serve_with_limits(
            local_endpoint().await,
            verifier,
            Duration::from_secs(60),
            1,
        );

        // Occupy the single slot: complete the QUIC handshake, send nothing.
        let dialer_a = local_endpoint().await;
        let a = dialer_a.connect(home.addr(), ALPN).await.expect("dial a");
        let (mut a_send, _a_recv) = a.open_bi().await.expect("open bi a");

        // A second pre-auth connection is refused while the slot is held.
        let dialer_b = local_endpoint().await;
        let b =
            tokio::time::timeout(Duration::from_secs(5), dialer_b.connect(home.addr(), ALPN)).await;
        assert!(
            matches!(b, Ok(Err(_))),
            "an excess connection must be refused before the deadline, got {b:?}"
        );

        // `a` authenticates; its slot frees.
        a_send
            .write_all(
                &encode(&Wire::Hello(Hello {
                    token: "tok".into(),
                    sandbox: "wt-a".into(),
                }))
                .expect("hello fits"),
            )
            .await
            .expect("send hello a");
        a_send.finish().expect("finish hello a");
        let reg = tokio::time::timeout(Duration::from_secs(5), registered.recv())
            .await
            .expect("registration a timed out");
        assert_eq!(reg.as_deref(), Some("wt-a"));

        // Now a fresh dial is admitted and can register.
        let dialer_c = local_endpoint().await;
        let _c = dial_addr_and_hello(&dialer_c, home.addr(), "wt-c").await;
        let reg = tokio::time::timeout(Duration::from_secs(5), registered.recv())
            .await
            .expect("registration c timed out");
        assert_eq!(reg.as_deref(), Some("wt-c"));
        assert!(home.is_connected("wt-a"));
    }

    /// Regression: a peer that completes the QUIC handshake but never sends its
    /// `Hello` must NOT pin the accept task + connection forever. With a short
    /// injected handshake timeout the home closes the pre-auth connection, which
    /// the dialer observes via `closed()`. The sandbox never registers.
    #[tokio::test]
    async fn handshake_timeout_closes_stalled_pre_auth_connection() {
        // Verifier would accept, but the dialer never gets far enough to be checked.
        let verifier: Arc<dyn TokenVerifier> =
            Arc::new(FnVerifier(|_h: &Hello| Some("wt-stall".to_string())));
        let (home, mut registered) = IrohHome::serve_with_limits(
            local_endpoint().await,
            verifier,
            Duration::from_millis(300),
            MAX_PENDING_HANDSHAKES,
        );
        let home_addr = home.addr();

        // Dial and complete the QUIC handshake, then open the handshake stream but
        // deliberately never write a Hello.
        let dialer = local_endpoint().await;
        let conn = dialer.connect(home_addr, ALPN).await.expect("dial home");
        let (_stalled_send, _stalled_recv) = conn.open_bi().await.expect("open bi");

        // The home must close our connection once the handshake timeout elapses.
        let closed = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
        assert!(
            closed.is_ok(),
            "home did not close the stalled pre-auth connection within the timeout"
        );

        // And no registration ever fired.
        let reg = tokio::time::timeout(Duration::from_millis(200), registered.recv()).await;
        assert!(reg.is_err(), "a stalled dialer must never register");
        assert!(!home.is_connected("wt-stall"));
    }

    #[tokio::test]
    async fn open_exec_rejects_oversized_request_before_waiting_for_stream_credit() {
        let verifier: Arc<dyn TokenVerifier> =
            Arc::new(FnVerifier(|hello: &Hello| Some(hello.sandbox.clone())));
        let (home, mut registered) = IrohHome::serve(local_endpoint().await, verifier);
        let dialer = local_endpoint().await;
        let conn = dialer.connect(home.addr(), ALPN).await.expect("dial home");
        let (mut send, _recv) = conn.open_bi().await.expect("open hello stream");
        send.write_all(
            &encode(&Wire::Hello(Hello {
                token: "tok".into(),
                sandbox: "wt-large-exec".into(),
            }))
            .expect("hello fits"),
        )
        .await
        .expect("send hello");
        send.finish().expect("finish hello");
        tokio::time::timeout(Duration::from_secs(5), registered.recv())
            .await
            .expect("registration timed out")
            .expect("registered channel closed");

        // Exhaust the home side's bidirectional stream credit and leave the
        // streams open. A later open_bi would wait for peer stream capacity.
        let home_conn = home
            .conns
            .lock()
            .expect("registry lock")
            .get("wt-large-exec")
            .cloned()
            .expect("registered connection");
        let mut held_streams = Vec::new();
        let mut stream_credit_waited = false;
        for _ in 0..1024 {
            match tokio::time::timeout(Duration::from_millis(100), home_conn.open_bi()).await {
                Ok(Ok(streams)) => held_streams.push(streams),
                Ok(Err(_)) => break,
                Err(_) => {
                    stream_credit_waited = true;
                    break;
                }
            }
        }
        assert!(
            stream_credit_waited,
            "fixture did not exhaust bidirectional stream credit"
        );

        let result = tokio::time::timeout(
            Duration::from_millis(200),
            home.open_exec(
                "wt-large-exec",
                ExecSpec {
                    argv: vec!["/bin/sh".into()],
                    tty: true,
                    cols: 80,
                    rows: 24,
                    env: vec![("BIG".into(), "x".repeat(MAX_WIRE_PAYLOAD))],
                    cwd: None,
                },
            ),
        )
        .await;
        let error = match result {
            Err(_) => panic!("oversized request waited for stream credit"),
            Ok(Err(error)) => error,
            Ok(Ok(_)) => panic!("oversized request unexpectedly opened an exec session"),
        };
        assert!(
            error.to_string().contains("exec request too large"),
            "unexpected error: {error:#}"
        );

        drop(held_streams);
    }

    /// Dial `home`, send a Hello for `sandbox`, and return the live connection.
    async fn dial_home_and_hello(
        dialer: &iroh::Endpoint,
        home: &IrohHome,
        sandbox: &str,
    ) -> Connection {
        let conn = dialer.connect(home.addr(), ALPN).await.expect("dial home");
        let (mut send, _recv) = conn.open_bi().await.expect("open bi");
        send.write_all(
            &encode(&Wire::Hello(Hello {
                token: "tok".into(),
                sandbox: sandbox.into(),
            }))
            .expect("hello fits"),
        )
        .await
        .expect("send hello");
        send.finish().expect("finish hello");
        conn
    }

    /// Regression: the token verifier does blocking I/O (the production impl
    /// opens the DB), so it must run on the blocking pool. Run inline on the
    /// (single-threaded) test runtime it would starve every other task: here
    /// the verifier waits for a signal that only another async task can send,
    /// so an inline call never sees it and rejects the sandbox.
    #[tokio::test]
    async fn token_verifier_runs_off_the_async_worker() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc as std_mpsc;

        let entered = Arc::new(AtomicBool::new(false));
        let (go_tx, go_rx) = std_mpsc::channel::<()>();
        let go_rx = Mutex::new(go_rx);
        let verifier_entered = entered.clone();
        let verifier: Arc<dyn TokenVerifier> = Arc::new(FnVerifier(move |h: &Hello| {
            verifier_entered.store(true, Ordering::SeqCst);
            let got = go_rx
                .lock()
                .expect("verifier signal lock")
                .recv_timeout(Duration::from_secs(2));
            got.ok().map(|()| h.sandbox.clone())
        }));
        let (home, mut registered) = IrohHome::serve(local_endpoint().await, verifier);

        // Releases the verifier once it is blocked. This can only run while
        // the verifier blocks if the verifier is not occupying the runtime.
        let releaser = tokio::spawn(async move {
            while !entered.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // The receiver lives in the verifier, which the home keeps alive.
            go_tx.send(()).expect("verifier signal receiver alive");
        });

        let dialer = local_endpoint().await;
        let _conn = dial_home_and_hello(&dialer, &home, "wt-blocking").await;
        let sandbox = tokio::time::timeout(Duration::from_secs(10), registered.recv())
            .await
            .expect("registration timed out: verifier blocked the async runtime")
            .expect("registered channel closed");
        assert_eq!(sandbox, "wt-blocking");
        assert!(home.is_connected("wt-blocking"));
        releaser.abort();
    }

    /// Regression: a stalled verifier must not fill Tokio's blocking pool or
    /// leave verifier jobs queued without a bound. Capacity returns after a
    /// blocking verifier exits so a later authenticated peer can be checked.
    #[tokio::test]
    async fn stalled_token_verifiers_are_bounded_and_capacity_recovers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc as std_mpsc;

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = std_mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let verifier_active = active.clone();
        let verifier_peak = peak.clone();
        let verifier_entered = entered.clone();
        let verifier: Arc<dyn TokenVerifier> = Arc::new(FnVerifier(move |h: &Hello| {
            let current = verifier_active.fetch_add(1, Ordering::SeqCst) + 1;
            verifier_peak.fetch_max(current, Ordering::SeqCst);
            verifier_entered.fetch_add(1, Ordering::SeqCst);
            let released = release_rx
                .lock()
                .expect("verifier release lock")
                .recv_timeout(Duration::from_secs(10));
            verifier_active.fetch_sub(1, Ordering::SeqCst);
            released.ok().map(|()| h.sandbox.clone())
        }));
        let (home, _registered) = IrohHome::serve(local_endpoint().await, verifier);
        let dialer = local_endpoint().await;

        let _first = dial_home_and_hello(&dialer, &home, "wt-verifier-1").await;
        let _second = dial_home_and_hello(&dialer, &home, "wt-verifier-2").await;
        assert!(
            wait_until(
                || entered.load(Ordering::SeqCst) == MAX_CONCURRENT_TOKEN_VERIFIERS,
                Duration::from_secs(5),
            )
            .await,
            "both verifier slots should become occupied"
        );

        let rejected = dial_home_and_hello(&dialer, &home, "wt-verifier-rejected").await;
        let closed = tokio::time::timeout(Duration::from_secs(5), rejected.closed()).await;
        assert!(
            closed.is_ok(),
            "connection should be rejected when verifier slots are full"
        );
        assert_eq!(
            entered.load(Ordering::SeqCst),
            MAX_CONCURRENT_TOKEN_VERIFIERS
        );
        assert_eq!(peak.load(Ordering::SeqCst), MAX_CONCURRENT_TOKEN_VERIFIERS);

        release_tx
            .send(())
            .expect("stalled verifier receiver alive");
        assert!(
            wait_until(
                || active.load(Ordering::SeqCst) == MAX_CONCURRENT_TOKEN_VERIFIERS - 1,
                Duration::from_secs(5),
            )
            .await,
            "released verifier should leave one slot occupied"
        );
        let recovery_deadline = Instant::now() + Duration::from_secs(5);
        let mut recovery_attempt = 0;
        while entered.load(Ordering::SeqCst) < MAX_CONCURRENT_TOKEN_VERIFIERS + 1
            && Instant::now() < recovery_deadline
        {
            let sandbox = format!("wt-verifier-recovered-{recovery_attempt}");
            let recovered = dial_home_and_hello(&dialer, &home, &sandbox).await;
            if !wait_until(
                || entered.load(Ordering::SeqCst) == MAX_CONCURRENT_TOKEN_VERIFIERS + 1,
                Duration::from_millis(250),
            )
            .await
            {
                let closed = tokio::time::timeout(Duration::from_secs(1), recovered.closed()).await;
                assert!(
                    closed.is_ok(),
                    "peer without a verifier slot should be rejected"
                );
            }
            recovery_attempt += 1;
        }
        assert!(
            entered.load(Ordering::SeqCst) == MAX_CONCURRENT_TOKEN_VERIFIERS + 1,
            "a later peer should enter verification after capacity is released"
        );
        assert_eq!(peak.load(Ordering::SeqCst), MAX_CONCURRENT_TOKEN_VERIFIERS);

        release_tx
            .send(())
            .expect("stalled verifier receiver alive");
        release_tx
            .send(())
            .expect("stalled verifier receiver alive");
    }

    /// Regression: dropping an `ExecSession` while the sandbox is silent must
    /// release the frame pump and its recv stream. Before the fix the pump sat
    /// in `read` until the sandbox wrote again, so the sandbox's send half was
    /// never stopped and the task + stream lived as long as the connection.
    #[tokio::test]
    async fn dropped_exec_session_stops_the_silent_stream() {
        let verifier: Arc<dyn TokenVerifier> =
            Arc::new(FnVerifier(|h: &Hello| Some(h.sandbox.clone())));
        let (home, mut registered) = IrohHome::serve(local_endpoint().await, verifier);
        let dialer = local_endpoint().await;
        let conn = dial_home_and_hello(&dialer, &home, "wt-exec").await;
        tokio::time::timeout(Duration::from_secs(5), registered.recv())
            .await
            .expect("registration timed out")
            .expect("registered channel closed");

        let session = home
            .open_exec(
                "wt-exec",
                ExecSpec {
                    argv: vec!["sh".into()],
                    tty: true,
                    cols: 80,
                    rows: 24,
                    env: Vec::new(),
                    cwd: None,
                },
            )
            .await
            .expect("open exec");

        // Act as the agent: accept the exec stream and read the request, then
        // stay silent (never write output or an exit).
        let (agent_send, mut agent_recv) =
            tokio::time::timeout(Duration::from_secs(5), conn.accept_bi())
                .await
                .expect("accept exec stream timed out")
                .expect("accept exec stream");
        let mut dec = WireDecoder::new();
        let req = tokio::time::timeout(
            Duration::from_secs(5),
            read_frame(&mut agent_recv, &mut dec),
        )
        .await
        .expect("read exec request timed out")
        .expect("read exec request");
        assert!(matches!(req, Some(Wire::Exec(_))), "{req:?}");

        drop(session);

        let stopped = tokio::time::timeout(Duration::from_secs(5), agent_send.stopped()).await;
        assert!(
            matches!(stopped, Ok(Ok(Some(_)))),
            "home kept reading a silent exec stream after its session was dropped"
        );
    }

    /// Regression: when a registered sandbox's connection dies, the registry must
    /// evict it so `is_connected` stops reporting a dead sandbox reachable (which
    /// would keep the pane path on iroh instead of falling back to ssh).
    #[tokio::test]
    async fn dead_connection_is_evicted_from_registry() {
        let verifier: Arc<dyn TokenVerifier> =
            Arc::new(FnVerifier(|h: &Hello| Some(h.sandbox.clone())));
        let (home, mut registered) = IrohHome::serve(local_endpoint().await, verifier);
        let home_addr = home.addr();

        // Dial + send a valid Hello so the home registers us.
        let dialer = local_endpoint().await;
        let conn = dialer.connect(home_addr, ALPN).await.expect("dial home");
        let (mut send, _recv) = conn.open_bi().await.expect("open bi");
        send.write_all(
            &encode(&Wire::Hello(Hello {
                token: "tok".into(),
                sandbox: "wt-dead".into(),
            }))
            .expect("hello fits"),
        )
        .await
        .expect("send hello");
        send.finish().expect("finish hello");

        let sandbox = tokio::time::timeout(Duration::from_secs(5), registered.recv())
            .await
            .expect("registration timed out")
            .expect("registered channel closed");
        assert_eq!(sandbox, "wt-dead");
        assert!(home.is_connected("wt-dead"), "should be registered");

        // Gracefully close the connection from the sandbox side. Keep the dialer
        // endpoint alive so the CONNECTION_CLOSE frame actually transmits (dropping
        // it immediately would abort the in-flight close, leaving the home to learn
        // only via the much-longer idle timeout).
        conn.close(0u32.into(), b"agent gone");

        // The watcher must evict the dead entry so is_connected flips to false.
        let evicted = wait_until(|| !home.is_connected("wt-dead"), Duration::from_secs(5)).await;
        assert!(
            evicted,
            "dead connection was not evicted; is_connected still reports it reachable"
        );
    }
}
