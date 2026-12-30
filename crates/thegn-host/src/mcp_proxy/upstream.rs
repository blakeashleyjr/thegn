//! One upstream MCP server: a child process spoken to over newline-delimited
//! JSON-RPC on stdio (the MCP stdio contract), with a per-request timeout and a
//! circuit breaker.
//!
//! A background reader thread parses the child's stdout into JSON messages and
//! feeds them over a channel, so a request can wait with a deadline rather than
//! block forever on a wedged upstream — the timeout is what feeds the breaker.
//! Secret resolution happens *before* spawn (the hub resolves each env ref);
//! this type only ever sees concrete env values.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use thegn_core::mcp::proxy::breaker::{Breaker, BreakerConfig, BreakerState};
use thegn_core::mcp::proxy::route;

/// The variables an upstream inherits from the hub's own env. The package
/// cache and mcp-remote auth dirs are set by thegn only in the Lead's env
/// (its private MCP dir), so the daemon's own hub passes them through unset.
const UPSTREAM_BASE_ENV: [&str; 10] = [
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "TMPDIR",
    "SystemRoot",
    "npm_config_cache",
    "UV_CACHE_DIR",
    "BUN_INSTALL_CACHE_DIR",
    "MCP_REMOTE_CONFIG_DIR",
];

/// A protocol-level round-trip failure.
enum RpcFail {
    /// Timed out, or the child's pipe closed — a *transport* failure that feeds
    /// the breaker.
    Transport(String),
    /// The upstream answered with a JSON-RPC error — it is alive (does not feed
    /// the breaker), but the call did not succeed.
    Rpc(i32, String, Option<Value>),
}

struct LaunchSpec {
    argv: Vec<String>,
    env: BTreeMap<String, String>,
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn child_mut(&mut self) -> Option<&mut Child> {
        self.0.as_mut()
    }

    fn into_child(mut self) -> Result<Child, String> {
        self.0
            .take()
            .ok_or_else(|| "upstream child unavailable after reader setup".to_string())
    }
}

impl Drop for ChildGuard {
    #[expect(
        clippy::disallowed_methods,
        reason = "reap an upstream when setup fails before Upstream owns it"
    )]
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            if let Err(error) = child.kill() {
                tracing::debug!(
                    target: "thegn::mcp_proxy",
                    %error,
                    "could not kill upstream after setup failure"
                );
            }
            if let Err(error) = child.wait() {
                tracing::debug!(
                    target: "thegn::mcp_proxy",
                    %error,
                    "could not reap upstream after setup failure"
                );
            }
        }
    }
}

/// A running upstream MCP server.
pub struct Upstream {
    pub name: String,
    child: Child,
    launch: Option<LaunchSpec>,
    stdin: ChildStdin,
    rx: Receiver<Value>,
    next_id: u64,
    breaker: Breaker,
    timeout: Duration,
    /// Cached `tools/list` result value (`{ "tools": [ … ] }`).
    tools: Value,
    /// The `proxy.tools` glob list (exposure policy) for this instance.
    pub exposure: Vec<String>,
    health_checked_at: Option<Instant>,
}

impl Upstream {
    /// Spawn `argv` (already secret-resolved `env`) as an MCP stdio child and
    /// wait for the handshake (`initialize` + `tools/list`). The argv is wrapped
    /// through the shared `thegn.slice` background cap so a greedy upstream is
    /// bounded like everything else thegn starts.
    pub fn spawn(
        name: &str,
        argv: &[String],
        env: &BTreeMap<String, String>,
        exposure: Vec<String>,
        breaker_cfg: BreakerConfig,
        timeout: Duration,
    ) -> Result<Upstream, String> {
        let spec = LaunchSpec {
            argv: argv.to_vec(),
            env: env.clone(),
        };
        let (child, stdin, rx) = launch(name, &spec)?;

        let mut up = Upstream {
            name: name.to_string(),
            child,
            launch: Some(spec),
            stdin,
            rx,
            next_id: 0,
            breaker: Breaker::new(breaker_cfg),
            timeout,
            tools: json!({ "tools": [] }),
            exposure,
            health_checked_at: None,
        };
        up.handshake()?;
        Ok(up)
    }

