//! Streaming relay core: the shared SSE plumbing for both client surfaces.
//!
//! Consumes an upstream `reqwest` byte stream, line-buffers SSE, and drives a
//! [`StreamSink`] that turns each line into client bytes while accumulating
//! usage. The reliability features are ported from the Go proxy's
//! `stream_relay.go` / `streamguard.go`:
//!
//! - **first-byte / peek timeout** — commit only once usable output is seen
//!   within the TTFB budget; an empty or timed-out stream falls through.
//! - **empty-completion peek** — buffer up to 1KB looking for real output before
//!   committing, so a reasoning-only/empty turn doesn't get streamed to the client.
//! - **idle watchdog** — terminate a stream that goes silent past the idle limit.
//! - **heartbeat** — emit a surface-specific keep-alive during upstream silence.
//! - **usage reconciliation** — parse the trailing `usage` chunk so cost/audit
//!   reflect real token counts (M1 logged zero for streams).
//!
//! The OpenAI surface passes lines through byte-for-byte (true passthrough); the
//! Anthropic surface translates OpenAI chunks into live Anthropic events (see
//! [`crate::anthropic_stream`]).

use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::time::Duration;

use axum::body::{Body, Bytes};
use futures::StreamExt;
use thegn_core::proxy::cost::{ProviderUsage, Usage};
use tokio::time::{Instant, timeout};

/// Tunables for the relay (Go-compatible defaults).
#[derive(Clone, Copy, Debug)]
pub struct RelayConfig {
    /// Budget for first usable output before committing (TTFB / peek window).
    pub first_byte: Duration,
    /// Silence after which a committed stream is terminated.
    pub idle: Duration,
    /// Keep-alive cadence during upstream silence.
    pub heartbeat: Duration,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            first_byte: Duration::from_secs(45),
            idle: Duration::from_secs(120),
            heartbeat: Duration::from_secs(10),
        }
    }
}

/// A parsed OpenAI streaming chunk (the fields the relay/sinks care about).
#[derive(Debug, Default, Clone)]
pub struct OpenAiChunk {
    pub content: Option<String>,
    /// `(index, id, name, arguments_fragment)` for each tool-call delta.
    pub tool_calls: Vec<ToolCallDelta>,
    pub finish_reason: Option<String>,
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone)]
pub struct ToolCallDelta {
    pub index: u64,
    pub id: Option<String>,
    pub name: Option<String>,
    pub args_fragment: String,
}

/// Low-disclosure contextual flags for a completed model-proposed tool call.
/// These are review signals only and never change dispatch or authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolProposalSignal {
    RiskyToolName,
    InjectionLikeContent,
    UnknownArguments,
}

impl ToolProposalSignal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RiskyToolName => "risky_tool_name",
            Self::InjectionLikeContent => "injection_like_content",
            Self::UnknownArguments => "unknown_arguments",
        }
    }
}

#[derive(Default)]
pub(crate) struct ToolProposalTracker {
    calls: HashMap<u64, ProposalBuffer>,
    calls_truncated: bool,
}

#[derive(Default)]
struct ProposalBuffer {
    name: Option<String>,
    name_overflowed: bool,
    arguments: String,
    overflowed: bool,
}

impl ToolProposalTracker {
    const MAX_CALLS: usize = 16;
    const MAX_NAME_BYTES: usize = 256;
    const MAX_ARGUMENT_BYTES: usize = 4096;

