//! Run a program and read newline-delimited JSON back from it.
//!
//! Every limit here exists because the program is user-supplied and may be
//! badly behaved: a runaway plugin must not be able to OOM the compositor, pin
//! a CPU, or outlive the fetch that started it.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[cfg(not(unix))]
use std::io::{BufRead, BufReader, Read};

use thegn_core::plugin_api::{Frame, RpcError, RpcErrorCode, RpcMessage, RpcResponse};

/// Longest single line accepted. A plugin that writes more than this is
/// malfunctioning, and buffering it would be the OOM.
pub const MAX_LINE_BYTES: usize = 1 << 20;
/// Most messages accepted from one run.
pub const MAX_LINES: usize = 20_000;
/// Total stdout bytes retained by a one-shot run, including kept junk lines.
pub const MAX_RUN_BYTES: usize = 8 << 20;
/// Bytes of stderr kept for the error message.
pub const MAX_STDERR: usize = 8 << 10;

#[cfg(all(test, unix))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum TestRunFault {
    ObserveExit,
    PipeReceive,
    LeaderExitInterrupted,
}

#[cfg(all(test, unix))]
thread_local! {
    static TEST_RUN_FAULT: std::cell::Cell<Option<TestRunFault>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(all(test, unix))]
fn inject_test_run_fault(fault: TestRunFault) {
    TEST_RUN_FAULT.with(|pending| pending.set(Some(fault)));
}

#[cfg(all(test, unix))]
fn consume_test_run_fault(expected: TestRunFault) -> bool {
    TEST_RUN_FAULT.with(|pending| {
        if pending.get() == Some(expected) {
            pending.set(None);
            true
        } else {
            false
        }
    })
}
/// Maximum UTF-8 bytes in a plugin RPC method name.
const MAX_METHOD_BYTES: usize = 128;
/// Maximum nesting depth of an entire plugin RPC frame, including its envelope.
///
/// Must equal the plugin SDK's frame limit (`thegn-plugin-sdk`, `canonical::decode`),
/// so every frame the SDK writes is one the host reads. The deepest valid `AppView`
/// (twelve nested weighted splits) needs 40 levels inside an `update` frame. It stays
/// well under serde_json's recursion budget of 128.
pub(crate) const MAX_FRAME_DEPTH: usize = 64;
/// Maximum time to wait for a killed leader and its pipe readers to finish.
const READER_GRACE: Duration = Duration::from_millis(500);
/// Let the caller receive the result after the reader reaches its cutoff.
const READER_RECEIVE_MARGIN: Duration = Duration::from_millis(100);
/// Longest run timeout honoured. Larger values (such as `Duration::MAX` meaning
/// "no limit") are clamped so deadline arithmetic on `Instant` cannot overflow
/// and panic; ten years is unbounded for any real plugin run.
const MAX_RUN_TIMEOUT: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);

/// Why a plugin run failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginError {
    /// The program could not be started (not on PATH, not executable).
    Spawn(String),
    /// It exited non-zero. Carries the last [`MAX_STDERR`] bytes of stderr — the detail
    /// `agent_run`'s discard-the-pipes approach throws away.
    Exit { code: Option<i32>, stderr: String },
    /// It ran past its timeout and its process group was killed.
    Timeout(u64),
    /// The run was stopped because its plugin was disabled or the plugin host
    /// stopped; its process group was killed.
    Cancelled,
    /// Its output was not the newline-delimited JSON we asked for.
    Protocol(String),
}

/// Prefix carried by spawn errors that mean the configured executable is
/// absent. The host uses this to stop retrying a permanent one-shot failure.
pub const MISSING_EXECUTABLE_PREFIX: &str = "executable not found: ";

impl std::fmt::Display for PluginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PluginError::Spawn(e) => write!(f, "could not start plugin: {e}"),
            PluginError::Exit { code, stderr } => match code {
                Some(c) => write!(f, "plugin exited {c}: {}", stderr.trim()),
                None => write!(f, "plugin was killed: {}", stderr.trim()),
            },
            PluginError::Timeout(s) => write!(f, "plugin timed out after {s}s"),
            PluginError::Cancelled => {
                write!(f, "plugin run cancelled (plugin disabled or host stopped)")
            }
            PluginError::Protocol(e) => write!(f, "plugin protocol error: {e}"),
        }
    }
}

impl std::error::Error for PluginError {}

fn timeout_error(secs: u64, outcome: RunOutcome) -> PluginError {
    #[cfg(test)]
    LAST_TIMEOUT_OUTCOME.with(|last| last.set(Some(outcome)));
    #[cfg(not(test))]
    tracing::debug!(target: "thegn::plugin", ?outcome, "plugin timeout process-tree outcome");
    PluginError::Timeout(secs)
}

#[cfg(test)]
thread_local! {
    static LAST_TIMEOUT_OUTCOME: std::cell::Cell<Option<RunOutcome>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn last_timeout_outcome() -> Option<RunOutcome> {
    LAST_TIMEOUT_OUTCOME.with(std::cell::Cell::get)
}

/// What one plugin run produced.
#[derive(Debug, Clone, Default)]
pub struct PluginRun {
    /// Messages, in the order they were written.
    pub messages: Vec<RpcMessage>,
    /// Lines that were not valid JSON. Kept rather than discarded so a plugin
    /// author can see what went wrong — a `println!` left in a script is the
    /// single most common mistake.
    pub junk: Vec<String>,
    /// Tail of stderr, capped.
    pub stderr: String,
    /// Whether output was cut off by an output limit.
    pub truncated: bool,
    /// Process and pipe cleanup observed for this run.
    pub outcome: RunOutcome,
}

/// Bounded process-tree cleanup result for a one-shot plugin run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunOutcome {
    /// A live process in the group had to be signalled.
    pub killed: bool,
    /// The direct child was reaped by this run.
    pub reaped: bool,
    /// Both output pipes reached EOF before the drain cutoff.
    pub drained: bool,
    /// A platform reader was abandoned because an inherited pipe stayed open.
    pub abandoned: bool,
    /// Poll calls made by the Unix pipe reader for this run (test diagnostics).
    #[cfg(test)]
    pub poll_calls: usize,
}

/// Consumes a plugin's stdout one line at a time, on the reader thread.
///
/// Streaming is what bounds memory: a sink that decides per line what to keep
/// never holds more than one line of undecided output, where collecting first
/// could otherwise retain [`MAX_LINES`] × [`MAX_LINE_BYTES`].
pub trait NdjsonSink: Send + 'static {
    /// One non-empty, trimmed, lossily-decoded line of at most
    /// [`MAX_LINE_BYTES`]. Return `false` to stop receiving lines; the pipe is
    /// still drained to EOF so the plugin never sees a SIGPIPE.
    fn line(&mut self, text: &str) -> bool;

    /// One non-empty line whose original bytes were not valid UTF-8. The
    /// default preserves the historical lossy behavior for other sinks.
    fn invalid_utf8(&mut self, lossy: &str) -> bool {
        self.line(lossy)
    }
}

/// Why a plugin frame was rejected by the strict one-shot decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameReject {
    Syntax,
    InvalidUtf8,
    NotObject,
    Mixed,
    Method,
    Id,
    ResponseArms,
    ResponseFrame,
    Member,
    Depth,
}