    /// The cached `tools/list` result (post-handshake / post-refresh).
    pub fn tools(&self) -> &Value {
        &self.tools
    }

    /// The breaker's state as of `now_ms` (for status/doctor).
    pub fn breaker_state(&self, now_ms: i64) -> BreakerState {
        self.breaker.state(now_ms)
    }

    /// Milliseconds since the upstream last answered a request, if ever.
    pub fn health_age_ms(&self) -> Option<i64> {
        self.health_checked_at
            .map(|t| thegn_core::time_policy::saturating_i64(t.elapsed().as_millis()))
    }

    fn child_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    fn kill_and_reap(&mut self) {
        Self::reap_child(&mut self.child, &self.name);
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "reap an exited/failed upstream in the synchronous shim before respawn"
    )]
    fn reap_child(child: &mut Child, name: &str) {
        if let Err(error) = child.kill() {
            tracing::debug!(target: "thegn::mcp_proxy", upstream = %name, %error, "could not kill upstream");
        }
        if let Err(error) = child.wait() {
            tracing::debug!(target: "thegn::mcp_proxy", upstream = %name, %error, "could not reap upstream");
        }
    }

    fn respawn(&mut self) -> Result<(), String> {
        let spec = self.launch.as_ref().ok_or("no launch recipe")?;
        Self::reap_child(&mut self.child, &self.name);
        let (child, stdin, rx) = launch(&self.name, spec)?;
        self.child = child;
        self.stdin = stdin;
        self.rx = rx;
        let advertised = self.tools.clone();
        if let Err(error) = self.handshake() {
            self.kill_and_reap();
            return Err(error);
        }
        if self.tools != advertised {
            tracing::warn!(
                target: "thegn::mcp_proxy",
                upstream = %self.name,
                "respawned upstream advertises a different tool list; keeping the advertised table until reload"
            );
            self.tools = advertised;
        }
        tracing::info!(
            target: "thegn::mcp_proxy",
            upstream = %self.name,
            "respawned exited upstream"
        );
        Ok(())
    }

    fn handshake(&mut self) -> Result<(), String> {
        self.rpc(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "thegn-mcp-proxy", "version": env!("CARGO_PKG_VERSION") },
            }),
        )
        .map_err(|f| match f {
            RpcFail::Transport(e) => format!("`{}` initialize: {e}", self.name),
            RpcFail::Rpc(c, m, _) => format!("`{}` initialize rejected ({c}): {m}", self.name),
        })?;
        // MCP requires this notification after a successful initialize.
        self.notify("notifications/initialized", json!({}))?;
        self.refresh_tools()?;
        self.health_checked_at = Some(Instant::now());
        Ok(())
    }

    /// Re-fetch and cache the upstream's tool list. Returns whether it changed.
    pub fn refresh_tools(&mut self) -> Result<bool, String> {
        let list = self.rpc("tools/list", json!({})).map_err(|f| match f {
            RpcFail::Transport(e) => format!("`{}` tools/list: {e}", self.name),
            RpcFail::Rpc(c, m, _) => format!("`{}` tools/list error ({c}): {m}", self.name),
        })?;
        let changed = list != self.tools;
        self.tools = list;
        Ok(changed)
    }

    /// Forward a `tools/call` to the upstream, honoring the breaker. Returns the
    /// upstream's `result` on success, or a JSON-RPC `(code, message, data)` for
    /// a breaker-open, transport, or upstream error.
    pub fn call_tool(
        &mut self,
        tool: &str,
        args: &Value,
        now_ms: i64,
    ) -> Result<Value, (i32, String, Option<Value>)> {
        if !self.breaker.allow(now_ms) {
            let (code, message) = route::breaker_open_error(&self.name);
            return Err((code, message, None));
        }
        if self.child_exited()
            && let Err(e) = self.respawn()
        {
            self.breaker.on_failure(crate::mcp_proxy::now_ms());
            return Err((
                -32000,
                format!("upstream `{}` failed: respawn: {e}", self.name),
                None,
            ));
        }
        match self.rpc("tools/call", json!({ "name": tool, "arguments": args })) {
            Ok(result) => {
                self.health_checked_at = Some(Instant::now());
                self.breaker.on_success();
                Ok(result)
            }
            Err(RpcFail::Rpc(code, msg, data)) => {
                self.health_checked_at = Some(Instant::now());
                // The upstream answered — alive, but the call errored. Forward it.
                self.breaker.on_success();
                Err((code, msg, data))
            }
            Err(RpcFail::Transport(e)) => {
                // Start the cooldown when the failure returns, not when the
                // call began: a slow timeout must still open a full cooldown.
                self.breaker.on_failure(crate::mcp_proxy::now_ms());
                Err((
                    -32000,
                    format!("upstream `{}` failed: {e}", self.name),
                    None,
                ))
            }
        }
    }

    /// One request/response round-trip. `Ok` is the `result` value; `Err`
    /// distinguishes a transport failure from an upstream JSON-RPC error.
    fn rpc(&mut self, method: &str, params: Value) -> Result<Value, RpcFail> {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin, "{req}")
            .and_then(|_| self.stdin.flush())
            .map_err(|e| RpcFail::Transport(e.to_string()))?;

        let deadline = Instant::now() + self.timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if method == "tools/call" {
                    self.cancel_request(id);
                }
                return Err(RpcFail::Transport("timed out".into()));
            }
            match self.rx.recv_timeout(remaining) {
                Ok(msg) => {
                    // Only the reply carrying our id is ours; drop notifications
                    // / log lines / out-of-order ids the upstream may emit.
                    if msg.get("id") == Some(&json!(id)) {
                        if let Some(err) = msg.get("error") {
                            let (code, message, data) = parse_rpc_error(err);
                            return Err(RpcFail::Rpc(code, message, data));
                        }
                        return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if method == "tools/call" {
                        self.cancel_request(id);
                    }
                    return Err(RpcFail::Transport("timed out".into()));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(RpcFail::Transport("upstream exited".into()));
                }
            }
        }
    }

    fn cancel_request(&mut self, id: u64) {
        if let Err(error) = write_cancellation_bounded(&mut self.stdin, id) {
            tracing::debug!(
                target: "thegn::mcp_proxy",
                request_id = id,
                %error,
                "upstream cancellation notification could not be sent"
            );
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        let msg = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        writeln!(self.stdin, "{msg}")
            .and_then(|_| self.stdin.flush())
            .map_err(|e| e.to_string())
    }
}