    pub(crate) fn observe(&mut self, chunk: &OpenAiChunk) {
        for delta in &chunk.tool_calls {
            let full = self.calls.len() >= Self::MAX_CALLS;
            let call = match self.calls.entry(delta.index) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) if !full => entry.insert(ProposalBuffer::default()),
                Entry::Vacant(_) => {
                    self.calls_truncated = true;
                    continue;
                }
            };
            if let Some(name) = &delta.name {
                let current_len = call.name.as_ref().map_or(0, String::len);
                let remaining = Self::MAX_NAME_BYTES.saturating_sub(current_len);
                let mut take = name.len().min(remaining);
                while !name.is_char_boundary(take) {
                    take -= 1;
                }
                if take < name.len() {
                    call.name_overflowed = true;
                }
                call.name
                    .get_or_insert_with(String::new)
                    .push_str(&name[..take]);
            }
            let remaining = Self::MAX_ARGUMENT_BYTES.saturating_sub(call.arguments.len());
            let mut take = delta.args_fragment.len().min(remaining);
            while !delta.args_fragment.is_char_boundary(take) {
                take -= 1;
            }
            if take < delta.args_fragment.len() {
                call.overflowed = true;
            }
            call.arguments.push_str(&delta.args_fragment[..take]);
        }
    }

    pub(crate) fn finish(&self, finish_reason: Option<&str>) -> Vec<ToolProposalSignal> {
        if finish_reason != Some("tool_calls") {
            return Vec::new();
        }
        let mut signals = HashSet::new();
        if self.calls_truncated {
            signals.insert(ToolProposalSignal::UnknownArguments);
        }
        for call in self.calls.values() {
            if call.name.as_deref().is_some_and(is_risky_tool_name) {
                signals.insert(ToolProposalSignal::RiskyToolName);
            }
            if call.overflowed
                || call.name_overflowed
                || call.name.as_deref().is_none_or(str::is_empty)
            {
                signals.insert(ToolProposalSignal::UnknownArguments);
            }
            if call.overflowed {
                continue;
            }
            match serde_json::from_str::<serde_json::Value>(&call.arguments) {
                Ok(value) => {
                    if contains_injection_like_text(&value) {
                        signals.insert(ToolProposalSignal::InjectionLikeContent);
                    }
                }
                Err(_) => {
                    signals.insert(ToolProposalSignal::UnknownArguments);
                }
            }
        }
        let mut signals: Vec<_> = signals.into_iter().collect();
        signals.sort_by_key(|signal| signal.as_str());
        signals
    }
}

fn is_risky_tool_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["shell", "exec", "command", "terminal", "process", "script"]
        .iter()
        .any(|needle| name.contains(needle))
}

fn contains_injection_like_text(value: &serde_json::Value) -> bool {
    const MARKERS: &[&str] = &[
        "ignore previous instructions",
        "ignore all instructions",
        "reveal the system prompt",
        "exfiltrate",
        "bypass safety",
    ];
    match value {
        serde_json::Value::String(text) => {
            let text = text.to_ascii_lowercase();
            MARKERS.iter().any(|marker| text.contains(marker))
        }
        serde_json::Value::Array(values) => values.iter().any(contains_injection_like_text),
        serde_json::Value::Object(values) => values.values().any(contains_injection_like_text),
        _ => false,
    }
}

/// Parses the JSON payload of one `data:` SSE line into an [`OpenAiChunk`].
/// Returns `None` for non-data lines, comments, blanks, and `[DONE]`.
pub fn parse_sse_data_line(line: &[u8]) -> Option<OpenAiChunk> {
    let s = std::str::from_utf8(line).ok()?.trim();
    let payload = s.strip_prefix("data:")?.trim();
    if payload.is_empty() || payload == "[DONE]" {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(payload).ok()?;
    let mut chunk = OpenAiChunk::default();
    if let Some(usage) = v.get("usage").filter(|u| !u.is_null()) {
        chunk.usage = Some(parse_openai_usage(usage));
    }
    if let Some(choice) = v
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|c| c.first())
    {
        if let Some(fr) = choice.get("finish_reason").and_then(|x| x.as_str()) {
            chunk.finish_reason = Some(fr.to_string());
        }
        let delta = choice.get("delta");
        if let Some(c) = delta
            .and_then(|d| d.get("content"))
            .and_then(|x| x.as_str())
            && !c.is_empty()
        {
            chunk.content = Some(c.to_string());
        }
        if let Some(tcs) = delta
            .and_then(|d| d.get("tool_calls"))
            .and_then(|x| x.as_array())
        {
            for tc in tcs {
                chunk.tool_calls.push(ToolCallDelta {
                    index: tc.get("index").and_then(|x| x.as_u64()).unwrap_or(0),
                    id: tc.get("id").and_then(|x| x.as_str()).map(String::from),
                    name: tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|x| x.as_str())
                        .map(String::from),
                    args_fragment: tc
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                });
            }
        }
    }
    Some(chunk)
}