#[cfg(test)]
thread_local! {
    static SECOND_PASS_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn second_pass_decodes_for_test() -> usize {
    SECOND_PASS_DECODES.with(std::cell::Cell::get)
}

#[cfg(test)]
fn reset_second_pass_decodes_for_test() {
    SECOND_PASS_DECODES.with(|passes| passes.set(0));
}

fn deserialize_decoded_value<T: serde::de::DeserializeOwned>(
    value: serde_json::Value,
) -> Result<T, serde_json::Error> {
    #[cfg(test)]
    SECOND_PASS_DECODES.with(|passes| passes.set(passes.get().saturating_add(1)));
    serde_json::from_value(value)
}

/// Decode one canonical RPC frame. One duplicate-aware JSON parse supports
/// classification and typed construction without losing duplicate members.
pub(crate) fn decode_frame(text: &str) -> Result<Frame, FrameReject> {
    use serde::de::{self, MapAccess, SeqAccess, Visitor};
    use serde::{Deserialize, Deserializer};
    use serde_json::Value;
    use std::fmt;

    struct UniqueValue(Value);
    const DUPLICATE_MEMBER_ERROR: &str = "__thegn_duplicate_json_member__";

    impl<'de> Deserialize<'de> for UniqueValue {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            struct UniqueValueVisitor;

            impl<'de> Visitor<'de> for UniqueValueVisitor {
                type Value = UniqueValue;

                fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str("a JSON value without duplicate object members")
                }

                fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                    Ok(UniqueValue(Value::Bool(value)))
                }

                fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                    Ok(UniqueValue(Value::Number(value.into())))
                }

                fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                    Ok(UniqueValue(Value::Number(value.into())))
                }

                fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
                where
                    E: de::Error,
                {
                    let number = serde_json::Number::from_f64(value)
                        .ok_or_else(|| E::custom("invalid JSON number"))?;
                    Ok(UniqueValue(Value::Number(number)))
                }

                fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                    Ok(UniqueValue(Value::String(value.to_owned())))
                }

                fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                    Ok(UniqueValue(Value::String(value)))
                }

                fn visit_unit<E>(self) -> Result<Self::Value, E> {
                    Ok(UniqueValue(Value::Null))
                }

                fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
                where
                    A: SeqAccess<'de>,
                {
                    let mut values = Vec::new();
                    while let Some(UniqueValue(value)) = sequence.next_element()? {
                        values.push(value);
                    }
                    Ok(UniqueValue(Value::Array(values)))
                }

                fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
                where
                    A: MapAccess<'de>,
                {
                    let mut values = serde_json::Map::new();
                    while let Some(key) = map.next_key::<String>()? {
                        if values.contains_key(&key) {
                            return Err(de::Error::custom(DUPLICATE_MEMBER_ERROR));
                        }
                        let UniqueValue(value) = map.next_value()?;
                        values.insert(key, value);
                    }
                    Ok(UniqueValue(Value::Object(values)))
                }
            }

            deserializer.deserialize_any(UniqueValueVisitor)
        }
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Error {
        code: RpcErrorCode,
        message: String,
        #[serde(default)]
        data: Value,
    }

    if json_depth_exceeds(text, MAX_FRAME_DEPTH) {
        return Err(FrameReject::Depth);
    }
    let UniqueValue(value) = serde_json::from_str(text).map_err(|error| {
        if error.to_string().contains(DUPLICATE_MEMBER_ERROR) {
            FrameReject::Member
        } else {
            FrameReject::Syntax
        }
    })?;
    let object = value.as_object().ok_or(FrameReject::NotObject)?;
    let has_method = object.contains_key("method");
    let has_result = object.contains_key("result");
    let has_error = object.contains_key("error");

    if has_method && (has_result || has_error) {
        return Err(FrameReject::Mixed);
    }
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "id" | "method" | "params" | "result" | "error"
        )
    }) {
        return Err(FrameReject::Member);
    }

    if has_method {
        let method = object
            .get("method")
            .and_then(Value::as_str)
            .ok_or(FrameReject::Method)?;
        if method.is_empty() || method.len() > MAX_METHOD_BYTES {
            return Err(FrameReject::Method);
        }
        if let Some(id) = object.get("id")
            && id.as_u64().is_none()
        {
            return Err(FrameReject::Id);
        }
        let mut fields = match value {
            Value::Object(fields) => fields,
            _ => return Err(FrameReject::NotObject),
        };
        let method = match fields.remove("method") {
            Some(Value::String(method)) => method,
            _ => return Err(FrameReject::Method),
        };
        let id = match fields.remove("id") {
            None => None,
            Some(Value::Number(number)) => Some(number.as_u64().ok_or(FrameReject::Id)?),
            Some(_) => return Err(FrameReject::Id),
        };
        let params = fields.remove("params").unwrap_or(Value::Null);
        return Ok(Frame::Message(RpcMessage { id, method, params }));
    }

    if has_result == has_error {
        return Err(FrameReject::ResponseArms);
    }
    if object.get("id").and_then(Value::as_u64).is_none() {
        return Err(FrameReject::Id);
    }
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "id" | "result" | "error"))
    {
        return Err(FrameReject::Member);
    }
    let mut fields = match value {
        Value::Object(fields) => fields,
        _ => return Err(FrameReject::NotObject),
    };
    let id = match fields.remove("id") {
        Some(Value::Number(number)) => number.as_u64().ok_or(FrameReject::Id)?,
        _ => return Err(FrameReject::Id),
    };
    if has_result {
        let result = fields.remove("result").unwrap_or(Value::Null);
        return Ok(Frame::Response(RpcResponse::ok(id, result)));
    }
    let error_value = fields.remove("error").ok_or(FrameReject::ResponseArms)?;
    if error_value.is_null() {
        return Err(FrameReject::ResponseArms);
    }
    let error: Error = deserialize_decoded_value(error_value).map_err(|_| FrameReject::Member)?;
    Ok(Frame::Response(RpcResponse::err(
        id,
        RpcError {
            code: error.code,
            message: error.message,
            data: error.data,
        },
    )))
}