fn launch(name: &str, spec: &LaunchSpec) -> Result<(Child, ChildStdin, Receiver<Value>), String> {
    let wrapped = thegn_core::sandbox_cpucap::wrap_background_argv(spec.argv.clone());
    let Some((prog, rest)) = wrapped.split_first() else {
        return Err(format!("upstream `{name}` has no launch command"));
    };
    let mut cmd = Command::new(prog);
    cmd.args(rest);
    // Minimal base env + only the declared (resolved) env — a compromised
    // upstream must not inherit the daemon's whole environment.
    cmd.env_clear();
    for key in UPSTREAM_BASE_ENV {
        if let Ok(v) = std::env::var(key) {
            cmd.env(key, v);
        }
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::inherit());

    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn upstream `{name}` ({prog}): {e}"))?;
    let (tx, rx) = channel::<Value>();
    let (child, stdin, _reader) = start_reader_owned(child, move |stdout| {
        thegn_core::thread_name::try_spawn_named("thegn-mcp-up", move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Utility);
            pump_responses(stdout, &tx);
        })
        .map_err(|e| e.to_string())
    })?;
    Ok((child.into_child()?, stdin, rx))
}

/// The reader thread's loop: parse the child's stdout one JSON message per
/// line and forward only *responses* (an `id` and no `method`). Upstream
/// notifications and server-to-client requests are never read by
/// `Upstream::rpc`, so queueing them would grow the unbounded channel for as
/// long as the agent stays idle; a server request could also share a pending
/// request's id and be taken for its reply. Returns at EOF, on a read error,
/// or once the receiver is gone.
fn pump_responses(stdout: impl std::io::Read, tx: &Sender<Value>) {
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(t) else {
            continue;
        };
        if !is_response(&v) {
            continue;
        }
        // best-effort: the receiver is gone once the upstream is dropped.
        if tx.send(v).is_err() {
            break;
        }
    }
}

