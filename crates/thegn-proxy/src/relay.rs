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
//! `crate::anthropic_stream`).

use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::time::Duration;

use axum::body::{Body, Bytes};
use futures::StreamExt;
use thegn_core::proxy::cost::{ProviderUsage, Usage};
use tokio::time::{Instant, timeout, timeout_at};

const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;
const ERROR_FRAME_GRACE: Duration = Duration::from_millis(100);

#[cfg(test)]
mod test_probe {
    use std::cell::Cell;

    thread_local! {
        static PARSE_CALLS: Cell<usize> = const { Cell::new(0) };
        static OUTPUT_CHECKS: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn record_parse() {
        PARSE_CALLS.with(|calls| calls.set(calls.get() + 1));
    }

    pub(super) fn take_parses() -> usize {
        PARSE_CALLS.with(|calls| calls.replace(0))
    }

    pub(super) fn record_output_check() {
        OUTPUT_CHECKS.with(|checks| checks.set(checks.get() + 1));
    }

    pub(super) fn take_output_checks() -> usize {
        OUTPUT_CHECKS.with(|checks| checks.replace(0))
    }
}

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
    #[cfg(test)]
    test_probe::record_parse();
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

/// Whether a parsed SSE chunk carries usable output (text, a tool call, or a
/// tool-call finish).
pub(crate) fn chunk_has_output(chunk: &OpenAiChunk) -> bool {
    #[cfg(test)]
    test_probe::record_output_check();
    chunk
        .content
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || !chunk.tool_calls.is_empty()
        || chunk.finish_reason.as_deref() == Some("tool_calls")
}

/// Whether an SSE `data:` line carries usable output (text, a tool call, or a
/// tool-call finish). Port of `sseChunkHasOutput`.
pub fn sse_chunk_has_output(line: &[u8]) -> bool {
    parse_sse_data_line(line)
        .as_ref()
        .is_some_and(chunk_has_output)
}

/// Maps upstream SSE lines to client bytes while accumulating usage. Each surface
/// supplies one implementation.
pub trait StreamSink: Send + 'static {
    /// Keep-alive frame emitted during upstream silence.
    fn heartbeat_frame(&self) -> Vec<u8>;
    /// Frame telling the client the stream was cut short; sent at most once,
    /// never after finish frames.
    fn error_frame(&self, end: StreamEnd) -> Vec<u8>;
    /// Process one complete SSE line (including its trailing `\n`), returning the
    /// bytes to send to the client (may be empty).
    fn process(&mut self, line: &[u8]) -> Vec<u8>;
    /// Process one complete SSE line and report whether it carried usable output.
    /// Used only while peeking before commit; implementations override this to
    /// parse the line only once.
    fn process_line(&mut self, line: &[u8]) -> (Vec<u8>, bool) {
        let has_output = sse_chunk_has_output(line);
        (self.process(line), has_output)
    }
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
    /// unfinished line, the remaining upstream stream, and the sink (with prefix
    /// already processed).
    Commit {
        prefix_out: Vec<u8>,
        partial_line: Vec<u8>,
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

/// Processes one complete line and clears the buffer while retaining its
/// capacity for the next line in the stream.
fn process_line_and_clear<S: StreamSink>(sink: &mut S, line_buf: &mut Vec<u8>) -> (Vec<u8>, bool) {
    let result = sink.process_line(line_buf);
    line_buf.clear();
    result
}

/// Processes one committed complete line and clears the buffer while retaining
/// its capacity for the next line in the stream.
fn process_and_clear<S: StreamSink>(sink: &mut S, line_buf: &mut Vec<u8>) -> Vec<u8> {
    let out = sink.process(line_buf);
    line_buf.clear();
    out
}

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
                    // Append incrementally so an upstream chunk without newlines cannot
                    // grow the retained line buffer beyond the configured limit.
                    let mut start = 0;
                    while start < chunk.len() {
                        let end = match chunk[start..].iter().position(|&b| b == b'\n') {
                            Some(pos) => start + pos + 1,
                            None => chunk.len(),
                        };
                        if line_buf.len().saturating_add(end - start) > MAX_SSE_LINE_BYTES {
                            if committed {
                                line_buf.clear();
                                stream = Box::pin(futures::stream::empty());
                                return PeekInner::Commit;
                            }
                            return PeekInner::Empty;
                        }
                        line_buf.extend_from_slice(&chunk[start..end]);
                        start = end;
                        if line_buf.last() != Some(&b'\n') {
                            break;
                        }
                        let (out, has_output) = process_line_and_clear(&mut sink, &mut line_buf);
                        if has_output {
                            committed = true;
                        }
                        prefix_out.extend_from_slice(&out);
                    }
                    if committed || total >= PEEK_CAP {
                        return PeekInner::Commit;
                    }
                }
                Some(Err(e)) => return PeekInner::Errored(e.to_string()),
                None => {
                    // EOF: flush any trailing partial line, then decide.
                    if !line_buf.is_empty() {
                        let (out, has_output) = process_line_and_clear(&mut sink, &mut line_buf);
                        if has_output {
                            committed = true;
                        }
                        prefix_out.extend_from_slice(&out);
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
        Ok(PeekInner::Commit) => Peek::Commit {
            prefix_out,
            partial_line: line_buf,
            rest: stream,
            sink,
        },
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

/// Why a committed stream's relay loop ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamEnd {
    Eof,
    UpstreamError,
    IdleTimeout,
    TotalTimeout,
    LineCap,
    ClientGone,
}

impl StreamEnd {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Eof => "eof",
            Self::UpstreamError => "upstream_error",
            Self::IdleTimeout => "idle_timeout",
            Self::TotalTimeout => "total_timeout",
            Self::LineCap => "line_cap",
            Self::ClientGone => "client_gone",
        }
    }