/// Return whether JSON container nesting exceeds `limit`, without allocating.
/// Brackets in strings are ignored, including those following escaped quotes.
pub(crate) fn json_depth_exceeds(text: &str, limit: usize) -> bool {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for byte in text.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }

        match byte {
            b'"' => in_string = true,
            b'[' | b'{' => {
                depth = depth.saturating_add(1);
                if depth > limit {
                    return true;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }

    false
}

/// What a streamed run produced besides the sink's own state.
#[derive(Debug)]
pub struct StreamRun<S> {
    pub sink: S,
    /// Tail of stderr, capped.
    pub stderr: String,
    /// Whether output was cut off by an output limit or the sink.
    pub truncated: bool,
    /// Process and pipe cleanup observed for this run.
    pub outcome: RunOutcome,
}

/// Collects every message — the classic [`spawn_ndjson`] behaviour.
struct Collect {
    run: PluginRun,
    retained_bytes: usize,
}

impl NdjsonSink for Collect {
    fn line(&mut self, text: &str) -> bool {
        let retained_bytes = match decode_frame(text) {
            Ok(Frame::Message(message)) => {
                self.run.messages.push(message);
                text.len()
            }
            Ok(Frame::Response(_)) => self.keep_junk(text, FrameReject::ResponseFrame),
            Err(reason) => self.keep_junk(text, reason),
        };
        self.retained_bytes = self.retained_bytes.saturating_add(retained_bytes);
        if self.retained_bytes > MAX_RUN_BYTES {
            self.run.truncated = true;
            return false;
        }
        true
    }

    fn invalid_utf8(&mut self, lossy: &str) -> bool {
        let retained_bytes = self.keep_junk(lossy, FrameReject::InvalidUtf8);
        self.retained_bytes = self.retained_bytes.saturating_add(retained_bytes);
        if self.retained_bytes > MAX_RUN_BYTES {
            self.run.truncated = true;
            return false;
        }
        true
    }
}

impl Collect {
    fn keep_junk(&mut self, text: &str, reason: FrameReject) -> usize {
        tracing::debug!(
            target: "thegn::plugin",
            ?reason,
            "discarding rejected plugin frame"
        );
        let kept: String = text.chars().take(200).collect();
        let bytes = kept.len();
        self.run.junk.push(kept);
        bytes
    }
}

/// Run `argv` and collect its NDJSON output.
///
/// The child is put in its own process group so a timeout can take down the
/// whole pipeline, not just the script that spawned it. stdin is closed
/// immediately: a plugin that blocks on input gets EOF rather than hanging
/// until the timeout.
pub fn spawn_ndjson(
    argv: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<PluginRun, PluginError> {
    spawn_ndjson_cancellable(argv, env, cwd, timeout, &|| false)
}

/// Run `argv`, stopping early when `cancel` returns true (polled every wait
/// tick): the process group is killed, the leader reaped within the reader
/// grace, and the result is [`PluginError::Cancelled`]. Polling backs off to
/// a 50 ms cap after one second, so cancellation is observed within at most
/// that interval apart from scheduler latency.
pub fn spawn_ndjson_cancellable(
    argv: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&Path>,
    timeout: Duration,
    cancel: &dyn Fn() -> bool,
) -> Result<PluginRun, PluginError> {
    let out = spawn_ndjson_stream_inner(
        argv,
        env,
        cwd,
        timeout,
        Collect {
            run: PluginRun::default(),
            retained_bytes: 0,
        },
        cancel,
    )?;
    let mut run = out.sink.run;
    run.stderr = out.stderr;
    run.truncated |= out.truncated;
    run.outcome = out.outcome;
    Ok(run)
}

/// Run `argv`, handing each stdout line to `sink` as it arrives.
///
/// Same process-group, timeout, line-size and line-count limits as
/// [`spawn_ndjson`]; the difference is that nothing is retained here.
pub fn spawn_ndjson_stream<S: NdjsonSink>(
    argv: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&Path>,
    timeout: Duration,
    sink: S,
) -> Result<StreamRun<S>, PluginError> {
    spawn_ndjson_stream_cancellable(argv, env, cwd, timeout, sink, &|| false)
}

/// [`spawn_ndjson_stream`] that also stops when `cancel` returns true (polled
/// every wait tick): the process group is killed and the result is
/// [`PluginError::Cancelled`]. Polling backs off to a 50 ms cap after one
/// second, so cancellation is observed within at most that interval apart
/// from scheduler latency.
pub fn spawn_ndjson_stream_cancellable<S: NdjsonSink>(
    argv: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&Path>,
    timeout: Duration,
    sink: S,
    cancel: &dyn Fn() -> bool,
) -> Result<StreamRun<S>, PluginError> {
    spawn_ndjson_stream_inner(argv, env, cwd, timeout, sink, cancel)
}

/// Return the supervision poll interval for a running one-shot plugin.
///
/// Short runs stay responsive, while long-running plugins avoid waking 50
/// times per second. Once the interval reaches its 50 ms cap, cancellation
/// latency is bounded by one poll interval, apart from scheduler latency.
fn supervise_poll_interval(elapsed: Duration) -> Duration {
    if elapsed < Duration::from_millis(100) {
        Duration::from_millis(5)
    } else if elapsed < Duration::from_secs(1) {
        Duration::from_millis(20)
    } else {
        Duration::from_millis(50)
    }
}

/// Minimum gap between the descendant refreshes of a live one-shot run.
///
/// Timeout and cancel snapshot the tree while the leader is unreaped, but a
/// successful exit cannot: by the time the leader is observed exited, its
/// children have been re-parented away, so a snapshot taken then cannot see
/// setsid escapees (which also left the process group `kill_group` signals).
/// The run loop therefore walks the leader's `/proc` subtree at most once per
/// this interval while the leader is alive and SIGKILLs the accumulated set
/// (start-time guarded) after the group on every exit path.
///
/// Known gap (THE-929 stays open): a helper that is started and orphaned
/// between two walks is never seen and can still escape; closing that needs
/// cgroup or pid-namespace containment.
#[cfg(unix)]
const ESCAPEE_REFRESH_INTERVAL: Duration = Duration::from_millis(20);

fn spawn_ndjson_stream_inner<S: NdjsonSink>(
    argv: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&Path>,
    timeout: Duration,
    sink: S,
    cancel: &dyn Fn() -> bool,
) -> Result<StreamRun<S>, PluginError> {
    let Some((program, args)) = argv.split_first() else {
        return Err(PluginError::Spawn("empty command".into()));
    };
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    super::env::apply_plugin_env(&mut cmd, env);
    if let Some(d) = cwd {
        // Never fall back to thegn's own cwd: a relative program such as
        // `./fetch.sh` would then resolve against whatever directory the host
        // process happens to be in, which may be an untrusted checkout
        // (THE-3436).
        if !d.is_dir() {
            return Err(PluginError::Spawn(format!(
                "cwd not found: working directory {} does not exist",
                d.display()
            )));
        }
        cmd.current_dir(d);
    }
    // Inherited git state would make a plugin that shells out to git operate on
    // whatever repo thegn happened to be looking at — the same scrub
    // `agent_run` does.
    for var in thegn_core::util::GIT_ENV_VARS {
        cmd.env_remove(var);
    }
    set_process_group(&mut cmd);
    let timeout = timeout.min(MAX_RUN_TIMEOUT);

    let mut child = cmd.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            PluginError::Spawn(format!("{MISSING_EXECUTABLE_PREFIX}{program}"))
        } else {
            PluginError::Spawn(error.to_string())
        }
    })?;
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let started = Instant::now();
    let deadline = started + timeout;
    #[cfg(unix)]
    let reader_deadline_ms = Arc::new(AtomicU64::new(
        timeout
            .saturating_add(READER_GRACE)
            .as_millis()
            .min(u64::MAX as u128) as u64,
    ));
    #[cfg(unix)]
    let (pipe_tx, pipe_rx) = mpsc::channel();
    #[cfg(unix)]
    let reader_deadline = Arc::clone(&reader_deadline_ms);
    #[cfg(unix)]
    let pipe_thread = thegn_core::thread_name::spawn_named("thegn-plug-pipe", move || {
        read_plugin_pipes(stdout, stderr, sink, started, reader_deadline, pipe_tx);
    });

    // Windows keeps separate blocking readers. A descendant can retain an
    // inherited pipe there; the receiver deadline reports abandonment, while
    // the detached reader thread can remain blocked until that handle closes.
    #[cfg(not(unix))]
    let (stdout_tx, stdout_rx) = mpsc::channel();
    #[cfg(not(unix))]
    let (stderr_tx, stderr_rx) = mpsc::channel();
    #[cfg(not(unix))]
    thegn_core::thread_name::spawn_named("thegn-plug-out", move || {
        let (sink, truncated) = if let Some(out) = stdout {
            let mut buf = BufReader::new(out);
            let mut framer = OutputFramer::new(sink);
            let mut eof = false;
            loop {
                let consumed = match buf.fill_buf() {
                    Ok([]) => {
                        eof = true;
                        break;
                    }
                    Ok(available) => {
                        framer.push(available);
                        available.len()
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                buf.consume(consumed);
            }
            framer.finish(eof)
        } else {
            (sink, false)
        };
        if stdout_tx.send((sink, truncated)).is_err() {
            tracing::debug!("plugin stdout reader detached: run already gave up");
        }
    });

    #[cfg(not(unix))]
    thegn_core::thread_name::spawn_named("thegn-plug-err", move || {
        let mut s = String::new();
        if let Some(e) = stderr {
            // Drain to EOF, keeping only the last MAX_STDERR bytes. Stopping
            // early would SIGPIPE a plugin that logs heavily — same reason as
            // the stdout reader above.
            let mut tail = StderrTail::default();
            let mut chunk = [0u8; 8192];
            let mut e = e;
            while let Ok(n) = e.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                tail.push(&chunk[..n]);
            }
            s = tail.into_string();
        }
        if stderr_tx.send(s).is_err() {
            tracing::debug!("plugin stderr reader detached: run already gave up");
        }
    });

    // Observe the leader without reaping it, so its pid still pins the process
    // group when descendants are terminated.
    let mut timed_out = false;
    let mut cancelled = false;
    let mut kill_requested = false;
    // Why the leader's exit status could not be read, when it could not.
    let mut exit_unobserved: Option<String> = None;
    #[cfg(unix)]
    let status = {
        let reap_after_kill = |mut child: std::process::Child| {
            let reap_deadline = Instant::now() + READER_GRACE;
            loop {
                match leader_exited_nowait(pid) {
                    Ok(true) => return child.wait().ok(),
                    Ok(false) => {}
                    Err(_) => {
                        hand_off_unreaped_child(child);
                        return None;
                    }
                }
                if Instant::now() >= reap_deadline {
                    hand_off_unreaped_child(child);
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        // Descendants seen by the periodic subtree walk while the leader was
        // alive. See `ESCAPEE_REFRESH_INTERVAL` for why the success path needs them.
        let mut tracked: Vec<(libc::pid_t, u64)> = Vec::new();
        let mut last_refresh: Option<Instant> = None;
        'run: loop {
            match observe_leader_exit(pid) {
                Ok(true) => {
                    // A successful one-shot run also kills helpers left in its process group,
                    // matching gh_run; backgrounded helpers do not outlive the plugin run.
                    let stragglers =
                        super::platform::tracked_live_in_group(&tracked, pid as libc::pid_t);
                    #[cfg(unix)]
                    reader_deadline_ms.store(
                        started
                            .elapsed()
                            .saturating_add(READER_GRACE)
                            .as_millis()
                            .min(u64::MAX as u128) as u64,
                        Ordering::Release,
                    );
                    kill_group(pid);
                    // setsid escapees left the group, and the leader's exit already
                    // re-parented them, so only the snapshots taken while it ran can
                    // still name them. `kill_tracked` re-checks each start time.
                    let escapees = super::platform::kill_tracked(&tracked);
                    kill_requested = stragglers || escapees > 0;
                    match child.wait() {
                        Ok(status) => break Some(status),
                        Err(error) => {
                            exit_unobserved = Some(error.to_string());
                            break None;
                        }
                    }
                }
                Ok(false) => {
                    // The leader is alive and unreaped, so its pid is pinned and the
                    // walk starts at the real leader. Throttled, subtree-only, and
                    // only while this run is live: no idle cost, no full /proc scan.
                    if last_refresh.is_none_or(|at| at.elapsed() >= ESCAPEE_REFRESH_INTERVAL) {
                        last_refresh = Some(Instant::now());
                        super::platform::merge_tracked(
                            &mut tracked,
                            super::platform::linux_descendants_subtree_only(pid as libc::pid_t),
                        );
                    }
                }
                Err(error) => {
                    exit_unobserved = Some(error.to_string());
                    hand_off_unreaped_child(child);
                    break None;
                }
            }
            if cancel() {
                cancelled = true;
                kill_requested = true;
                reader_deadline_ms.store(
                    started
                        .elapsed()
                        .saturating_add(READER_GRACE)
                        .as_millis()
                        .min(u64::MAX as u128) as u64,
                    Ordering::Release,
                );
                kill_group_and_escaped(pid, &tracked);
                break 'run reap_after_kill(child);
            }
            if Instant::now() >= deadline {
                timed_out = true;
                kill_requested = true;
                kill_group_and_escaped(pid, &tracked);
                break 'run reap_after_kill(child);
            }
            let sleep_for = supervise_poll_interval(started.elapsed())
                .min(deadline.saturating_duration_since(Instant::now()));
            std::thread::sleep(sleep_for);
        }
    };
    #[cfg(not(unix))]
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(error) => {
                exit_unobserved = Some(error.to_string());
                hand_off_unreaped_child(child);
                break None;
            }
        }
        if cancel() {
            cancelled = true;
            kill_requested = true;
            kill_group(pid);
            hand_off_unreaped_child(child);
            break None;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            kill_requested = true;
            kill_group(pid);
            hand_off_unreaped_child(child);
            break None;
        }
        let sleep_for = supervise_poll_interval(started.elapsed())
            .min(deadline.saturating_duration_since(Instant::now()));
        std::thread::sleep(sleep_for);
    };

    #[cfg(unix)]
    let (stdout_result, stderr, drained, abandoned) = match recv_pipe_by_deadline(
        &pipe_rx,
        started
            + Duration::from_millis(reader_deadline_ms.load(Ordering::Acquire))
            + READER_RECEIVE_MARGIN,
    ) {
        Ok(Ok((sink, stderr, truncated, drained, abandoned, poll_calls))) => {
            match pipe_thread.join() {
                Ok(()) => {}
                Err(_) => {
                    tracing::warn!(target: "thegn::plugin", program, "plugin pipe reader panicked")
                }
            }
            ((sink, truncated, poll_calls), stderr, drained, abandoned)
        }
        Ok(Err(error)) => {
            return if cancelled {
                Err(PluginError::Cancelled)
            } else {
                Err(PluginError::Protocol(error))
            };
        }
        Err(error) => {
            let outcome = RunOutcome {
                killed: kill_requested,
                reaped: status.is_some(),
                drained: false,
                abandoned: true,
                #[cfg(test)]
                poll_calls: 0,
            };
            tracing::debug!(target: "thegn::plugin", program, ?outcome, "plugin pipe reader exceeded drain deadline");
            return Err(unfinished_reader_error(
                error,
                cancelled,
                timed_out,
                timeout.as_secs(),
                outcome,
                "pipe",
            ));
        }
    };
    #[cfg(not(unix))]
    let drain_deadline = if cancelled || (status.is_some() && !timed_out) {
        Instant::now() + READER_GRACE
    } else {
        deadline + READER_GRACE
    };
    #[cfg(not(unix))]
    let (stdout_result, stderr, drained, abandoned) = {
        let stdout_result = match recv_by_deadline(
            &stdout_rx,
            drain_deadline + READER_RECEIVE_MARGIN,
        ) {
            Ok(result) => result,
            Err(error) => {
                let outcome = RunOutcome {
                    killed: kill_requested,
                    reaped: status.is_some(),
                    drained: false,
                    abandoned: true,
                    #[cfg(test)]
                    poll_calls: 0,
                };
                tracing::debug!(target: "thegn::plugin", program, ?outcome, "Windows plugin stdout reader abandoned");
                return Err(unfinished_reader_error(
                    error,
                    cancelled,
                    timed_out,
                    timeout.as_secs(),
                    outcome,
                    "output",
                ));
            }
        };
        let stderr = match recv_by_deadline(&stderr_rx, drain_deadline + READER_RECEIVE_MARGIN) {
            Ok(stderr) => stderr,
            Err(error) => {
                let outcome = RunOutcome {
                    killed: kill_requested,
                    reaped: status.is_some(),
                    drained: false,
                    abandoned: true,
                    #[cfg(test)]
                    poll_calls: 0,
                };
                tracing::debug!(target: "thegn::plugin", program, ?outcome, "Windows plugin stderr reader abandoned");
                return Err(unfinished_reader_error(
                    error,
                    cancelled,
                    timed_out,
                    timeout.as_secs(),
                    outcome,
                    "stderr",
                ));
            }
        };
        let (sink, truncated) = stdout_result;
        ((sink, truncated, 0), stderr, true, false)
    };
    let (sink, truncated, _poll_calls) = stdout_result;
    let outcome = RunOutcome {
        killed: kill_requested,
        reaped: status.is_some(),
        drained,
        abandoned,
        #[cfg(test)]
        poll_calls: _poll_calls,
    };
    tracing::debug!(target: "thegn::plugin", program, ?outcome, "plugin run process-tree outcome");

    if cancelled {
        return Err(PluginError::Cancelled);
    }
    match status {
        _ if timed_out => Err(timeout_error(timeout.as_secs(), outcome)),
        None => Err(unobserved_exit_error(exit_unobserved.as_deref())),
        Some(s) if !s.success() => Err(PluginError::Exit {
            code: s.code(),
            stderr,
        }),
        Some(_) => Ok(StreamRun {
            sink,
            stderr,
            truncated,
            outcome,
        }),
    }
}