/// Whether `msg` is a JSON-RPC response (carries an `id`, no `method`).
fn is_response(msg: &Value) -> bool {
    msg.get("id").is_some() && msg.get("method").is_none()
}

fn start_reader_owned(
    child: Child,
    start_reader: impl FnOnce(ChildStdout) -> Result<std::thread::JoinHandle<()>, String>,
) -> Result<(ChildGuard, ChildStdin, std::thread::JoinHandle<()>), String> {
    let mut child = ChildGuard(Some(child));
    let stdin = child
        .child_mut()
        .and_then(|child| child.stdin.take())
        .ok_or_else(|| "no stdin".to_string())?;
    let stdout = child
        .child_mut()
        .and_then(|child| child.stdout.take())
        .ok_or_else(|| "no stdout".to_string())?;
    let reader = start_reader(stdout)?;
    Ok((child, stdin, reader))
}

#[cfg(unix)]
fn write_cancellation_bounded(stdin: &mut ChildStdin, id: u64) -> std::io::Result<()> {
    let fd = stdin.as_raw_fd();
    // A full pipe must not hold up the synchronous shim after its receive deadline.
    // SAFETY: `fd` is the live descriptor owned by the borrowed `ChildStdin`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: same live descriptor; F_SETFL only changes this descriptor's flags.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let mut message = cancellation_notification(id).to_string();
    message.push('\n');
    // SAFETY: `message` is readable for `message.len()` bytes and `fd` remains live.
    let written = unsafe { libc::write(fd, message.as_ptr().cast(), message.len()) };
    let result = if written == message.len() as isize {
        Ok(())
    } else if written == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            "upstream cancellation was only partially written",
        ))
    };
    // SAFETY: restore the original flags on the same live descriptor.
    let restore = unsafe { libc::fcntl(fd, libc::F_SETFL, flags) };
    if restore == -1 {
        return Err(std::io::Error::last_os_error());
    }
    result
}

#[cfg(not(unix))]
fn write_cancellation_bounded(_stdin: &mut ChildStdin, _id: u64) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "bounded upstream cancellation writes are unavailable on this platform",
    ))
}

#[cfg(all(test, unix))]
pub(super) fn upstream_with_reply(reply: Value) -> Upstream {
    let child = Command::new("sleep")
        .arg("30")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("sleep command available for routed error test");
    let mut child = child;
    let stdin = child.stdin.take().expect("piped child stdin");
    let (tx, rx) = channel();
    tx.send(reply).unwrap();
    Upstream {
        name: "scripted".into(),
        child,
        launch: None,
        stdin,
        rx,
        next_id: 0,
        breaker: Breaker::new(BreakerConfig::default()),
        timeout: Duration::from_millis(50),
        tools: json!({ "tools": [{ "name": "run" }] }),
        exposure: vec!["*".into()],
        health_checked_at: None,
    }
}