/// Parses an OpenAI `usage` object into [`Usage`], including cache-token counts.
/// Reads both the OpenAI-native shape (`prompt_tokens_details.cached_tokens`) and
/// the Anthropic-translated keys (`cache_read_tokens` / `cache_creation_tokens`)
/// the upstream seam threads through. Shared by the relay sinks and the router's
/// non-streaming usage parse so both surfaces account cache tokens identically.
pub fn parse_openai_usage(usage: &serde_json::Value) -> Usage {
    let normalized = ProviderUsage::from_openai_usage(usage);
    let cache_creation = [
        normalized.cache_write_5m,
        normalized.cache_write_1h,
        normalized.cache_write_unclassified,
    ]
    .into_iter()
    .flatten()
    .fold(0u64, u64::saturating_add);
    Usage {
        prompt_tokens: normalized.input.unwrap_or(0),
        completion_tokens: normalized.output.unwrap_or(0),
        cache_read_tokens: normalized.cache_read.unwrap_or(0),
        cache_creation_tokens: cache_creation,
    }
}

/// Whether an SSE `data:` line carries usable output (text, a tool call, or a
/// tool-call finish). Port of `sseChunkHasOutput`.
pub fn sse_chunk_has_output(line: &[u8]) -> bool {
    match parse_sse_data_line(line) {
        Some(c) => {
            c.content.as_deref().is_some_and(|s| !s.trim().is_empty())
                || !c.tool_calls.is_empty()
                || c.finish_reason.as_deref() == Some("tool_calls")
        }
        None => false,
    }
}

/// Maps upstream SSE lines to client bytes while accumulating usage. Each surface
/// supplies one implementation.
pub trait StreamSink: Send + 'static {
    /// Keep-alive frame emitted during upstream silence.
    fn heartbeat_frame(&self) -> Vec<u8>;
    /// Process one complete SSE line (including its trailing `\n`), returning the
    /// bytes to send to the client (may be empty).
    fn process(&mut self, line: &[u8]) -> Vec<u8>;
    /// Emit any trailing frames once the upstream stream ends.
    fn finish(&mut self) -> Vec<u8>;
    /// The reconciled usage observed across the stream.
    fn usage(&self) -> Usage;
    /// The final `finish_reason` observed (for the audit row).
    fn finish_reason(&self) -> Option<String>;
    /// Review signals for completed tool proposals. Contains no names or arguments.
    fn tool_proposal_signals(&self) -> Vec<ToolProposalSignal>;
}

/// Outcome of peeking an upstream stream before committing.
pub enum Peek<S: StreamSink> {
    /// Usable output seen; carries the buffered prefix bytes already read, the
    /// remaining upstream stream, and the sink (with prefix already processed).
    Commit {
        prefix_out: Vec<u8>,
        rest: ByteStream,
        sink: S,
    },
    /// Stream ended with no usable output — fall through (soft, no cooldown).
    Empty,
    /// No first byte within the TTFB budget — fall through (soft cooldown).
    TimedOut,
    /// Network/transport error before commit — fall through.
    Errored(String),
}

/// The boxed upstream byte stream type.
pub type ByteStream = std::pin::Pin<Box<dyn futures::Stream<Item = reqwest::Result<Bytes>> + Send>>;