#[cfg(unix)]
fn observe_leader_exit(pid: u32) -> std::io::Result<bool> {
    #[cfg(test)]
    if consume_test_run_fault(TestRunFault::ObserveExit) {
        return Err(std::io::Error::other("injected exit observation failure"));
    }
    leader_exited_nowait(pid)
}

#[cfg(unix)]
fn recv_pipe_by_deadline<T>(
    receiver: &mpsc::Receiver<T>,
    deadline: Instant,
) -> Result<T, mpsc::RecvTimeoutError> {
    #[cfg(test)]
    if consume_test_run_fault(TestRunFault::PipeReceive) {
        return Err(mpsc::RecvTimeoutError::Timeout);
    }
    recv_by_deadline(receiver, deadline)
}

/// The run ended without a timeout or cancel, but its exit status could not be
/// read (`waitid`/`wait` failed, e.g. `ECHILD` after an auto-reap). That is not
/// a timeout, so it must not be reported as one.
fn unobserved_exit_error(why: Option<&str>) -> PluginError {
    PluginError::Protocol(format!(
        "could not observe plugin exit: {}",
        why.unwrap_or("exit status unavailable")
    ))
}

/// A pipe reader that did not hand back its result by its receive deadline,
/// or that disconnected. Only a run whose own deadline expired is a timeout.
fn unfinished_reader_error(
    error: mpsc::RecvTimeoutError,
    cancelled: bool,
    timed_out: bool,
    secs: u64,
    outcome: RunOutcome,
    reader: &str,
) -> PluginError {
    match error {
        _ if cancelled => PluginError::Cancelled,
        mpsc::RecvTimeoutError::Timeout if timed_out => timeout_error(secs, outcome),
        mpsc::RecvTimeoutError::Timeout => PluginError::Protocol(format!(
            "plugin {reader} reader did not finish by its drain deadline"
        )),
        mpsc::RecvTimeoutError::Disconnected => {
            PluginError::Protocol(format!("plugin {reader} reader failed"))
        }
    }
}

/// The last [`MAX_STDERR`] bytes of a plugin's stderr. A plugin usually prints
/// its fatal error last, after any amount of progress logging, so the tail is
/// the part worth keeping.
#[derive(Debug, Default)]
struct StderrTail {
    bytes: std::collections::VecDeque<u8>,
    dropped: bool,
}

impl StderrTail {
    fn push(&mut self, bytes: &[u8]) {
        if bytes.len() >= MAX_STDERR {
            self.dropped |= !self.bytes.is_empty() || bytes.len() > MAX_STDERR;
            self.bytes.clear();
            self.bytes.extend(&bytes[bytes.len() - MAX_STDERR..]);
            return;
        }
        let excess = (self.bytes.len() + bytes.len()).saturating_sub(MAX_STDERR);
        if excess > 0 {
            self.dropped = true;
            self.bytes.drain(..excess);
        }
        self.bytes.extend(bytes);
    }

    /// Lossily decoded. When older bytes were dropped, a leading partial UTF-8
    /// sequence is skipped rather than rendered as a replacement character.
    fn into_string(self) -> String {
        let (front, back) = self.bytes.as_slices();
        let mut bytes = Vec::with_capacity(front.len() + back.len());
        bytes.extend_from_slice(front);
        bytes.extend_from_slice(back);
        let start = if self.dropped {
            bytes
                .iter()
                .take(3)
                .take_while(|byte| (**byte & 0xC0) == 0x80)
                .count()
        } else {
            0
        };
        String::from_utf8_lossy(&bytes[start..]).into_owned()
    }
}

/// Preserve the bounded caller deadline while ensuring every live child is
/// eventually waited on. `try_wait` also handles the case where another owner
/// already reaped the child. The reaper may wait indefinitely if the OS does
/// not deliver the requested termination; the run outcome records `reaped: false`.
pub(super) fn hand_off_unreaped_child(mut child: std::process::Child) {
    match child.try_wait() {
        Ok(Some(_)) => {}
        Ok(None) | Err(_) => {
            thegn_core::thread_name::spawn_named("thegn-plug-reap", move || {
                if let Err(error) = child.wait() {
                    tracing::debug!(error = %error, "plugin reaper: wait failed");
                }
            });
        }
    }
}

#[cfg(any(not(unix), test))]
fn spawn_with_background_reaper(command: &mut Command) -> std::io::Result<()> {
    let child = command.spawn()?;
    hand_off_unreaped_child(child);
    Ok(())
}

/// Whether `line` would be ignored as blank by `deliver_line`.
fn line_is_blank(line: &[u8]) -> bool {
    std::str::from_utf8(line).is_ok_and(|text| text.trim().is_empty())
}

fn deliver_line<S: NdjsonSink>(sink: &mut S, line: &[u8], accepting: &mut bool, lines: &mut usize) {
    if !*accepting || *lines >= MAX_LINES {
        return;
    }
    let Ok(valid) = std::str::from_utf8(line) else {
        let lossy = String::from_utf8_lossy(line);
        let text = lossy.trim();
        if text.is_empty() {
            return;
        }
        *lines += 1;
        *accepting = sink.invalid_utf8(text);
        return;
    };
    let text = valid.trim();
    if text.is_empty() {
        return;
    }
    *lines += 1;
    *accepting = sink.line(text);
}