    /// The upstream side cut the stream short (the client did not leave).
    pub fn is_truncation(self) -> bool {
        matches!(
            self,
            Self::UpstreamError | Self::IdleTimeout | Self::TotalTimeout | Self::LineCap
        )
    }
}

/// Stats handed back when a committed stream finishes.
#[derive(Debug, Clone)]
pub struct RelayStats {
    pub usage: Usage,
    pub finish_reason: Option<String>,
    pub tool_proposal_signals: Vec<ToolProposalSignal>,
    pub end: StreamEnd,
}

async fn send_before_deadline(
    tx: &tokio::sync::mpsc::Sender<Bytes>,
    bytes: Bytes,
    total_deadline: tokio::time::Instant,
    idle_deadline: tokio::time::Instant,
) -> bool {
    matches!(
        timeout_at(total_deadline.min(idle_deadline), tx.send(bytes)).await,
        Ok(Ok(()))
    )
}

fn send_failure_end(
    tx: &tokio::sync::mpsc::Sender<Bytes>,
    total_deadline: Instant,
    idle_deadline: Instant,
) -> StreamEnd {
    if tx.is_closed() {
        StreamEnd::ClientGone
    } else if Instant::now() >= total_deadline {
        StreamEnd::TotalTimeout
    } else if Instant::now() >= idle_deadline {
        StreamEnd::IdleTimeout
    } else {
        StreamEnd::ClientGone
    }
}