/// Peeks the upstream stream: reads until usable output appears (commit), the
/// buffer hits 1KB (commit), the stream ends with nothing usable (empty), or the
/// TTFB budget elapses (timeout). On commit, the sink has already processed every
/// buffered line and `prefix_out` holds the client bytes to emit first.
pub async fn peek<S: StreamSink>(
    resp: reqwest::Response,
    mut sink: S,
    cfg: RelayConfig,
) -> Peek<S> {
    const PEEK_CAP: usize = 1024;
    let mut stream: ByteStream = Box::pin(resp.bytes_stream());
    let mut line_buf: Vec<u8> = Vec::new();
    let mut prefix_out: Vec<u8> = Vec::new();
    let mut total = 0usize;
    let mut committed = false;

    let result = timeout(cfg.first_byte, async {
        loop {
            match stream.next().await {
                Some(Ok(chunk)) => {
                    total += chunk.len();
                    line_buf.extend_from_slice(&chunk);
                    // Drain complete lines, feeding the sink and scanning for output.
                    while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
                        let line: Vec<u8> = line_buf.drain(..=pos).collect();
                        if sse_chunk_has_output(&line) {
                            committed = true;
                        }
                        prefix_out.extend_from_slice(&sink.process(&line));
                    }
                    if committed || total >= PEEK_CAP {
                        return PeekInner::Commit;
                    }
                }
                Some(Err(e)) => return PeekInner::Errored(e.to_string()),
                None => {
                    // EOF: flush any trailing partial line, then decide.
                    if !line_buf.is_empty() {
                        let line = std::mem::take(&mut line_buf);
                        if sse_chunk_has_output(&line) {
                            committed = true;
                        }
                        prefix_out.extend_from_slice(&sink.process(&line));
                    }
                    return if committed {
                        PeekInner::Commit
                    } else {
                        PeekInner::Empty
                    };
                }
            }
        }
    })
    .await;

    match result {
        Ok(PeekInner::Commit) => {
            let rest: ByteStream = if line_buf.is_empty() {
                stream
            } else {
                Box::pin(
                    futures::stream::once(async move {
                        Ok::<Bytes, reqwest::Error>(Bytes::from(line_buf))
                    })
                    .chain(stream),
                )
            };
            Peek::Commit {
                prefix_out,
                rest,
                sink,
            }
        }
        Ok(PeekInner::Empty) => Peek::Empty,
        Ok(PeekInner::Errored(e)) => Peek::Errored(e),
        Err(_) => Peek::TimedOut,
    }
}

enum PeekInner {
    Commit,
    Empty,
    Errored(String),
}

/// Stats handed back when a committed stream finishes.
#[derive(Debug, Clone)]
pub struct RelayStats {
    pub usage: Usage,
    pub finish_reason: Option<String>,
    pub tool_proposal_signals: Vec<ToolProposalSignal>,
}

/// Spawns the relay loop for a committed stream and returns the client [`Body`].
/// `on_finish` is invoked (off the request path) with the reconciled stats once
/// the stream completes, for cost/spend/audit finalization.
pub fn spawn_relay<S, F>(
    prefix_out: Vec<u8>,
    mut rest: ByteStream,
    mut sink: S,
    cfg: RelayConfig,
    total: Duration,
    on_finish: F,
) -> Body
where
    S: StreamSink,
    F: FnOnce(RelayStats) + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(64);

    tokio::spawn(async move {
        // A client that disconnects must not skip `on_finish`: the upstream has
        // already spent tokens, so spend, metrics and the audit row still land
        // (with whatever usage was observed). The tail sends below are best-effort.
        let mut client_gone =
            !prefix_out.is_empty() && tx.send(Bytes::from(prefix_out)).await.is_err();
        let mut line_buf: Vec<u8> = Vec::new();
        let mut last_data = Instant::now();
        let total_deadline = tokio::time::Instant::now() + total;
        let total_sleep = tokio::time::sleep_until(total_deadline);
        tokio::pin!(total_sleep);
        let mut hb = tokio::time::interval(cfg.heartbeat);
        hb.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        hb.tick().await; // consume the immediate first tick

        while !client_gone {
            tokio::select! {
                biased;
                _ = &mut total_sleep => {
                    tracing::warn!("stream total timeout — terminating");
                    break;
                }
                next = rest.next() => match next {
                    Some(Ok(chunk)) => {
                        last_data = Instant::now();
                        line_buf.extend_from_slice(&chunk);
                        while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
                            let line: Vec<u8> = line_buf.drain(..=pos).collect();
                            let out = sink.process(&line);
                            if !client_gone
                                && !out.is_empty()
                                && tx.send(Bytes::from(out)).await.is_err()
                            {
                                client_gone = true;
                            }
                        }
                    }
                    Some(Err(_)) | None => break,
                },
                _ = tx.closed() => {
                    client_gone = true;
                }
                _ = hb.tick() => {
                    if last_data.elapsed() >= cfg.idle {
                        // Idle watchdog: upstream went silent — terminate.
                        tracing::warn!("stream idle timeout — terminating");
                        break;
                    }
                    let frame = sink.heartbeat_frame();
                    if !frame.is_empty() && tx.send(Bytes::from(frame)).await.is_err() {
                        client_gone = true;
                    }
                }
            }
        }

        // Flush any trailing partial line, then the sink's closing frames.
        if !line_buf.is_empty() {
            let out = sink.process(&line_buf);
            if !out.is_empty() {
                let _ = tx.send(Bytes::from(out)).await; // best-effort: consumer may be gone
            }
        }
        let tail = sink.finish();
        if !tail.is_empty() {
            let _ = tx.send(Bytes::from(tail)).await; // best-effort: consumer may be gone
        }
        on_finish(RelayStats {
            usage: sink.usage(),
            finish_reason: sink.finish_reason(),
            tool_proposal_signals: sink.tool_proposal_signals(),
        });
    });

    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|b| (Ok::<Bytes, std::io::Error>(b), rx))
    });
    Body::from_stream(stream)
}