fn recv_by_deadline<T>(
    receiver: &mpsc::Receiver<T>,
    deadline: Instant,
) -> Result<T, mpsc::RecvTimeoutError> {
    receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
}

/// One pipe-reader result: the sink, captured stderr, the truncated, drained,
/// abandoned and poll-count values, or the reader's error text.
#[cfg(unix)]
type PipeReadResult<S> = Result<(S, String, bool, bool, bool, usize), String>;

#[cfg(unix)]
fn read_plugin_pipes<S: NdjsonSink>(
    stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
    sink: S,
    started: Instant,
    deadline_ms: Arc<AtomicU64>,
    sender: mpsc::Sender<PipeReadResult<S>>,
) {
    #[cfg(test)]
    let _reader_guard = LivePipeReaderGuard::new();
    use std::os::fd::AsRawFd;

    // Both streams are configured as piped above. Keep this failure explicit
    // if that setup changes, rather than silently disconnecting the receiver.
    let Some(stdout) = stdout else {
        if let Err(error) = sender.send(Err("stdout pipe was not captured".into())) {
            tracing::debug!(%error, "plugin pipe reader result was not received");
        }
        return;
    };
    let Some(stderr) = stderr else {
        if let Err(error) = sender.send(Err("stderr pipe was not captured".into())) {
            tracing::debug!(%error, "plugin pipe reader result was not received");
        }
        return;
    };
    let stdout_fd = stdout.as_raw_fd();
    let stderr_fd = stderr.as_raw_fd();
    if set_nonblocking(stdout_fd).is_err() || set_nonblocking(stderr_fd).is_err() {
        if let Err(error) =
            sender.send(Err("could not configure plugin pipes as nonblocking".into()))
        {
            tracing::debug!(%error, "plugin pipe reader result was not received");
        }
        return;
    }

    let mut framer = OutputFramer::new(sink);
    let mut stderr_tail = StderrTail::default();
    let mut stdout_open = true;
    let mut stderr_open = true;
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let mut chunk = [0_u8; 8192];
    let mut descriptors = [
        libc::pollfd {
            fd: stdout_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stderr_fd,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let mut poll_calls = 0usize;
    while stdout_open || stderr_open {
        let deadline = started + Duration::from_millis(deadline_ms.load(Ordering::Acquire));
        if Instant::now() >= deadline {
            break;
        }
        // Keep closed streams out of poll: a pipe at EOF reports POLLHUP
        // continuously, which would spin while its sibling remains open.
        descriptors[0].fd = if stdout_open { stdout_fd } else { -1 };
        descriptors[0].events = if stdout_open { libc::POLLIN } else { 0 };
        descriptors[0].revents = 0;
        descriptors[1].fd = if stderr_open { stderr_fd } else { -1 };
        descriptors[1].events = if stderr_open { libc::POLLIN } else { 0 };
        descriptors[1].revents = 0;
        poll_calls = poll_calls.saturating_add(1);
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait_ms = poll_wait_ms(remaining);
        // SAFETY: descriptors points to two initialized pollfd entries.
        let polled =
            unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, wait_ms) };
        if polled < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            tracing::debug!(
                target: "thegn::plugin",
                errno = ?error.raw_os_error(),
                %error,
                "plugin pipe poll failed"
            );
            break;
        }
        if polled == 0 {
            continue;
        }
        for (index, fd) in [stdout_fd, stderr_fd].into_iter().enumerate() {
            let events = descriptors[index].revents;
            if events == 0 {
                continue;
            }
            let mut open = if index == 0 { stdout_open } else { stderr_open };
            if events & (libc::POLLERR | libc::POLLNVAL) != 0 {
                open = false;
            } else {
                while Instant::now()
                    < started + Duration::from_millis(deadline_ms.load(Ordering::Acquire))
                {
                    // SAFETY: fd is owned by this thread, chunk is writable, and
                    // the descriptor is nonblocking.
                    let count = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
                    if count == 0 {
                        open = false;
                        if index == 0 {
                            stdout_eof = true;
                        } else {
                            stderr_eof = true;
                        }
                        break;
                    }
                    if count < 0 {
                        let error = std::io::Error::last_os_error();
                        if error.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        if error.kind() == std::io::ErrorKind::WouldBlock {
                            break;
                        }
                        open = false;
                        break;
                    }
                    let bytes = &chunk[..count as usize];
                    if index == 0 {
                        framer.push(bytes);
                    } else {
                        stderr_tail.push(bytes);
                    }
                }
            }
            if index == 0 {
                stdout_open = open;
                if !open {
                    descriptors[index].fd = -1;
                    descriptors[index].events = 0;
                }
            } else {
                stderr_open = open;
                if !open {
                    descriptors[index].fd = -1;
                    descriptors[index].events = 0;
                }
            }
            if !stdout_open && !stderr_open {
                break;
            }
        }
    }
    let drained = stdout_eof && stderr_eof;
    let deadline = started + Duration::from_millis(deadline_ms.load(Ordering::Acquire));
    let abandoned = !drained && Instant::now() >= deadline && (stdout_open || stderr_open);
    let (sink, truncated) = framer.finish(stdout_eof);
    let stderr = stderr_tail.into_string();
    if let Err(error) = sender.send(Ok((
        sink, stderr, truncated, drained, abandoned, poll_calls,
    ))) {
        tracing::debug!(%error, "plugin pipe reader result was not received");
    }
}

#[cfg(unix)]
fn poll_wait_ms(remaining: Duration) -> i32 {
    if remaining.is_zero() {
        0
    } else {
        remaining.as_micros().div_ceil(1_000).clamp(1, 50) as i32
    }
}

#[cfg(all(test, unix))]
static LIVE_PIPE_READERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(all(test, unix))]
struct LivePipeReaderGuard;