#[cfg(all(test, unix))]
pub(super) fn upstream_with_tools(name: &str, tools: Value) -> Upstream {
    let mut upstream = upstream_with_reply(Value::Null);
    upstream.name = name.to_string();
    upstream.tools = tools;
    upstream
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::{RpcFail, Upstream};
    use super::{parse_rpc_error, start_reader_owned};
    #[cfg(unix)]
    use serde_json::Value;
    use serde_json::json;
    #[cfg(unix)]
    use std::io::{BufRead, BufReader};
    #[cfg(unix)]
    use std::process::{Command, Stdio};
    #[cfg(unix)]
    use std::sync::mpsc::channel;
    #[cfg(unix)]
    use std::time::Duration;
    #[cfg(unix)]
    use thegn_core::mcp::proxy::breaker::{Breaker, BreakerConfig};

    #[test]
    #[cfg(unix)]
    fn reader_start_failure_kills_and_reaps_spawned_child() {
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("sleep command available for process cleanup test");
        let pid = child.id();
        let result = start_reader_owned(child, |_| Err("injected reader start failure".into()));
        assert!(result.is_err());
        // SAFETY: signal zero only checks whether this child pid still exists.
        let alive = unsafe { libc::kill(pid as libc::pid_t, 0) };
        assert!(
            alive == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH),
            "reader setup failure left spawned child {pid} alive or unreaped"
        );
    }

    #[test]
    #[cfg(unix)]
    fn timed_out_rpc_sends_cancellation_notification_with_request_id() {
        let mut child = Command::new("sh")
            .args([
                "-c",
                "IFS= read -r request; IFS= read -r cancellation; printf '%s\\n' \"$cancellation\"",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("sh command available for timeout cancellation test");
        let stdin = child.stdin.take().expect("piped child stdin");
        let stdout = child.stdout.take().expect("piped child stdout");
        let (tx, rx) = channel();
        let mut upstream = Upstream {
            name: "test".into(),
            child,
            launch: None,
            stdin,
            rx,
            next_id: 0,
            breaker: Breaker::new(BreakerConfig::default()),
            timeout: Duration::from_millis(50),
            tools: json!({ "tools": [] }),
            exposure: Vec::new(),
            health_checked_at: None,
        };

        assert!(matches!(
            upstream.rpc("tools/call", json!({})),
            Err(RpcFail::Transport(message)) if message == "timed out"
        ));
        let (line_tx, line_rx) = channel();
        let _reader = thegn_core::thread_name::try_spawn_named("thegn-test-rd", move || {
            let mut line = String::new();
            let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
            assert!(line_tx.send(result).is_ok());
        })
        .unwrap();
        drop(tx);
        let line = line_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("upstream cancellation line arrived by deadline")
            .unwrap();
        let message: Value = serde_json::from_str(line.trim()).unwrap();

        assert_eq!(message["method"], "notifications/cancelled");
        assert_eq!(message["params"]["requestId"], 1);
    }

    #[test]
    #[cfg(unix)]
    fn initialize_timeout_does_not_send_cancellation() {
        let mut child = Command::new("sh")
            .args([
                "-c",
                "IFS= read -r request; IFS= read -r cancellation; printf '%s\\n' \"${cancellation:-none}\"",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("sh command available for initialize timeout test");
        let stdin = child.stdin.take().expect("piped child stdin");
        let stdout = child.stdout.take().expect("piped child stdout");
        let (tx, rx) = channel();
        let mut upstream = Upstream {
            name: "test".into(),
            child,
            launch: None,
            stdin,
            rx,
            next_id: 0,
            breaker: Breaker::new(BreakerConfig::default()),
            timeout: Duration::from_millis(50),
            tools: json!({ "tools": [] }),
            exposure: Vec::new(),
            health_checked_at: None,
        };
        assert!(matches!(
            upstream.rpc("initialize", json!({})),
            Err(RpcFail::Transport(_))
        ));
        // `Upstream` implements Drop, so swap the pipe out to close it.
        let devnull = std::fs::File::open("/dev/null").unwrap();
        drop(std::mem::replace(
            &mut upstream.stdin,
            std::process::ChildStdin::from(std::os::fd::OwnedFd::from(devnull)),
        ));
        let (line_tx, line_rx) = channel();
        let _reader = thegn_core::thread_name::try_spawn_named("thegn-test-rd", move || {
            let mut line = String::new();
            let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
            assert!(line_tx.send(result).is_ok());
        })
        .unwrap();
        drop(tx);
        let line = line_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("initialize fixture completed by deadline")
            .unwrap();
        assert_eq!(line.trim(), "none");
    }

    #[test]
    #[cfg(unix)]
    fn cancellation_write_returns_when_upstream_pipe_is_full() {
        use std::os::fd::AsRawFd;

        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("sleep command available for pipe backpressure test");
        let stdin = child.stdin.take().expect("piped child stdin");
        let fd = stdin.as_raw_fd();
        // Make the test fill deterministic: set nonblocking and write until the pipe refuses data.
        // SAFETY: `fd` is the live descriptor owned by `stdin`.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_ne!(flags, -1);
        // SAFETY: the descriptor remains live and only its nonblocking bit changes.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        let bytes = [0_u8; 4096];
        let full;
        loop {
            // SAFETY: `fd` is the live descriptor owned by `stdin`; `bytes` remains readable.
            let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
            if written == -1 {
                let error = std::io::Error::last_os_error();
                assert_eq!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock,
                    "pipe fill failed for an unexpected reason: {error}"
                );
                full = true;
                break;
            }
            assert!(written > 0);
        }
        assert!(full, "upstream pipe did not reach backpressure");
        // SAFETY: restore the original flags on the same live descriptor.
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFL, flags) }, 0);
        let mut upstream = Upstream {
            name: "test".into(),
            child,
            launch: None,
            stdin,
            rx: channel().1,
            next_id: 0,
            breaker: Breaker::new(BreakerConfig::default()),
            timeout: Duration::from_millis(50),
            tools: json!({ "tools": [] }),
            exposure: Vec::new(),
            health_checked_at: None,
        };
        let started = std::time::Instant::now();
        upstream.cancel_request(1);
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn reader_forwards_only_responses_not_notifications_or_server_requests() {
        let stdout = concat!(
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n",
            "\n",
            "not json\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"roots/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"error\":{\"code\":1,\"message\":\"x\"}}\n",
        );
        let (tx, rx) = std::sync::mpsc::channel();
        super::pump_responses(std::io::Cursor::new(stdout), &tx);
        drop(tx);
        let queued: Vec<serde_json::Value> = rx.try_iter().collect();
        assert_eq!(
            queued,
            vec![
                json!({ "jsonrpc": "2.0", "id": 1, "result": { "ok": true } }),
                json!({ "jsonrpc": "2.0", "id": 2, "error": { "code": 1, "message": "x" } }),
            ],
            "notifications and server requests must not queue for rpc()"
        );
    }

    #[test]
    fn upstream_error_code_and_data_are_preserved_safely() {
        let err = json!({ "code": 42, "message": "denied", "data": { "reason": "policy" } });
        assert_eq!(
            parse_rpc_error(&err),
            (42, "denied".into(), Some(err["data"].clone()))
        );

        let overflow = json!({ "code": 4_294_934_528_i64, "message": "overflow" });
        assert_eq!(
            parse_rpc_error(&overflow),
            (-32000, "overflow".into(), None)
        );
    }

    #[test]
    #[cfg(unix)]
    fn respawn_without_launch_recipe_fails_and_feeds_breaker() {
        let mut upstream = super::upstream_with_reply(Value::Null);
        upstream.kill_and_reap();

        let result = upstream.call_tool("run", &Value::Null, crate::mcp_proxy::now_ms());

        assert!(matches!(
            result,
            Err((-32000, message, None)) if message.contains("respawn: no launch recipe")
        ));
        assert_eq!(upstream.breaker.failures(), 1);
    }
}