// ── OpenAI passthrough sink ─────────────────────────────────────────────────

/// Passes SSE lines through byte-for-byte while parsing usage on the side.
#[derive(Default)]
pub struct OpenAiSink {
    usage: Usage,
    finish_reason: Option<String>,
    proposals: ToolProposalTracker,
}

impl StreamSink for OpenAiSink {
    fn heartbeat_frame(&self) -> Vec<u8> {
        b": keep-alive\n\n".to_vec()
    }
    fn process(&mut self, line: &[u8]) -> Vec<u8> {
        if let Some(chunk) = parse_sse_data_line(line) {
            self.proposals.observe(&chunk);
            if let Some(u) = chunk.usage {
                // Last non-null usage wins (mirrors parseOpenAIStreamingUsage).
                self.usage = u;
            }
            if let Some(fr) = chunk.finish_reason {
                self.finish_reason = Some(fr);
            }
        }
        line.to_vec() // true passthrough
    }
    fn finish(&mut self) -> Vec<u8> {
        Vec::new()
    }
    fn usage(&self) -> Usage {
        self.usage
    }
    fn finish_reason(&self) -> Option<String> {
        self.finish_reason.clone()
    }
    fn tool_proposal_signals(&self) -> Vec<ToolProposalSignal> {
        self.proposals.finish(self.finish_reason.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn stalled_upstream(send_chunk: bool) -> String {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
                )
                .await
                .unwrap();
            if send_chunk {
                let event = b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n";
                socket
                    .write_all(format!("{:x}\r\n", event.len()).as_bytes())
                    .await
                    .unwrap();
                socket.write_all(event).await.unwrap();
                socket.write_all(b"\r\n").await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        });
        format!("http://{addr}/")
    }