#[cfg(all(test, unix))]
impl LivePipeReaderGuard {
    fn new() -> Self {
        LIVE_PIPE_READERS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

#[cfg(all(test, unix))]
impl Drop for LivePipeReaderGuard {
    fn drop(&mut self) {
        LIVE_PIPE_READERS.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(unix)]
fn set_nonblocking(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    // SAFETY: fcntl only reads the descriptor flags for this open fd.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fcntl updates flags on the valid owned fd.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

struct OutputFramer<S> {
    sink: S,
    truncated: bool,
    accepting: bool,
    lines: usize,
    line: Vec<u8>,
    oversized: bool,
    pending_cr: bool,
}

impl<S: NdjsonSink> OutputFramer<S> {
    fn new(sink: S) -> Self {
        Self {
            sink,
            truncated: false,
            accepting: true,
            lines: 0,
            line: Vec::with_capacity(MAX_LINE_BYTES.min(8192)),
            oversized: false,
            pending_cr: false,
        }
    }

    fn push(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let newline = bytes
                .iter()
                .position(|byte| *byte == b'\n')
                .unwrap_or(bytes.len());
            let has_newline = newline < bytes.len();
            let segment = &bytes[..newline];
            if self.pending_cr {
                if has_newline && segment.is_empty() {
                    // The CR at the end of the previous chunk is part of CRLF.
                } else {
                    self.append_payload(b"\r");
                }
                self.pending_cr = false;
            }
            if has_newline {
                let payload = segment.strip_suffix(b"\r").unwrap_or(segment);
                self.append_payload(payload);
                self.finish_line();
                bytes = &bytes[newline + 1..];
            } else {
                let (payload, trailing_cr) = match segment.strip_suffix(b"\r") {
                    Some(payload) => (payload, true),
                    None => (segment, false),
                };
                self.append_payload(payload);
                self.pending_cr = trailing_cr;
                break;
            }
        }
    }

    fn append_payload(&mut self, payload: &[u8]) {
        if self.oversized || payload.is_empty() {
            return;
        }
        let remaining = MAX_LINE_BYTES.saturating_sub(self.line.len());
        if payload.len() <= remaining {
            self.line.extend_from_slice(payload);
        } else {
            self.line.clear();
            self.oversized = true;
            self.truncated = true;
        }
    }

    fn finish_line(&mut self) {
        if self.oversized {
            self.truncated = true;
            self.oversized = false;
            self.line.clear();
        } else if self.lines >= MAX_LINES {
            if !line_is_blank(&self.line) {
                self.truncated = true;
            }
            self.line.clear();
        } else {
            deliver_line(
                &mut self.sink,
                &self.line,
                &mut self.accepting,
                &mut self.lines,
            );
            self.truncated |= !self.accepting;
            self.line.clear();
        }
    }

    fn finish(mut self, eof: bool) -> (S, bool) {
        if self.pending_cr {
            self.append_payload(b"\r");
            self.pending_cr = false;
        }
        if eof
            && !self.oversized
            && !self.line.is_empty()
            && self.accepting
            && self.lines < MAX_LINES
        {
            deliver_line(
                &mut self.sink,
                &self.line,
                &mut self.accepting,
                &mut self.lines,
            );
            self.truncated |= !self.accepting;
        } else if eof
            && (self.oversized || (!self.line.is_empty() && !line_is_blank(&self.line)))
        {
            self.truncated = true;
        }
        (self.sink, self.truncated)
    }
}

#[cfg(unix)]
pub(crate) fn set_process_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // 0 = become the leader of a new group, so `killpg` below reaches every
    // descendant rather than just the script we started.
    cmd.process_group(0);
}

#[cfg(not(unix))]
pub(crate) fn set_process_group(_cmd: &mut Command) {}

/// Whether this platform has direct group termination without launching an
/// unbounded helper. Callers promising a deadline must refuse before spawn
/// when this is false; the legacy taskkill path does not provide that contract.
pub(crate) const fn bounded_group_termination_supported() -> bool {
    cfg!(target_os = "linux")
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    static GROUP_PROC_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(all(test, target_os = "linux"))]
fn group_proc_scans_for_test() -> usize {
    GROUP_PROC_SCANS.with(std::cell::Cell::get)
}

#[cfg(all(test, target_os = "linux"))]
fn reset_group_proc_scans_for_test() {
    GROUP_PROC_SCANS.with(|scans| scans.set(0));
}

/// Whether a process group still has any live members. Linux reports a
/// group containing only zombies as present to `kill(-pgid, 0)`, so inspect
/// `/proc` and ignore exited-but-unreaped entries when settling bridge reads.
#[cfg(target_os = "linux")]
pub(crate) fn process_group_has_live_members(pgid: u32) -> std::io::Result<bool> {
    if pgid == 0 || pgid > i32::MAX as u32 {
        return Ok(false);
    }
    // A failed signal-0 is a cheap proof the group is gone; only a group that
    // still exists (perhaps as zombies) needs the full /proc scan below.
    // SAFETY: signal 0 performs only existence and permission checks.
    if unsafe { libc::kill(-(pgid as i32), 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        return Ok(false);
    }
    #[cfg(test)]
    GROUP_PROC_SCANS.with(|scans| scans.set(scans.get().saturating_add(1)));
    process_group_has_live_members_in(Path::new("/proc"), pgid)
}

#[cfg(target_os = "linux")]
fn process_group_has_live_members_in(proc_root: &Path, pgid: u32) -> std::io::Result<bool> {
    let entries = std::fs::read_dir(proc_root)?;
    for entry in entries {
        let entry = entry?;
        let Some(_pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        // Read bytes: a process name in `/proc/<pid>/stat` need not be UTF-8.
        let stat = match std::fs::read(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let Some(close) = stat.iter().rposition(|byte| *byte == b')') else {
            continue;
        };
        let mut fields = stat[close + 1..]
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty());
        let Some(state) = fields.next().and_then(|field| field.first()).copied() else {
            continue;
        };
        let _parent = fields.next();
        let Some(group) = fields
            .next()
            .and_then(|field| std::str::from_utf8(field).ok())
            .and_then(|field| field.parse::<u32>().ok())
        else {
            continue;
        };
        if group == pgid && state != b'Z' && state != b'X' {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn process_group_has_live_members(_pgid: u32) -> std::io::Result<bool> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "live process-group inspection needs Linux /proc",
    ))
}

#[cfg(unix)]
fn leader_exit_nowait_once(pid: u32) -> std::io::Result<bool> {
    #[cfg(test)]
    if consume_test_run_fault(TestRunFault::LeaderExitInterrupted) {
        return Err(std::io::Error::from_raw_os_error(libc::EINTR));
    }
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid initializes siginfo on success; WNOWAIT leaves the child
    // waitable.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: successful waitid initialized the siginfo structure.
    Ok(unsafe { info.assume_init().si_pid() } != 0)
}

/// Whether the (direct, still-unreaped) child `pid` has exited, observed with
/// `WNOWAIT` so it stays waitable: its zombie pins the pid/pgid, so a group
/// kill issued before the reap can never hit a recycled, unrelated group.
/// Retries an interrupted observation (`EINTR`).
#[cfg(unix)]
pub(crate) fn leader_exited_nowait(pid: u32) -> std::io::Result<bool> {
    loop {
        match leader_exit_nowait_once(pid) {
            Ok(exited) => return Ok(exited),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn leader_exited_nowait(_pid: u32) -> std::io::Result<bool> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no-wait child observation needs Unix",
    ))
}

/// Block until the leader has exited, WITHOUT reaping it (`WNOWAIT`): the
/// zombie pins the pid/pgid, so group signals sent before the reap cannot hit a
/// recycled, unrelated group. Retries on `EINTR`.
#[cfg(unix)]
pub(crate) fn wait_leader_exit_nowait(pid: u32) -> std::io::Result<()> {
    loop {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: waitid initializes siginfo on success; WNOWAIT leaves the
        // child waitable.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn wait_leader_exit_nowait(_pid: u32) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no-wait child observation needs Unix",
    ))
}

/// Ask the whole group to terminate (`SIGTERM`). Only call while the leader is
/// still unreaped.
#[cfg(unix)]
pub(crate) fn term_group(pid: u32) {
    // SAFETY: plain signal syscall; negative pid targets the group.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGTERM);
    }
}

#[cfg(not(unix))]
pub(crate) fn term_group(pid: u32) {
    kill_group(pid);
}

/// Kill the leader's group, then every tracked descendant that escaped it
/// (setsid). The /proc snapshot MUST be taken while the leader is still
/// unreaped so the pid is pinned and the walk starts at the real leader.
/// `tracked` (the run's periodic subtree snapshots) is merged in, so a helper
/// that was seen earlier but has since been orphaned is still named.
#[cfg(unix)]
fn kill_group_and_escaped(pid: u32, tracked: &[(libc::pid_t, u64)]) {
    let mut targets = super::platform::linux_descendants(pid as libc::pid_t);
    super::platform::merge_tracked(&mut targets, tracked.to_vec());
    kill_group(pid);
    super::platform::kill_tracked(&targets);
}

#[cfg(unix)]
pub(crate) fn kill_group(pid: u32) {
    // Negative pid targets the whole group.
    if unsafe { libc::kill(-(pid as i32), libc::SIGKILL) } == -1 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error().is_none_or(kill_errno_should_warn) {
            tracing::warn!(pid, %error, "failed to kill plugin process group");
        }
    }
}

#[cfg(unix)]
fn kill_errno_should_warn(errno: i32) -> bool {
    errno != libc::ESRCH
}

#[cfg(not(unix))]
pub(crate) fn kill_group(pid: u32) {
    // No process groups here; `taskkill /T` walks the tree instead.
    let mut command = Command::new("taskkill");
    command
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Err(error) = spawn_with_background_reaper(&mut command) {
        tracing::warn!(pid, %error, "failed to start plugin process-tree kill");
    }
}

#[cfg(all(test, unix))]
mod process_tree_deadline_tests {
    use super::{
        LIVE_PIPE_READERS, PluginError, READER_GRACE, READER_RECEIVE_MARGIN, poll_wait_ms,
        spawn_ndjson, spawn_ndjson_cancellable, spawn_with_background_reaper,
        supervise_poll_interval,
    };
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    fn setsid_available() -> bool {
        Command::new("setsid")
            .arg("true")
            .status()
            .is_ok_and(|status| status.success())
    }

    fn assert_readers_exit_within_margin() {
        // This counter is process-wide, so this check is exact when nextest
        // isolates tests in separate processes; plain cargo test threads can
        // observe a reader belonging to a concurrent sibling test.
        let until = Instant::now() + READER_GRACE + READER_RECEIVE_MARGIN;
        while LIVE_PIPE_READERS.load(Ordering::SeqCst) != 0 && Instant::now() < until {
            std::thread::yield_now();
        }
        assert_eq!(LIVE_PIPE_READERS.load(Ordering::SeqCst), 0);
    }

    /// Wait for the setsid'd shell to create its marker before the leader
    /// exits. Otherwise leader-exit kill_group can kill a background child
    /// before it detaches, draining the pipes and hiding the reader deadline.
    fn escaped_holder(holder: &str, redirection: &str) -> String {
        assert!(!holder.contains('\''));
        format!(
            "setsid sh -c ': > \"$1\"; {holder}' sh \"$1\" {redirection} & i=0; while [ ! -e \"$1\" ]; do i=$((i+1)); [ \"$i\" -gt 500 ] && exit 97; sleep 0.01; done; "
        )
    }

    fn marker_dir() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let marker = dir.path().join("escaped").to_string_lossy().into_owned();
        (dir, marker)
    }

    /// Script that detaches a setsid grandchild (pid published atomically in
    /// `$1`), waits for that pid file, then blocks.
    const SETSID_GRANDCHILD_SCRIPT: &str = "setsid sh -c 'echo $$ > \"$1.tmp\"; mv \"$1.tmp\" \"$1\"; exec sleep 300' sh \"$1\" & i=0; while [ ! -s \"$1\" ]; do i=$((i+1)); [ \"$i\" -gt 500 ] && exit 97; sleep 0.01; done; sleep 30";

    fn setsid_grandchild_argv(pid_path: &Path) -> Vec<String> {
        vec![
            "sh".into(),
            "-c".into(),
            SETSID_GRANDCHILD_SCRIPT.into(),
            "sh".into(),
            pid_path.to_string_lossy().into_owned(),
        ]
    }

    fn read_pid(path: &Path) -> i32 {
        std::fs::read_to_string(path)
            .expect("grandchild wrote its pid")
            .trim()
            .parse()
            .expect("grandchild pid is numeric")
    }