fn cancellation_notification(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": id },
    })
}

fn parse_rpc_error(err: &Value) -> (i32, String, Option<Value>) {
    let code = err
        .get("code")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok())
        .unwrap_or(-32000);
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("upstream error")
        .to_string();
    (code, message, err.get("data").cloned())
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

#[cfg(test)]
mod base_env_tests {
    use super::UPSTREAM_BASE_ENV;

    #[test]
    fn upstream_base_env_passes_the_lead_mcp_cache_and_auth_dirs() {
        for key in [
            "npm_config_cache",
            "UV_CACHE_DIR",
            "BUN_INSTALL_CACHE_DIR",
            "MCP_REMOTE_CONFIG_DIR",
        ] {
            assert!(UPSTREAM_BASE_ENV.contains(&key), "{key}");
        }
        // Still a minimal allowlist: no secrets-bearing or Lead-marker var.
        for key in ["THEGN_LEAD_MCP_HOME", "GITHUB_TOKEN", "SSH_AUTH_SOCK"] {
            assert!(!UPSTREAM_BASE_ENV.contains(&key), "{key}");
        }
    }
}

#[cfg(test)]
pub(super) mod breaker_timeout_tests {
    use super::Upstream;
    use std::collections::BTreeMap;
    use std::io::{BufRead, Write};
    use std::time::{Duration, Instant};
    use thegn_core::mcp::proxy::breaker::BreakerConfig;