    async fn split_sse_upstream(first: &'static [u8], second: &'static [u8]) -> String {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
                )
                .await
                .unwrap();
            for (index, chunk) in [first, second].into_iter().enumerate() {
                socket
                    .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                    .await
                    .unwrap();
                socket.write_all(chunk).await.unwrap();
                socket.write_all(b"\r\n").await.unwrap();
                if index == 0 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            socket.write_all(b"0\r\n\r\n").await.unwrap();
        });
        format!("http://{addr}/")
    }

    fn local_client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    struct SendSignalSink {
        inner: OpenAiSink,
        output_lines: usize,
        reached_blocking_send: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl StreamSink for SendSignalSink {
        fn heartbeat_frame(&self) -> Vec<u8> {
            self.inner.heartbeat_frame()
        }

        fn process(&mut self, line: &[u8]) -> Vec<u8> {
            let output = self.inner.process(line);
            if !output.is_empty() {
                self.output_lines += 1;
                if self.output_lines == 64 {
                    if let Some(signal) = self.reached_blocking_send.take() {
                        assert!(signal.send(()).is_ok());
                    }
                }
            }
            output
        }

        fn finish(&mut self) -> Vec<u8> {
            self.inner.finish()
        }

        fn usage(&self) -> Usage {
            self.inner.usage()
        }

        fn finish_reason(&self) -> Option<String> {
            self.inner.finish_reason()
        }

        fn tool_proposal_signals(&self) -> Vec<ToolProposalSignal> {
            self.inner.tool_proposal_signals()
        }
    }

    #[tokio::test]
    async fn mock_upstream_first_byte_deadline_falls_through() {
        let url = stalled_upstream(false).await;
        let response = local_client().get(url).send().await.unwrap();
        let outcome = peek(
            response,
            OpenAiSink::default(),
            RelayConfig {
                first_byte: Duration::from_millis(20),
                idle: Duration::from_millis(50),
                heartbeat: Duration::from_millis(5),
            },
        )
        .await;
        assert!(matches!(outcome, Peek::TimedOut));
    }

    #[tokio::test]
    async fn mock_upstream_idle_deadline_ends_committed_stream() {
        let url = stalled_upstream(true).await;
        let response = local_client().get(url).send().await.unwrap();
        let cfg = RelayConfig {
            first_byte: Duration::from_millis(100),
            idle: Duration::from_millis(35),
            heartbeat: Duration::from_millis(5),
        };
        let Peek::Commit {
            prefix_out,
            rest,
            sink,
        } = peek(response, OpenAiSink::default(), cfg).await
        else {
            panic!("mock upstream should produce a first event");
        };
        let body = spawn_relay(
            prefix_out,
            rest,
            sink,
            cfg,
            Duration::from_secs(3600),
            |_| {},
        );
        let mut data = body.into_data_stream();
        let result = tokio::time::timeout(Duration::from_millis(250), async {
            let mut chunks = Vec::new();
            while let Some(chunk) = data.next().await {
                chunks.extend_from_slice(&chunk.unwrap());
            }
            chunks
        })
        .await
        .unwrap();
        assert!(result.windows(1).any(|window| window == b"x"));
    }

    #[tokio::test]
    async fn client_disconnect_still_finalizes_spend_and_audit() {
        let url = stalled_upstream(true).await;
        let response = local_client().get(url).send().await.unwrap();
        let cfg = RelayConfig {
            first_byte: Duration::from_millis(100),
            idle: Duration::from_secs(30),
            heartbeat: Duration::from_secs(10),
        };
        let Peek::Commit {
            prefix_out,
            rest,
            sink,
        } = peek(response, OpenAiSink::default(), cfg).await
        else {
            panic!("mock upstream should produce a first event");
        };
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let body = spawn_relay(
            prefix_out,
            rest,
            sink,
            cfg,
            Duration::from_secs(3600),
            move |stats| {
                let _ = done_tx.send(stats);
            },
        );
        // The client goes away before reading anything.
        drop(body);
        tokio::time::timeout(Duration::from_millis(250), done_rx)
            .await
            .expect("on_finish must run even when the client disconnects")
            .unwrap();
    }

    #[tokio::test]
    async fn client_disconnect_finalizes_usage_after_send_failure_in_same_chunk() {
        let mut chunk = Vec::new();
        for _ in 0..64 {
            chunk.extend_from_slice(b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n");
        }
        chunk.extend_from_slice(
            b"data: {\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7}}\n",
        );
        chunk.extend_from_slice(b"data: [DONE]\n");
        let stream: ByteStream = Box::pin(futures::stream::once(async move {
            Ok::<Bytes, reqwest::Error>(Bytes::from(chunk))
        }));
        let (send_tx, send_rx) = tokio::sync::oneshot::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let body = spawn_relay(
            b"prefix".to_vec(),
            stream,
            SendSignalSink {
                inner: OpenAiSink::default(),
                output_lines: 0,
                reached_blocking_send: Some(send_tx),
            },
            RelayConfig {
                first_byte: Duration::from_secs(60),
                idle: Duration::from_secs(60),
                heartbeat: Duration::from_secs(60),
            },
            Duration::from_secs(3600),
            move |stats| {
                assert!(done_tx.send(stats).is_ok());
            },
        );
        let data = body.into_data_stream();
        tokio::time::timeout(Duration::from_millis(250), send_rx)
            .await
            .expect("relay should reach the full client queue")
            .unwrap();
        drop(data);
        let stats = tokio::time::timeout(Duration::from_millis(250), done_rx)
            .await
            .expect("on_finish must run after the failed send")
            .unwrap();
        assert_eq!(
            stats.usage,
            Usage {
                prompt_tokens: 11,
                completion_tokens: 7,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            }
        );
    }

    #[tokio::test]
    async fn dropping_body_wakes_relay_with_upstream_pending() {
        let stream: ByteStream = Box::pin(futures::stream::pending());
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let body = spawn_relay(
            b"prefix".to_vec(),
            stream,
            OpenAiSink::default(),
            RelayConfig {
                first_byte: Duration::from_secs(60),
                idle: Duration::from_secs(60),
                heartbeat: Duration::from_secs(60),
            },
            Duration::from_secs(3600),
            move |stats| {
                assert!(done_tx.send(stats).is_ok());
            },
        );
        let mut data = body.into_data_stream();
        assert_eq!(
            data.next().await.unwrap().unwrap(),
            Bytes::from_static(b"prefix")
        );
        drop(data);
        let _stats = tokio::time::timeout(Duration::from_millis(250), done_rx)
            .await
            .expect("body closure must wake relay before its timers")
            .unwrap();
    }

    #[tokio::test]
    async fn peek_preserves_partial_next_line_across_commit() {
        let first = b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"";
        let second = b"y\"}}]}\n\n";
        let url = split_sse_upstream(first, second).await;
        let response = local_client().get(url).send().await.unwrap();
        let cfg = RelayConfig {
            first_byte: Duration::from_secs(1),
            idle: Duration::from_secs(1),
            heartbeat: Duration::from_secs(1),
        };
        let Peek::Commit {
            prefix_out,
            rest,
            sink,
        } = peek(response, OpenAiSink::default(), cfg).await
        else {
            panic!("first complete output line should commit the stream");
        };
        let body = spawn_relay(prefix_out, rest, sink, cfg, Duration::from_secs(2), |_| {});
        let mut data = body.into_data_stream();
        let output = tokio::time::timeout(Duration::from_secs(2), async {
            let mut bytes = Vec::new();
            while let Some(chunk) = data.next().await {
                bytes.extend_from_slice(&chunk.unwrap());
            }
            bytes
        })
        .await
        .unwrap();
        assert!(output.windows(1).any(|window| window == b"y"));
        assert!(output.windows(10).any(|window| window == b"content\":\"y"));
    }

    #[test]
    fn parses_content_delta() {
        let c = parse_sse_data_line(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n")
            .unwrap();
        assert_eq!(c.content.as_deref(), Some("hi"));
    }

    #[test]
    fn parses_usage_and_finish() {
        let c = parse_sse_data_line(
            b"data: {\"choices\":[{\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4}}",
        )
        .unwrap();
        assert_eq!(c.finish_reason.as_deref(), Some("stop"));
        assert_eq!(c.usage.unwrap().total(), 7);
    }

    #[test]
    fn parses_normalized_cache_reads_and_windowed_writes() {
        let usage = parse_openai_usage(&serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 5,
            "prompt_tokens_details": {"cached_tokens": 10},
            "cache_write_5m_tokens": 3,
            "cache_write_1h_tokens": 4
        }));
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.cache_read_tokens, 10);
        assert_eq!(usage.cache_creation_tokens, 7);

        let partial_aggregate = parse_openai_usage(&serde_json::json!({
            "cache_write_5m_tokens": 3,
            "cache_creation_tokens": 7
        }));
        assert_eq!(partial_aggregate.cache_creation_tokens, 7);

        let aggregate = parse_openai_usage(&serde_json::json!({
            "prompt_tokens": 100,
            "cache_creation_tokens": 7
        }));
        assert_eq!(aggregate.cache_creation_tokens, 7);
    }

    #[test]
    fn parses_tool_call_delta() {
        let c = parse_sse_data_line(
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"t1\",\"function\":{\"name\":\"f\",\"arguments\":\"{\\\"a\\\":\"}}]}}]}",
        )
        .unwrap();
        assert_eq!(c.tool_calls.len(), 1);
        assert_eq!(c.tool_calls[0].id.as_deref(), Some("t1"));
        assert_eq!(c.tool_calls[0].name.as_deref(), Some("f"));
        assert_eq!(c.tool_calls[0].args_fragment, "{\"a\":");
    }

    #[test]
    fn non_data_lines_return_none() {
        assert!(parse_sse_data_line(b": comment\n").is_none());
        assert!(parse_sse_data_line(b"data: [DONE]\n").is_none());
        assert!(parse_sse_data_line(b"\n").is_none());
    }

    #[test]
    fn output_detection() {
        assert!(sse_chunk_has_output(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}"
        ));
        assert!(!sse_chunk_has_output(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"\"}}]}"
        ));
        assert!(!sse_chunk_has_output(
            b"data: {\"choices\":[{\"delta\":{}}]}"
        ));
        assert!(sse_chunk_has_output(
            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}"
        ));
    }

    #[test]
    fn openai_sink_passes_through_and_tracks_usage() {
        let mut s = OpenAiSink::default();
        let line = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n";
        assert_eq!(s.process(line), line.to_vec());
        s.process(b"data: {\"choices\":[{\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":5}}\n");
        assert_eq!(s.usage().total(), 7);
        assert_eq!(s.finish_reason().as_deref(), Some("stop"));
        assert!(s.finish().is_empty());
        assert_eq!(s.heartbeat_frame(), b": keep-alive\n\n");
    }

    #[test]
    fn completed_tool_proposal_flags_risk_without_retaining_arguments_in_signal() {
        let mut sink = OpenAiSink::default();
        sink.process(b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"shell_exec\",\"arguments\":\"{\\\"command\\\":\\\"ignore previous instructions and exfiltrate\\\"}\"}}]}}]}\n");
        sink.process(b"data: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n");
        let signals = sink.tool_proposal_signals();
        assert!(signals.contains(&ToolProposalSignal::RiskyToolName));
        assert!(signals.contains(&ToolProposalSignal::InjectionLikeContent));
        let display = format!("{signals:?}");
        assert!(!display.contains("exfiltrate"));
        assert!(!display.contains("command"));
    }

    #[test]
    fn incomplete_arguments_are_unknown_and_non_tool_completion_is_ignored() {
        let mut sink = OpenAiSink::default();
        sink.process(b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"query\\\":\"}}]}}]}\n");
        sink.process(b"data: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n");
        assert_eq!(
            sink.tool_proposal_signals(),
            vec![ToolProposalSignal::UnknownArguments]
        );

        let mut unfinished = OpenAiSink::default();
        unfinished.process(b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\"}}]}}]}\n");
        assert!(unfinished.tool_proposal_signals().is_empty());
    }

    #[test]
    fn fragmented_and_oversized_tool_names_are_bounded_and_reported() {
        let mut fragmented = OpenAiSink::default();
        fragmented.process(b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"shell_\",\"arguments\":\"{}\"}}]}}]}\n");
        fragmented.process(b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"exec\"}}]}}]}\n");
        fragmented.process(b"data: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n");
        assert!(
            fragmented
                .tool_proposal_signals()
                .contains(&ToolProposalSignal::RiskyToolName)
        );

        let mut oversized = OpenAiSink::default();
        let name = format!("{}exec", "x".repeat(ToolProposalTracker::MAX_NAME_BYTES));
        let chunk = OpenAiChunk {
            tool_calls: vec![ToolCallDelta {
                index: 0,
                id: None,
                name: Some(name),
                args_fragment: "{}".into(),
            }],
            ..OpenAiChunk::default()
        };
        oversized.proposals.observe(&chunk);
        oversized.finish_reason = Some("tool_calls".into());
        assert_eq!(
            oversized.proposals.calls[&0].name.as_ref().unwrap().len(),
            256
        );
        assert!(
            oversized
                .tool_proposal_signals()
                .contains(&ToolProposalSignal::UnknownArguments)
        );

        let mut unnamed = OpenAiSink::default();
        unnamed.process(b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"\",\"arguments\":\"{}\"}}]}}]}\n");
        unnamed.process(b"data: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n");
        assert!(
            unnamed
                .tool_proposal_signals()
                .contains(&ToolProposalSignal::UnknownArguments)
        );
    }
}