    fn pid_is_alive(pid: i32) -> bool {
        // A killed process may linger as a zombie until init reaps it.
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && stat
                .rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
        {
            return false;
        }
        // SAFETY: signal 0 only checks whether this pid still exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn assert_gone_within(pid: i32, window: Duration) {
        let until = Instant::now() + window;
        while pid_is_alive(pid) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        if pid_is_alive(pid) {
            // SAFETY: cleanup of the pid this test started.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            panic!("escaped grandchild {pid} survived");
        }
    }

    /// Run `f` with the periodic descendant refresh blind (its `/proc` root
    /// is an empty directory). This stands in for a helper started and
    /// orphaned between two walks, the gap THE-929 leaves open, so the tests
    /// below still exercise reader abandonment for an untracked escapee.
    fn without_escapee_tracking<R>(f: impl FnOnce() -> R) -> R {
        let blind = tempfile::tempdir().unwrap();
        crate::plugin::platform::with_subtree_proc_root_for_test(blind.path(), f)
    }

    /// Detach a setsid grandchild (pid published atomically in `$1`), wait
    /// for its pid file, give the supervision loop time to see it, then exit 0.
    #[cfg(target_os = "linux")]
    const SUCCESSFUL_SETSID_GRANDCHILD_SCRIPT: &str = "setsid sh -c 'echo $$ > \"$1.tmp\"; mv \"$1.tmp\" \"$1\"; exec sleep 300' sh \"$1\" & i=0; while [ ! -s \"$1\" ]; do i=$((i+1)); [ \"$i\" -gt 500 ] && exit 97; sleep 0.01; done; sleep 0.2; exit 0";

    #[cfg(target_os = "linux")]
    #[test]
    fn successful_exit_kills_a_tracked_setsid_grandchild() {
        if !setsid_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let pid_path = dir.path().join("grandchild.pid");
        let run = spawn_ndjson(
            &[
                "sh".into(),
                "-c".into(),
                SUCCESSFUL_SETSID_GRANDCHILD_SCRIPT.into(),
                "sh".into(),
                pid_path.to_string_lossy().into_owned(),
            ],
            &BTreeMap::new(),
            None,
            Duration::from_secs(10),
        );
        let grandchild = read_pid(&pid_path);
        let run = match run {
            Ok(run) => run,
            Err(error) => {
                // SAFETY: cleanup of the pid this test started.
                unsafe {
                    libc::kill(grandchild, libc::SIGKILL);
                }
                panic!("successful run failed: {error:?}");
            }
        };
        assert_gone_within(grandchild, Duration::from_secs(2));
        assert!(run.outcome.killed, "escapee kill was not reported");
        assert!(run.outcome.reaped);
        assert_readers_exit_within_margin();
    }

    #[test]
    fn successful_run_spares_an_unrelated_process() {
        let mut bystander = Command::new("sleep").arg("300").spawn().unwrap();
        let pid = bystander.id() as i32;
        let result = spawn_ndjson(
            &["sh".into(), "-c".into(), "sleep 0.2; exit 0".into()],
            &BTreeMap::new(),
            None,
            Duration::from_secs(10),
        );
        let alive = pid_is_alive(pid);
        bystander.kill().unwrap();
        bystander.wait().unwrap();
        assert!(result.is_ok(), "successful run failed: {result:?}");
        assert!(alive, "unrelated process was killed");
        assert_readers_exit_within_margin();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn escapee_refresh_never_falls_back_to_a_full_proc_scan() {
        // The refresh's root walk fails on every poll (empty `/proc` root);
        // it must stay subtree-only rather than scanning all of /proc.
        let before = crate::plugin::platform::global_proc_scans_for_test();
        let result = without_escapee_tracking(|| {
            spawn_ndjson(
                &["sh".into(), "-c".into(), "sleep 0.3; exit 0".into()],
                &BTreeMap::new(),
                None,
                Duration::from_secs(10),
            )
        });
        assert!(result.is_ok(), "successful run failed: {result:?}");
        assert_eq!(
            crate::plugin::platform::global_proc_scans_for_test(),
            before,
            "the periodic escapee refresh performed a full /proc scan"
        );
    }

    #[test]
    fn timeout_kills_a_setsid_grandchild() {
        if !setsid_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let pid_path = dir.path().join("grandchild.pid");
        let result = spawn_ndjson(
            &setsid_grandchild_argv(&pid_path),
            &BTreeMap::new(),
            None,
            Duration::from_millis(1500),
        );
        assert!(matches!(result, Err(PluginError::Timeout(_))));
        assert_gone_within(read_pid(&pid_path), Duration::from_secs(2));
        assert_readers_exit_within_margin();
    }

    #[test]
    fn cancel_kills_a_setsid_grandchild() {
        if !setsid_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let pid_path = dir.path().join("grandchild.pid");
        let result = spawn_ndjson_cancellable(
            &setsid_grandchild_argv(&pid_path),
            &BTreeMap::new(),
            None,
            Duration::from_secs(30),
            &|| std::fs::metadata(&pid_path).is_ok_and(|m| m.len() > 0),
        );
        assert!(matches!(result, Err(PluginError::Cancelled)));
        assert_gone_within(read_pid(&pid_path), Duration::from_secs(2));
        assert_readers_exit_within_margin();
    }

    #[test]
    fn escaped_kill_spares_an_unrelated_process() {
        let mut bystander = Command::new("sleep").arg("300").spawn().unwrap();
        let pid = bystander.id() as i32;
        let result = spawn_ndjson(
            &["sh".into(), "-c".into(), "sleep 30".into()],
            &BTreeMap::new(),
            None,
            Duration::from_millis(300),
        );
        let alive = pid_is_alive(pid);
        bystander.kill().unwrap();
        bystander.wait().unwrap();
        assert!(matches!(result, Err(PluginError::Timeout(_))));
        assert!(alive, "unrelated process was killed");
        assert_readers_exit_within_margin();
    }

    fn run_holding_pipe(which: &str, marker: &str) -> super::PluginRun {
        let redirection = match which {
            "stdout" => "2>/dev/null",
            "stderr" => ">/dev/null",
            _ => unreachable!(),
        };
        let script = escaped_holder("sleep 30 & p=$!; sleep 2; kill $p", redirection);
        let started = Instant::now();
        let run = without_escapee_tracking(|| {
            spawn_ndjson(
                &["sh".into(), "-c".into(), script, "sh".into(), marker.into()],
                &BTreeMap::new(),
                None,
                Duration::from_millis(300),
            )
        })
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(4));
        run
    }

    #[test]
    fn setsid_descendant_holding_stdout_cannot_outlive_pipe_deadline() {
        if !setsid_available() {
            return;
        }
        let (_dir, marker) = marker_dir();
        let run = run_holding_pipe("stdout", &marker);
        assert!(Path::new(&marker).exists(), "escaped holder never detached");
        assert!(run.outcome.abandoned);
        assert!(!run.outcome.drained);
        assert!(run.outcome.reaped);
        assert!(!run.truncated);
        assert_readers_exit_within_margin();
    }

    #[test]
    fn setsid_descendant_holding_stderr_cannot_outlive_pipe_deadline() {
        if !setsid_available() {
            return;
        }
        let (_dir, marker) = marker_dir();
        let run = run_holding_pipe("stderr", &marker);
        assert!(Path::new(&marker).exists(), "escaped holder never detached");
        assert!(run.outcome.abandoned);
        assert!(!run.outcome.drained);
        assert!(run.outcome.reaped);
        assert!(!run.truncated);
        // The leader exits once the holder has detached (typically tens of
        // ms), lowering the reader cutoff to leader exit + the 500 ms grace.
        // The 50 ms poll cap gives about 13 waits for the held pipe, plus EOF
        // events for stdout; 200 allows ample scheduling and event overhead.
        assert!(
            run.outcome.poll_calls < 200,
            "poll calls: {}; reader cutoff is about leader exit once the holder has detached (typically tens of ms) + {} ms grace",
            run.outcome.poll_calls,
            READER_GRACE.as_millis()
        );
        assert_readers_exit_within_margin();
    }

    #[test]
    fn poll_wait_rounds_up_submillisecond_time() {
        assert_eq!(poll_wait_ms(Duration::ZERO), 0);
        assert_eq!(poll_wait_ms(Duration::from_micros(1)), 1);
        assert_eq!(poll_wait_ms(Duration::from_micros(999)), 1);
        assert_eq!(poll_wait_ms(Duration::from_millis(1)), 1);
        assert_eq!(poll_wait_ms(Duration::from_micros(1_500)), 2);
        assert_eq!(poll_wait_ms(Duration::from_millis(120)), 50);
    }

    #[test]
    fn supervision_poll_interval_backs_off_and_clamps_to_deadline() {
        let cases = [
            (Duration::ZERO, Duration::from_millis(5)),
            (Duration::from_millis(99), Duration::from_millis(5)),
            (Duration::from_millis(100), Duration::from_millis(20)),
            (Duration::from_millis(999), Duration::from_millis(20)),
            (Duration::from_secs(1), Duration::from_millis(50)),
            (Duration::from_secs(60 * 60), Duration::from_millis(50)),
            (Duration::MAX, Duration::from_millis(50)),
        ];
        let mut previous = Duration::ZERO;
        for (elapsed, expected) in cases {
            let interval = supervise_poll_interval(elapsed);
            assert_eq!(interval, expected);
            assert!(interval >= previous);
            assert!(interval <= Duration::from_millis(50));
            previous = interval;
        }

        let deadline = Instant::now() + Duration::from_millis(3);
        let sleep_for = supervise_poll_interval(Duration::from_secs(1))
            .min(deadline.saturating_duration_since(Instant::now()));
        assert!(sleep_for <= Duration::from_millis(3));
    }