/// Spawns the relay loop for a committed stream and returns the client [`Body`].
/// `on_finish` is invoked (off the request path) with the reconciled stats once
/// the stream completes, for cost/spend/audit finalization.
pub fn spawn_relay<S, F>(
    prefix_out: Vec<u8>,
    partial_line: Vec<u8>,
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
        let total_deadline = tokio::time::Instant::now() + total;
        let mut last_data = Instant::now();
        if !prefix_out.is_empty()
            && !send_before_deadline(
                &tx,
                Bytes::from(prefix_out),
                total_deadline,
                last_data + cfg.idle,
            )
            .await
        {
            drop(tx);
            on_finish(RelayStats {
                usage: sink.usage(),
                finish_reason: sink.finish_reason(),
                tool_proposal_signals: sink.tool_proposal_signals(),
                end: StreamEnd::ClientGone,
            });
            return;
        }
        let mut client_gone = false;
        let mut line_buf = partial_line;
        let total_sleep = tokio::time::sleep_until(total_deadline);
        tokio::pin!(total_sleep);
        let mut hb = tokio::time::interval(cfg.heartbeat);
        hb.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        hb.tick().await; // consume the immediate first tick
        let mut end = None;

        'relay: while !client_gone && end.is_none() {
            tokio::select! {
                biased;
                _ = &mut total_sleep => {
                    tracing::warn!("stream total timeout — terminating");
                    end = Some(StreamEnd::TotalTimeout);
                    break;
                }
                next = rest.next() => match next {
                    Some(Ok(chunk)) => {
                        last_data = Instant::now();
                        let mut start = 0;
                        while start < chunk.len() {
                            let line_end = match chunk[start..].iter().position(|&b| b == b'\n') {
                                Some(pos) => start + pos + 1,
                                None => chunk.len(),
                            };
                            if line_buf.len().saturating_add(line_end - start)
                                > MAX_SSE_LINE_BYTES
                            {
                                line_buf.clear();
                                tracing::warn!("stream SSE line exceeded size limit — terminating");
                                end = Some(StreamEnd::LineCap);
                                break 'relay;
                            }
                            line_buf.extend_from_slice(&chunk[start..line_end]);
                            start = line_end;
                            if line_buf.last() != Some(&b'\n') {
                                break;
                            }
                            let out = process_and_clear(&mut sink, &mut line_buf);
                            if !client_gone
                                && !out.is_empty()
                                && !send_before_deadline(
                                    &tx,
                                    Bytes::from(out),
                                    total_deadline,
                                    last_data + cfg.idle,
                                )
                                .await
                            {
                                // Keep parsing the rest of this buffered chunk so
                                // usage and finish_reason still reach accounting.
                                let cause = send_failure_end(
                                    &tx,
                                    total_deadline,
                                    last_data + cfg.idle,
                                );
                                client_gone = cause == StreamEnd::ClientGone;
                                end = Some(cause);
                            }
                        }
                        if tx.is_closed() {
                            // The biased select polls the upstream first; do not
                            // keep consuming ready output-free chunks for a gone
                            // client after parsing the chunk in flight.
                            client_gone = true;
                        }
                    }
                    Some(Err(_)) => {
                        end = Some(StreamEnd::UpstreamError);
                        break;
                    }
                    None => {
                        end = Some(StreamEnd::Eof);
                        break;
                    }
                },
                _ = tx.closed(), if !client_gone => {
                    client_gone = true;
                    end = Some(StreamEnd::ClientGone);
                }
                _ = hb.tick() => {
                    if last_data.elapsed() >= cfg.idle {
                        // Idle watchdog: upstream went silent — terminate.
                        tracing::warn!("stream idle timeout — terminating");
                        end = Some(StreamEnd::IdleTimeout);
                        break;
                    }
                    let frame = sink.heartbeat_frame();
                    if !client_gone
                        && !frame.is_empty()
                        && !send_before_deadline(
                            &tx,
                            Bytes::from(frame),
                            total_deadline,
                            last_data + cfg.idle,
                        )
                        .await
                    {
                        let cause = send_failure_end(
                            &tx,
                            total_deadline,
                            last_data + cfg.idle,
                        );
                        client_gone = cause == StreamEnd::ClientGone;
                        end = Some(cause);
                    }
                }
            }
        }
        let mut end = end.unwrap_or(StreamEnd::ClientGone);

        // Flush any trailing partial line, then the sink's closing frames.
        if end == StreamEnd::Eof && !line_buf.is_empty() {
            let out = process_and_clear(&mut sink, &mut line_buf);
            if !out.is_empty()
                && !send_before_deadline(
                    &tx,
                    Bytes::from(out),
                    total_deadline,
                    last_data + cfg.idle,
                )
                .await
            {
                tracing::debug!("stream trailing line could not be delivered before deadline");
                end = send_failure_end(&tx, total_deadline, last_data + cfg.idle);
            }
        }
        let tail = sink.finish();
        if end == StreamEnd::Eof
            && !tail.is_empty()
            && !send_before_deadline(&tx, Bytes::from(tail), total_deadline, last_data + cfg.idle)
                .await
        {
            tracing::debug!("stream closing frames could not be delivered before deadline");
            end = send_failure_end(&tx, total_deadline, last_data + cfg.idle);
        }
        if end.is_truncation() && !client_gone {
            let frame = sink.error_frame(end);
            if !frame.is_empty()
                && !matches!(
                    timeout(ERROR_FRAME_GRACE, tx.send(Bytes::from(frame))).await,
                    Ok(Ok(()))
                )
            {
                tracing::debug!(
                    cause = end.as_str(),
                    "stream error frame could not be delivered"
                );
            }
        }
        on_finish(RelayStats {
            usage: sink.usage(),
            finish_reason: sink.finish_reason(),
            tool_proposal_signals: sink.tool_proposal_signals(),
            end,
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

impl OpenAiSink {
    fn absorb(&mut self, parsed: Option<OpenAiChunk>) {
        if let Some(chunk) = parsed {
            self.proposals.observe(&chunk);
            if let Some(u) = chunk.usage {
                // Last non-null usage wins (mirrors parseOpenAIStreamingUsage).
                self.usage = u;
            }
            if let Some(fr) = chunk.finish_reason {
                self.finish_reason = Some(fr);
            }
        }
    }
}

impl StreamSink for OpenAiSink {
    fn heartbeat_frame(&self) -> Vec<u8> {
        b": keep-alive\n\n".to_vec()
    }
    fn error_frame(&self, end: StreamEnd) -> Vec<u8> {
        let cause = end.as_str();
        let message = format!("upstream stream ended early: {cause}");
        let payload = serde_json::json!({
            "error": {"message": message, "type": "proxy_error", "code": cause}
        });
        let Ok(payload) = serde_json::to_vec(&payload) else {
            return Vec::new();
        };
        let mut frame = b"data: ".to_vec();
        frame.extend_from_slice(&payload);
        frame.extend_from_slice(b"\n\n");
        frame
    }
    fn process(&mut self, line: &[u8]) -> Vec<u8> {
        let parsed = parse_sse_data_line(line);
        self.absorb(parsed);
        line.to_vec() // true passthrough
    }
    fn process_line(&mut self, line: &[u8]) -> (Vec<u8>, bool) {
        let parsed = parse_sse_data_line(line);
        let has_output = parsed.as_ref().is_some_and(chunk_has_output);
        self.absorb(parsed);
        (line.to_vec(), has_output) // true passthrough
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

    #[tokio::test]
    async fn blocked_client_send_observes_whichever_stream_deadline_is_first() {
        for (idle, total) in [
            (Duration::from_millis(30), Duration::from_secs(1)),
            (Duration::from_secs(1), Duration::from_millis(30)),
        ] {
            let chunks = futures::stream::iter((0..100).map(|_| {
                Ok::<_, reqwest::Error>(Bytes::from_static(
                    b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n",
                ))
            }));
            let rest: ByteStream = Box::pin(chunks.chain(futures::stream::pending()));
            let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
            let body = spawn_relay(
                Vec::new(),
                Vec::new(),
                rest,
                OpenAiSink::default(),
                RelayConfig {
                    first_byte: Duration::from_secs(1),
                    idle,
                    heartbeat: Duration::from_secs(1),
                },
                total,
                move |_| {
                    let _ = finished_tx.send(());
                },
            );
            let _body_stays_alive_and_unread = body;
            tokio::time::timeout(Duration::from_millis(250), finished_rx)
                .await
                .expect("deadline should finish the blocked relay")
                .expect("relay should invoke on_finish");
        }
    }

    #[tokio::test]
    async fn client_disconnect_still_parses_buffered_usage() {
        let chunk = b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7}}\ndata: [DONE]\n".to_vec();
        let rest: ByteStream = Box::pin(futures::stream::once(async move {
            Ok::<_, reqwest::Error>(Bytes::from(chunk))
        }));
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let body = spawn_relay(
            Vec::new(),
            Vec::new(),
            rest,
            OpenAiSink::default(),
            RelayConfig {
                first_byte: Duration::from_secs(1),
                idle: Duration::from_secs(1),
                heartbeat: Duration::from_secs(1),
            },
            Duration::from_secs(1),
            move |stats| {
                assert!(done_tx.send(stats).is_ok());
            },
        );
        drop(body);
        let stats = tokio::time::timeout(Duration::from_millis(250), done_rx)
            .await
            .expect("relay should finalize after client disconnect")
            .expect("on_finish should run");
        assert_eq!(stats.usage.prompt_tokens, 11);
        assert_eq!(stats.usage.completion_tokens, 7);
        assert_eq!(stats.end, StreamEnd::ClientGone);
    }

    #[tokio::test]
    async fn dropping_body_wakes_relay_with_upstream_pending() {
        let rest: ByteStream = Box::pin(futures::stream::pending());
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let body = spawn_relay(
            Vec::new(),
            Vec::new(),
            rest,
            OpenAiSink::default(),
            RelayConfig {
                first_byte: Duration::from_secs(1),
                idle: Duration::from_secs(60),
                heartbeat: Duration::from_secs(60),
            },
            Duration::from_secs(3600),
            move |stats| {
                assert!(done_tx.send(stats).is_ok());
            },
        );
        drop(body);
        tokio::time::timeout(Duration::from_millis(250), done_rx)
            .await
            .expect("body closure must wake the relay before its timers")
            .expect("on_finish should run");
    }

    #[tokio::test]
    async fn client_disconnect_stops_after_current_output_free_chunk() {
        let polls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stream_polls = polls.clone();
        let chunks = futures::stream::unfold(0usize, move |index| {
            let stream_polls = stream_polls.clone();
            async move {
                stream_polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if index < 8 {
                    Some((
                        Ok::<_, reqwest::Error>(Bytes::from_static(b": keep-alive\n")),
                        index + 1,
                    ))
                } else {
                    None
                }
            }
        });
        let rest: ByteStream = Box::pin(chunks);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let body = spawn_relay(
            Vec::new(),
            Vec::new(),
            rest,
            crate::anthropic_stream::AnthropicSink::new("msg", "model", 0),
            RelayConfig {
                first_byte: Duration::from_secs(1),
                idle: Duration::from_secs(60),
                heartbeat: Duration::from_secs(60),
            },
            Duration::from_secs(3600),
            move |stats| {
                assert!(done_tx.send(stats).is_ok());
            },
        );
        drop(body);
        tokio::time::timeout(Duration::from_millis(250), done_rx)
            .await
            .expect("relay should finalize after client disconnect")
            .expect("on_finish should run");
        assert_eq!(
            polls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "relay must stop after the output-free chunk in flight"
        );
    }

    #[tokio::test]
    async fn normal_eof_closing_frames_wait_for_client_capacity_within_deadline() {
        let chunks = futures::stream::iter((0..64).map(|_| {
            Ok::<_, reqwest::Error>(Bytes::from_static(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n",
            ))
        }));
        let rest: ByteStream = Box::pin(chunks);
        let body = spawn_relay(
            Vec::new(),
            Vec::new(),
            rest,
            crate::anthropic_stream::AnthropicSink::new("msg", "model", 0),
            RelayConfig {
                first_byte: Duration::from_secs(1),
                idle: Duration::from_secs(1),
                heartbeat: Duration::from_secs(1),
            },
            Duration::from_secs(1),
            |_| {},
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        let output = body
            .into_data_stream()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|chunk| chunk.unwrap())
            .collect::<Vec<_>>();
        let output = output
            .iter()
            .flat_map(|chunk| chunk.iter().copied())
            .collect::<Vec<_>>();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("event: message_stop"));
    }

    /// Nothing of the oversized line is relayed: the client gets the error
    /// frame that names the cause, and nothing else.
    fn assert_only_line_cap_frame(output: &[u8]) {
        let expected = OpenAiSink::default().error_frame(StreamEnd::LineCap);
        assert!(expected.windows(8).any(|part| part == b"line_cap"));
        assert_eq!(
            String::from_utf8_lossy(output),
            String::from_utf8_lossy(&expected)
        );
    }

    #[tokio::test]
    async fn oversized_unterminated_sse_line_is_dropped() {
        let bytes = Bytes::from(vec![b'x'; MAX_SSE_LINE_BYTES + 1]);
        let rest: ByteStream =
            Box::pin(futures::stream::iter(vec![Ok::<_, reqwest::Error>(bytes)]));
        let body = spawn_relay(
            Vec::new(),
            Vec::new(),
            rest,
            OpenAiSink::default(),
            RelayConfig::default(),
            Duration::from_secs(1),
            |_| {},
        );
        let mut data = body.into_data_stream();
        let mut output = Vec::new();
        while let Some(chunk) = data.next().await {
            output.extend_from_slice(&chunk.unwrap());
        }
        assert_only_line_cap_frame(&output);
    }

    async fn chunked_upstream(chunks: Vec<Vec<u8>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // Read the whole request first: closing a socket with unread bytes
            // sends a reset that can race the client's read of the last chunks.
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut buf).await.unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..read]);
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
                )
                .await
                .unwrap();
            for chunk in chunks {
                socket
                    .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                    .await
                    .unwrap();
                socket.write_all(&chunk).await.unwrap();
                socket.write_all(b"\r\n").await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            socket.write_all(b"0\r\n\r\n").await.unwrap();
        });
        format!("http://{addr}/")
    }

    #[tokio::test]
    async fn peek_handoff_preserves_partial_line_for_cap_and_valid_line_checks() {
        let mut oversized_suffix = vec![b'y'; MAX_SSE_LINE_BYTES - 512];
        oversized_suffix.push(b'\n');
        for (suffix, expect_full_line) in [(oversized_suffix, false), (b"\n".to_vec(), true)] {
            let mut first = if expect_full_line {
                b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}".to_vec()
            } else {
                vec![b'x'; 1024]
            };
            first.resize(1024, b' ');
            let expected_len = first.len() + suffix.len();
            let url = chunked_upstream(vec![first, suffix]).await;
            let response = thegn_svc::reqwest_client().get(url).send().await.unwrap();
            let cfg = RelayConfig {
                first_byte: Duration::from_secs(1),
                idle: Duration::from_secs(1),
                heartbeat: Duration::from_secs(1),
            };
            let Peek::Commit {
                prefix_out,
                partial_line,
                rest,
                sink,
            } = peek(response, OpenAiSink::default(), cfg).await
            else {
                panic!("the 1 KiB peek cap should commit the response");
            };
            let body = spawn_relay(
                prefix_out,
                partial_line,
                rest,
                sink,
                cfg,
                Duration::from_secs(2),
                |_| {},
            );
            let output = body
                .into_data_stream()
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .map(|chunk| chunk.unwrap())
                .collect::<Vec<_>>();
            let output = output.concat();
            if expect_full_line {
                assert_eq!(output.len(), expected_len);
            } else {
                assert_only_line_cap_frame(&output);
            }
        }
    }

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

    #[tokio::test]
    async fn mock_upstream_first_byte_deadline_falls_through() {
        let url = stalled_upstream(false).await;
        let response = thegn_svc::reqwest_client().get(url).send().await.unwrap();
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
        let response = thegn_svc::reqwest_client().get(url).send().await.unwrap();
        let cfg = RelayConfig {
            first_byte: Duration::from_millis(100),
            idle: Duration::from_millis(35),
            heartbeat: Duration::from_millis(5),
        };
        let Peek::Commit {
            prefix_out,
            partial_line,
            rest,
            sink,
        } = peek(response, OpenAiSink::default(), cfg).await
        else {
            panic!("mock upstream should produce a first event");
        };
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let body = spawn_relay(
            prefix_out,
            partial_line,
            rest,
            sink,
            cfg,
            Duration::from_secs(3600),
            move |stats| {
                let _ = finished_tx.send(stats);
            },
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
        let stats = tokio::time::timeout(Duration::from_millis(250), finished_rx)
            .await
            .expect("relay should finalize after idle timeout")
            .expect("on_finish should run");
        let body = String::from_utf8_lossy(&result);
        assert!(body.contains("\"code\":\"idle_timeout\""));
        assert!(!body.contains("[DONE]"));
        assert_eq!(stats.end, StreamEnd::IdleTimeout);
    }

    #[tokio::test]
    async fn upstream_drop_after_first_delta_emits_anthropic_error_frame() {
        let url = stalled_upstream(true).await;
        let response = thegn_svc::reqwest_client().get(url).send().await.unwrap();
        let cfg = RelayConfig {
            first_byte: Duration::from_secs(1),
            idle: Duration::from_secs(5),
            heartbeat: Duration::from_secs(5),
        };
        let Peek::Commit {
            prefix_out,
            partial_line,
            rest,
            sink,
        } = peek(
            response,
            crate::anthropic_stream::AnthropicSink::new("msg_t", "m", 0),
            cfg,
        )
        .await
        else {
            panic!("mock upstream should produce a first event");
        };
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let body = spawn_relay(
            prefix_out,
            partial_line,
            rest,
            sink,
            cfg,
            Duration::from_secs(3600),
            move |stats| {
                let _ = finished_tx.send(stats);
            },
        );
        let output = tokio::time::timeout(Duration::from_secs(2), async {
            body.into_data_stream()
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .map(|chunk| chunk.unwrap())
                .collect::<Vec<_>>()
        })
        .await
        .expect("stream should finish after upstream disconnect");
        let output_bytes = output
            .iter()
            .flat_map(|chunk| chunk.iter().copied())
            .collect::<Vec<_>>();
        let output = String::from_utf8_lossy(&output_bytes);
        let stats = finished_rx.await.expect("on_finish should run");
        assert!(output.contains("event: error"));
        assert!(output.contains("overloaded_error"));
        assert!(!output.contains("message_stop"));
        assert_eq!(stats.end, StreamEnd::UpstreamError);
    }

    #[tokio::test]
    async fn oversized_line_after_commit_emits_line_cap_error_frame() {
        let oversized_line = vec![b'x'; MAX_SSE_LINE_BYTES + 1];
        let rest: ByteStream = Box::pin(futures::stream::once(async move {
            Ok::<_, reqwest::Error>(Bytes::from(oversized_line))
        }));
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let body = spawn_relay(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n".to_vec(),
            Vec::new(),
            rest,
            OpenAiSink::default(),
            RelayConfig::default(),
            Duration::from_secs(1),
            move |stats| {
                let _ = finished_tx.send(stats);
            },
        );
        let output = body
            .into_data_stream()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|chunk| chunk.unwrap())
            .collect::<Vec<_>>();
        let output = output
            .iter()
            .flat_map(|chunk| chunk.iter().copied())
            .collect::<Vec<_>>();
        let output = String::from_utf8_lossy(&output);
        let stats = finished_rx.await.expect("on_finish should run");
        assert!(output.contains("\"code\":\"line_cap\""));
        assert_eq!(stats.end, StreamEnd::LineCap);
    }

    #[tokio::test]
    async fn normal_eof_reports_eof_without_error_frame() {
        let rest: ByteStream = Box::pin(futures::stream::once(async {
            Ok::<_, reqwest::Error>(Bytes::from_static(b"data: [DONE]\n"))
        }));
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let body = spawn_relay(
            Vec::new(),
            Vec::new(),
            rest,
            OpenAiSink::default(),
            RelayConfig::default(),
            Duration::from_secs(1),
            move |stats| {
                let _ = finished_tx.send(stats);
            },
        );
        let output = body
            .into_data_stream()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|chunk| chunk.unwrap())
            .collect::<Vec<_>>();
        let stats = finished_rx.await.expect("on_finish should run");
        assert_eq!(stats.end, StreamEnd::Eof);
        assert!(
            !output
                .iter()
                .any(|chunk| String::from_utf8_lossy(chunk).contains("\"error\""))
        );
    }

    #[test]
    fn stream_end_truncation_classification() {
        assert!(!StreamEnd::Eof.is_truncation());
        assert!(!StreamEnd::ClientGone.is_truncation());
        for end in [
            StreamEnd::UpstreamError,
            StreamEnd::IdleTimeout,
            StreamEnd::TotalTimeout,
            StreamEnd::LineCap,
        ] {
            assert!(end.is_truncation());
        }
        let causes = [
            StreamEnd::Eof,
            StreamEnd::UpstreamError,
            StreamEnd::IdleTimeout,
            StreamEnd::TotalTimeout,
            StreamEnd::LineCap,
            StreamEnd::ClientGone,
        ]
        .map(StreamEnd::as_str);
        for (index, cause) in causes.iter().enumerate() {
            assert!(!causes[..index].contains(cause));
        }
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

    #[derive(Default)]
    struct DefaultParsingSink {
        usage: Usage,
        finish_reason: Option<String>,
    }

    impl StreamSink for DefaultParsingSink {
        fn heartbeat_frame(&self) -> Vec<u8> {
            Vec::new()
        }
        fn error_frame(&self, _: StreamEnd) -> Vec<u8> {
            Vec::new()
        }
        fn process(&mut self, line: &[u8]) -> Vec<u8> {
            let _parsed = parse_sse_data_line(line);
            line.to_vec()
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
            Vec::new()
        }
    }

    async fn peek_parse_counts<S: StreamSink>(sink: S) -> (usize, usize) {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"data: {\"choices\":[{\"delta\":{\"content\":\" \"}}]}\n");
        payload.extend_from_slice(b": keep-alive\n");
        payload.extend_from_slice(b"data: {\"choices\":[{\"finish_reason\":\"tool_calls\"}]}\n");
        let url = chunked_upstream(vec![payload]).await;
        let response = thegn_svc::reqwest_client().get(url).send().await.unwrap();
        super::test_probe::take_parses();
        super::test_probe::take_output_checks();
        let cfg = RelayConfig {
            first_byte: Duration::from_secs(1),
            idle: Duration::from_secs(1),
            heartbeat: Duration::from_secs(1),
        };
        let outcome = peek(response, sink, cfg).await;
        assert!(matches!(outcome, Peek::Commit { .. }));
        (
            super::test_probe::take_parses(),
            super::test_probe::take_output_checks(),
        )
    }

    #[tokio::test]
    async fn peek_parses_each_line_once_for_both_builtin_sinks() {
        let openai = peek_parse_counts(OpenAiSink::default()).await;
        assert_eq!(openai, (3, 2));
        let anthropic = peek_parse_counts(crate::anthropic_stream::AnthropicSink::new(
            "msg", "model", 0,
        ))
        .await;
        assert_eq!(anthropic, (3, 2));
    }

    async fn committed_parse_counts<S: StreamSink>(sink: S) -> (usize, usize) {
        let first = Bytes::from_static(b"data: {\"choices\":[{\"delta\":{\"content\":\" \"}}]}\n");
        let second = Bytes::from_static(b"data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n");
        let rest: ByteStream = Box::pin(futures::stream::iter(vec![
            Ok::<_, reqwest::Error>(first),
            Ok(second),
        ]));
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        super::test_probe::take_parses();
        super::test_probe::take_output_checks();
        let body = spawn_relay(
            Vec::new(),
            Vec::new(),
            rest,
            sink,
            RelayConfig {
                first_byte: Duration::from_secs(1),
                idle: Duration::from_secs(1),
                heartbeat: Duration::from_secs(1),
            },
            Duration::from_secs(1),
            move |_| {
                done_tx.send(()).expect("test receiver stays alive");
            },
        );
        for chunk in body.into_data_stream().collect::<Vec<_>>().await {
            drop(chunk.expect("relay body chunk"));
        }
        done_rx.await.expect("relay finishes");
        (
            super::test_probe::take_parses(),
            super::test_probe::take_output_checks(),
        )
    }

    #[tokio::test]
    async fn committed_relay_processes_lines_once_without_output_classification() {
        let cases = [
            committed_parse_counts(OpenAiSink::default()).await,
            committed_parse_counts(crate::anthropic_stream::AnthropicSink::new(
                "msg", "model", 0,
            ))
            .await,
            committed_parse_counts(DefaultParsingSink::default()).await,
        ];
        for counts in cases {
            assert_eq!(counts, (2, 0));
        }
    }

    #[test]
    fn peeked_line_reports_output_and_reuses_its_buffer_capacity() {
        let mut sink = OpenAiSink::default();
        let mut line_buf = Vec::with_capacity(64);
        let capacity = line_buf.capacity();
        let line = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n";
        line_buf.extend_from_slice(line);
        let (out, has_output) = process_line_and_clear(&mut sink, &mut line_buf);
        assert!(has_output);
        assert_eq!(out, line.to_vec());
        assert!(line_buf.is_empty());
        assert_eq!(line_buf.capacity(), capacity);

        let blank = b"\n";
        line_buf.extend_from_slice(blank);
        let (out, has_output) = process_line_and_clear(&mut sink, &mut line_buf);
        assert!(!has_output);
        assert_eq!(out, blank.to_vec());
        assert_eq!(line_buf.capacity(), capacity);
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
