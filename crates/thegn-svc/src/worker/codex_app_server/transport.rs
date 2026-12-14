//! Line-delimited JSON-RPC transport to one `codex app-server` process.
//!
//! The app-server speaks "JSON-RPC lite" over stdio: one JSON object per line,
//! no `"jsonrpc"` field (the generated `JSONRPCRequest` schema has only `id`,
//! `method`, `params` and `trace`). Requests carry an `id`; notifications do
//! not; the server also sends its own requests (approvals) that the client
//! answers with a response bearing the server's `id`.
//!
//! [`Transport`] is the seam the provider is written against. [`JsonLineTransport`]
//! is the real implementation over any async byte pair (a local child's stdio,
//! a `sprite exec` session, a Vercel sandbox command stream). Everything is
//! async on tokio, so no blocking I/O reaches the host event loop.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

/// Boxed transport future.
pub type RFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, RpcError>> + Send + 'a>>;

/// A message the server sent that is not a response to one of ours.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Notification {
        method: String,
        params: Value,
    },
    /// A server-initiated request (approval, user input, token refresh, ...).
    /// `id` is kept verbatim: the reply must echo it exactly.
    Request {
        id: Value,
        method: String,
        params: Value,
    },
}

/// Why a call did not produce a result.
#[derive(Debug, Clone, PartialEq)]
pub enum RpcError {
    /// The outcome is unknown: the connection closed, timed out or the
    /// response was lost.
    Transport(String),
    /// The server answered with a JSON-RPC error.
    Remote {
        code: i64,
        message: String,
        data: Option<Value>,
    },
}

/// The client half of an app-server connection.
pub trait Transport: Send + Sync {
    /// Send a request and wait for its response.
    fn call<'a>(&'a self, method: &'a str, params: Value) -> RFuture<'a, Value>;
    /// Send a notification (no response).
    fn notify<'a>(&'a self, method: &'a str, params: Value) -> RFuture<'a, ()>;
    /// Answer a server request. `Err((code, message))` sends a JSON-RPC error.
    fn reply<'a>(&'a self, id: Value, outcome: Result<Value, (i64, String)>) -> RFuture<'a, ()>;
    /// Every notification and server request received since the last drain,
    /// in arrival order.
    fn drain(&self) -> Vec<Incoming>;
    /// Whether the underlying connection can still carry requests.
    fn is_healthy(&self) -> bool {
        true
    }
}

/// Encode a client request line.
pub fn request_line(id: &Value, method: &str, params: &Value) -> String {
    json!({ "id": id, "method": method, "params": params }).to_string()
}

/// Encode a client notification line.
pub fn notification_line(method: &str, params: &Value) -> String {
    json!({ "method": method, "params": params }).to_string()
}

/// Encode a reply to a server request.
pub fn reply_line(id: &Value, outcome: &Result<Value, (i64, String)>) -> String {
    match outcome {
        Ok(result) => json!({ "id": id, "result": result }).to_string(),
        Err((code, message)) => {
            json!({ "id": id, "error": { "code": code, "message": message } }).to_string()
        }
    }
}

/// One decoded server line.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerLine {
    Response {
        id: Value,
        outcome: Result<Value, RpcError>,
    },
    Incoming(Incoming),
}

/// Decode one server line. `None` for a line that is not a JSON-RPC message.
pub fn parse_server_line(line: &str) -> Option<ServerLine> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    let object = value.as_object()?;
    let method = object.get("method").and_then(Value::as_str);
    let id = object.get("id").cloned();
    match (method, id) {
        (Some(method), Some(id)) => Some(ServerLine::Incoming(Incoming::Request {
            id,
            method: method.to_string(),
            params: object.get("params").cloned().unwrap_or(Value::Null),
        })),
        (Some(method), None) => Some(ServerLine::Incoming(Incoming::Notification {
            method: method.to_string(),
            params: object.get("params").cloned().unwrap_or(Value::Null),
        })),
        (None, Some(id)) => {
            let outcome = if let Some(error) = object.get("error") {
                Err(RpcError::Remote {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    data: error.get("data").cloned(),
                })
            } else {
                Ok(object.get("result").cloned().unwrap_or(Value::Null))
            };
            Some(ServerLine::Response { id, outcome })
        }
        (None, None) => None,
    }
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;
type Writer = tokio::sync::Mutex<Pin<Box<dyn AsyncWrite + Send>>>;

struct PendingCleanup {
    pending: Pending,
    id: u64,
}

impl Drop for PendingCleanup {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&self.id);
        }
    }
}

struct WriteCleanup<'a> {
    closed: &'a AtomicBool,
    complete: bool,
}

impl Drop for WriteCleanup<'_> {
    fn drop(&mut self) {
        if !self.complete {
            self.closed.store(true, Ordering::SeqCst);
        }
    }
}