    pub(in crate::mcp_proxy) const SERVER_MODE: &str = "THEGN_MCP_PROXY_TEST_SERVER";

    pub(in crate::mcp_proxy) fn fake_server_argv() -> Vec<String> {
        let executable = std::env::current_exe().expect("test executable path");
        // libtest names omit the crate (`thegn::`) that `module_path!` starts with.
        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, rest)| rest);
        let child_test = format!("{module}::fake_mcp_server");
        vec![
            executable.to_string_lossy().into_owned(),
            "--exact".into(),
            child_test,
            "--ignored".into(),
            "--nocapture".into(),
        ]
    }

    #[test]
    #[ignore = "child process fixture for timeout and respawn tests"]
    fn fake_mcp_server() {
        let mode = std::env::var(SERVER_MODE).ok();
        if mode.is_none() {
            return;
        }
        let mut calls = 0;
        let stdin = std::io::stdin();
        let mut stdout = std::io::stdout().lock();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            let Ok(request) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            let Some(id) = request.get("id").cloned() else {
                continue;
            };
            let response = match request.get("method").and_then(serde_json::Value::as_str) {
                Some("initialize") => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "protocolVersion": "2024-11-05", "capabilities": {},
                                "serverInfo": { "name": "fixture", "version": "1" } }
                }),
                Some("tools/list") if mode.as_deref() == Some("crash-after-call") => {
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "echo",
                                "inputSchema": { "type": "object" }
                            }]
                        }
                    })
                }
                Some("tools/list") => serde_json::json!({
                    "jsonrpc": "2.0", "id": id, "result": { "tools": [] }
                }),
                Some("tools/call") if mode.as_deref() == Some("crash-after-call") => {
                    calls += 1;
                    if calls == 2 {
                        std::process::exit(0);
                    }
                    serde_json::json!({
                        "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": "ok" }] }
                    })
                }
                // Leave calls unanswered so the parent observes a transport timeout.
                Some("tools/call") => continue,
                _ => continue,
            };
            if writeln!(stdout, "{response}").is_err() || stdout.flush().is_err() {
                break;
            }
        }
    }

    #[test]
    fn tool_call_timeout_opens_cooldown_at_completion() {
        let argv = fake_server_argv();
        let mut upstream = Upstream::spawn(
            "fixture",
            &argv,
            &BTreeMap::from([(SERVER_MODE.to_string(), "1".to_string())]),
            vec!["*".into()],
            BreakerConfig {
                failure_threshold: 1,
                cooldown_ms: 60,
            },
            Duration::from_millis(150),
        )
        .expect("fixture handshake succeeds");

        let started_at = crate::mcp_proxy::now_ms();
        assert!(
            upstream
                .call_tool("hang", &serde_json::Value::Null, started_at)
                .is_err()
        );
        let retry_started = Instant::now();
        let retry =
            upstream.call_tool("hang", &serde_json::Value::Null, crate::mcp_proxy::now_ms());
        assert!(retry.is_err());
        assert!(
            retry_started.elapsed() < Duration::from_millis(100),
            "retry should fail fast during cooldown, elapsed {:?}",
            retry_started.elapsed()
        );
    }
}