    #[test]
    fn reaper_handoff_does_not_block_on_a_slow_child() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("helper-finished");
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "sleep 2; touch \"$1\"",
            "sh",
            marker.to_str().unwrap(),
        ]);

        let started = Instant::now();
        spawn_with_background_reaper(&mut command).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "reaper handoff blocked for {:?}",
            started.elapsed()
        );

        let deadline = Instant::now() + Duration::from_secs(4);
        while !marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(marker.exists(), "slow child did not finish");
    }

    #[test]
    fn one_shot_sleep_is_observed_exited_within_poll_margin() {
        let started = Instant::now();
        let run = spawn_ndjson(
            &["sh".into(), "-c".into(), "sleep 0.15".into()],
            &BTreeMap::new(),
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(run.outcome.reaped);
        assert!(
            started.elapsed() <= Duration::from_secs(2),
            "one-shot exit was observed after {:?}",
            started.elapsed()
        );
        assert_readers_exit_within_margin();
    }

    #[test]
    fn timeout_error_remains_a_timeout_after_bounded_tree_cleanup() {
        if !setsid_available() {
            return;
        }
        let started = Instant::now();
        let result = spawn_ndjson(
            &[
                "sh".into(),
                "-c".into(),
                "setsid sleep 30 & sleep 30".into(),
            ],
            &BTreeMap::new(),
            None,
            Duration::from_millis(300),
        );
        match result {
            Err(PluginError::Timeout(_)) => {
                let outcome = super::last_timeout_outcome().expect("timeout outcome recorded");
                assert!(outcome.killed);
                // THE-1889: the tracked setsid holder is now killed with the group, so the
                // pipes reach EOF inside the bound instead of staying held open.
                assert!(outcome.drained);
                assert!(outcome.reaped);
            }
            other => panic!("expected timeout, got {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_readers_exit_within_margin();
    }

    #[test]
    fn cancelled_run_kills_the_group_before_its_timeout() {
        // The shell and background sleeper share the runner's process group.
        // Its pid file proves the descendant started before cancellation; the
        // ESRCH check proves the group kill removed it, even if pipes close
        // early for another reason.
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("child.pid");
        let started = Instant::now();
        let result = spawn_ndjson_cancellable(
            &[
                "sh".into(),
                "-c".into(),
                "sleep 30 & echo $! > \"$1\"; wait".into(),
                "sh".into(),
                pid_path.to_string_lossy().into_owned(),
            ],
            &BTreeMap::new(),
            None,
            Duration::from_secs(30),
            &|| started.elapsed() >= Duration::from_millis(200),
        );
        assert!(matches!(result, Err(PluginError::Cancelled)));
        assert!(started.elapsed() < Duration::from_secs(4));
        let child_pid: i32 = std::fs::read_to_string(&pid_path)
            .expect("background child wrote its pid")
            .trim()
            .parse()
            .expect("background child pid is numeric");
        let gone_by = Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: signal 0 only checks whether this pid still exists.
            if unsafe { libc::kill(child_pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                break;
            }
            assert!(
                Instant::now() < gone_by,
                "cancelled process group left child {child_pid} alive"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_readers_exit_within_margin();
    }

    #[test]
    fn uncancelled_run_with_a_cancel_predicate_completes_normally() {
        let run = spawn_ndjson_cancellable(
            &[
                "sh".into(),
                "-c".into(),
                "printf '%s\\n' '{\"method\":\"log\",\"params\":{}}'".into(),
            ],
            &BTreeMap::new(),
            None,
            Duration::from_secs(10),
            &|| false,
        )
        .unwrap();
        assert_eq!(run.messages.len(), 1);
    }

    #[test]
    fn cancelled_error_says_the_run_was_stopped() {
        assert!(PluginError::Cancelled.to_string().contains("cancelled"));
    }

    #[test]
    fn successful_leader_with_escaped_pipe_holder_returns_after_reader_grace() {
        if !setsid_available() {
            return;
        }
        let started = Instant::now();
        let (_dir, marker) = marker_dir();
        let run = without_escapee_tracking(|| {
            spawn_ndjson(
                &[
                    "sh".into(),
                    "-c".into(),
                    format!("{}exit 0", escaped_holder("exec sleep 30", "")),
                    "sh".into(),
                    marker.clone(),
                ],
                &BTreeMap::new(),
                None,
                Duration::from_secs(10),
            )
        })
        .unwrap();
        assert!(
            Path::new(&marker).exists(),
            "escaped holder never detached (leader gave up waiting)"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(run.outcome.abandoned);
        assert!(!run.truncated);
        assert_readers_exit_within_margin();
    }

    #[test]
    fn abandoned_unterminated_stdout_is_not_output_truncation() {
        if !setsid_available() {
            return;
        }
        let (_dir, marker) = marker_dir();
        let run = without_escapee_tracking(|| {
            spawn_ndjson(
                &[
                    "sh".into(),
                    "-c".into(),
                    format!(
                        "printf '{{\"jsonrpc\":\"2.0\",\"method\":\"log\"}}'; {}exit 0",
                        escaped_holder("exec sleep 30", "")
                    ),
                    "sh".into(),
                    marker.clone(),
                ],
                &BTreeMap::new(),
                None,
                Duration::from_secs(10),
            )
        })
        .unwrap();
        assert!(
            Path::new(&marker).exists(),
            "escaped holder never detached (leader gave up waiting)"
        );
        assert!(run.outcome.abandoned);
        assert!(!run.truncated);
        assert_readers_exit_within_margin();
    }

    #[test]
    fn late_detaching_holder_is_still_abandoned_not_group_killed() {
        if !setsid_available() {
            return;
        }
        let (_dir, marker) = marker_dir();
        let script = "(sleep 0.3; exec setsid sh -c ': > \"$1\"; exec sleep 30' sh \"$1\") & i=0; while [ ! -e \"$1\" ]; do i=$((i+1)); [ \"$i\" -gt 500 ] && exit 97; sleep 0.01; done; exit 0";
        let run = without_escapee_tracking(|| {
            spawn_ndjson(
                &[
                    "sh".into(),
                    "-c".into(),
                    script.into(),
                    "sh".into(),
                    marker.clone(),
                ],
                &BTreeMap::new(),
                None,
                Duration::from_secs(10),
            )
        })
        .unwrap();
        assert!(Path::new(&marker).exists(), "late holder never detached");
        assert!(run.outcome.abandoned);
        assert!(!run.truncated);
        assert_readers_exit_within_margin();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn clean_one_shot_reports_no_kill() {
        for script in ["exit 0", "true"] {
            let out = spawn_ndjson(
                &["sh".into(), "-c".into(), script.into()],
                &BTreeMap::new(),
                None,
                Duration::from_secs(10),
            )
            .unwrap();
            assert!(!out.outcome.killed, "script {script:?} reported a kill");
            assert!(out.outcome.reaped);
            assert!(out.outcome.drained);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn clean_one_shot_kills_a_background_group_helper() {
        let dir = tempfile::tempdir().unwrap();
        let group_path = dir.path().join("group.pid");
        let helper_path = dir.path().join("helper.pid");
        let out = spawn_ndjson(
            &[
                "sh".into(),
                "-c".into(),
                "sleep 5 >/dev/null 2>&1 & echo $$ > \"$1\"; echo $! > \"$2\"; exit 0".into(),
                "sh".into(),
                group_path.to_string_lossy().into_owned(),
                helper_path.to_string_lossy().into_owned(),
            ],
            &BTreeMap::new(),
            None,
            Duration::from_secs(10),
        )
        .unwrap();
        // `killed` is not asserted: a helper born after the last 20 ms subtree walk is killed by kill_group but not reported (b165 documented gap). The group-gone loop below proves the kill.
        assert!(out.outcome.reaped);
        assert!(out.outcome.drained);

        let group_pid: i32 = std::fs::read_to_string(&group_path)
            .expect("leader wrote its process-group pid")
            .trim()
            .parse()
            .expect("process-group pid is numeric");
        assert!(
            std::fs::read_to_string(&helper_path).is_ok(),
            "background helper did not start"
        );
        let gone_by = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: signal 0 only checks whether this test's process group exists.
            let gone = unsafe { libc::kill(-group_pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            if gone {
                break;
            }
            assert!(
                std::time::Instant::now() < gone_by,
                "clean one-shot left its helper process group alive"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
#[path = "proc_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
mod kill_errno_tests {
    use super::kill_errno_should_warn;

    #[test]
    fn kill_group_errno_classification_silences_esrch_and_warns_other_errors() {
        assert!(!kill_errno_should_warn(libc::ESRCH));
        assert!(kill_errno_should_warn(libc::EPERM));
    }
}