/// [`Transport`] over an async reader/writer pair speaking JSON lines.
pub struct JsonLineTransport {
    writer: Writer,
    pending: Pending,
    incoming: Arc<Mutex<Vec<Incoming>>>,
    closed: Arc<AtomicBool>,
    next_id: AtomicU64,
    timeout: Duration,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for JsonLineTransport {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl JsonLineTransport {
    /// Start reading `reader` on the current tokio runtime. Calls that get no
    /// response within `timeout` fail as [`RpcError::Transport`].
    pub fn new<R, W>(reader: R, writer: W, timeout: Duration) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let incoming = Arc::new(Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let reader = tokio::spawn(read_loop(
            reader,
            pending.clone(),
            incoming.clone(),
            closed.clone(),
        ));
        Self {
            writer: tokio::sync::Mutex::new(Box::pin(writer)),
            pending,
            incoming,
            closed,
            next_id: AtomicU64::new(1),
            timeout,
            reader,
        }
    }

    /// Spawn `command` (for example `sprite exec ... codex app-server`) with
    /// piped stdio and connect to it. The child is killed when the returned
    /// handle is dropped.
    pub fn spawn_child(
        mut command: tokio::process::Command,
        timeout: Duration,
    ) -> std::io::Result<(Self, tokio::process::Child)> {
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("app-server stdout not piped"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("app-server stdin not piped"))?;
        Ok((Self::new(stdout, stdin, timeout), child))
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    async fn write_line(&self, line: String) -> Result<(), RpcError> {
        if self.is_closed() {
            return Err(RpcError::Transport("app-server connection closed".into()));
        }
        let write = async {
            let mut writer = self.writer.lock().await;
            let mut cleanup = WriteCleanup {
                closed: &self.closed,
                complete: false,
            };
            writer.write_all(line.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
            cleanup.complete = true;
            Ok::<(), std::io::Error>(())
        };
        match tokio::time::timeout(self.timeout, write).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.closed.store(true, Ordering::SeqCst);
                Err(RpcError::Transport(format!(
                    "app-server write failed: {error}"
                )))
            }
            Err(_) => {
                self.closed.store(true, Ordering::SeqCst);
                Err(RpcError::Transport("app-server write timed out".into()))
            }
        }
    }
}

async fn read_loop<R: AsyncRead + Unpin>(
    reader: R,
    pending: Pending,
    incoming: Arc<Mutex<Vec<Incoming>>>,
    closed: Arc<AtomicBool>,
) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        match parse_server_line(&line) {
            Some(ServerLine::Response { id, outcome }) => {
                let Some(id) = id.as_u64() else { continue };
                let waiter = pending.lock().ok().and_then(|mut p| p.remove(&id));
                if let Some(waiter) = waiter {
                    // The caller timed out and left: nobody to tell.
                    if waiter.send(outcome).is_err() {
                        tracing::debug!("app-server response arrived after its caller left");
                    }
                }
            }
            Some(ServerLine::Incoming(message)) => {
                if let Ok(mut queue) = incoming.lock() {
                    queue.push(message);
                }
            }
            None => tracing::debug!("ignoring a non JSON-RPC app-server line"),
        }
    }
    closed.store(true, Ordering::SeqCst);
    if let Ok(mut waiters) = pending.lock() {
        for (_, waiter) in waiters.drain() {
            let closed_error = RpcError::Transport("app-server connection closed".into());
            if waiter.send(Err(closed_error)).is_err() {
                tracing::debug!("app-server caller left before the connection closed");
            }
        }
    }
}

impl Transport for JsonLineTransport {
    fn call<'a>(&'a self, method: &'a str, params: Value) -> RFuture<'a, Value> {
        Box::pin(async move {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = oneshot::channel();
            if let Ok(mut pending) = self.pending.lock() {
                pending.insert(id, tx);
            }
            let _cleanup = PendingCleanup {
                pending: self.pending.clone(),
                id,
            };
            let sent = self
                .write_line(request_line(&json!(id), method, &params))
                .await;
            if let Err(error) = sent {
                if let Ok(mut pending) = self.pending.lock() {
                    pending.remove(&id);
                }
                return Err(error);
            }
            match tokio::time::timeout(self.timeout, rx).await {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(_)) => Err(RpcError::Transport("app-server connection closed".into())),
                Err(_) => {
                    if let Ok(mut pending) = self.pending.lock() {
                        pending.remove(&id);
                    }
                    Err(RpcError::Transport(format!("`{method}` timed out")))
                }
            }
        })
    }

    fn notify<'a>(&'a self, method: &'a str, params: Value) -> RFuture<'a, ()> {
        Box::pin(async move { self.write_line(notification_line(method, &params)).await })
    }

    fn reply<'a>(&'a self, id: Value, outcome: Result<Value, (i64, String)>) -> RFuture<'a, ()> {
        Box::pin(async move { self.write_line(reply_line(&id, &outcome)).await })
    }

    fn drain(&self) -> Vec<Incoming> {
        self.incoming
            .lock()
            .map(|mut queue| std::mem::take(&mut *queue))
            .unwrap_or_default()
    }

    fn is_healthy(&self) -> bool {
        !self.is_closed()
    }
}
