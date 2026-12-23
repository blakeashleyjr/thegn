//! The ntfy subscriber — the inbound half of the command inbox.
//!
//! ntfy exposes a topic as a **streaming** endpoint (`GET {server}/{topic}/json`
//! keeps the connection open and emits one JSON object per line). We consume
//! that stream, hand each `event: message` payload's `message` field (the raw
//! command envelope) to the daemon over an mpsc channel, and reconnect with
//! capped backoff + `since=` resume when the connection drops.
//!
//! Only transport lives here; the security decision (verify → freshness →
//! replay → admit) is the pure `thegn_core::push_inbox`. Line parsing is a pure
//! helper ([`parse_ntfy_line`]) so it unit-tests without a live server.
//!
//! *Transport note:* ntfy's `/json` newline-stream is the primary transport
//! rather than `/sse` — both are ntfy-native long-lived streams, but the
//! newline-JSON framing is trivial and robust to parse where SSE's
//! `event:`/`data:` framing is not. The reconnect/`since=` resume semantics are
//! identical.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde::Deserialize;
use tokio::sync::{Notify, mpsc};

/// Reconnect backoff bounds (design: "caps at minutes").
const BACKOFF_START: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
const MAX_LINE_BYTES: usize = 1_048_576;

/// One decoded ntfy stream line we care about: a delivered message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NtfyMessage {
    /// The message body — for the inbox, the raw command envelope JSON.
    pub message: String,
    /// The server's unix-second timestamp, used to resume with `since=`.
    pub time: i64,
}

#[derive(Deserialize)]
struct RawLine {
    #[serde(default)]
    event: String,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    time: Option<i64>,
}

/// Parse one line of ntfy's `/json` stream. Returns `Some` only for a delivered
/// `message` event carrying a body; `open`/`keepalive`/`poll_request` control
/// lines and blank lines return `None`.
pub fn parse_ntfy_line(line: &str) -> Option<NtfyMessage> {
    let raw = parse_raw(line)?;
    if raw.event != "message" {
        return None;
    }
    let message = raw.message?;
    Some(NtfyMessage {
        message,
        time: raw.time.unwrap_or(0),
    })
}

fn parse_raw(line: &str) -> Option<RawLine> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    serde_json::from_str(line).ok()
}

/// Decode one complete line at `offset` without moving the unconsumed bytes.
/// The length check happens before decoding so a huge frame cannot bypass the
/// limit by including its newline in the same network chunk. Valid UTF-8 is
/// borrowed from `buf` instead of copied into a fresh string.
#[cfg(test)]
fn complete_line(buf: &[u8], offset: usize) -> Result<Option<(usize, Cow<'_, str>)>, ()> {
    let mut scan_from = offset;
    complete_line_from(buf, offset, &mut scan_from)
}

/// Like `complete_line`, but starts the newline search at `scan_from` and
/// advances it past the result. Keeping the cursor across chunks means a
/// partial line split over many reads is scanned once, not from byte zero on
/// every chunk.
fn complete_line_from<'a>(
    buf: &'a [u8],
    offset: usize,
    scan_from: &mut usize,
) -> Result<Option<(usize, Cow<'a, str>)>, ()> {
    let from = offset.max(*scan_from);
    let Some(relative_end) = buf
        .get(from..)
        .and_then(|rest| rest.iter().position(|&byte| byte == b'\n'))
    else {
        *scan_from = buf.len();
        return Ok(None);
    };
    let end = from + relative_end + 1;
    *scan_from = end;
    if end - offset > MAX_LINE_BYTES {
        return Err(());
    }
    Ok(Some((end, String::from_utf8_lossy(&buf[offset..end]))))
}

/// Apply one stream line to the resume point and return a delivered message
/// body. A message advances `since`; the connection's `open` event seeds it
/// when no message has arrived yet, so a reconnect still resumes from the
/// first connection instead of silently skipping what was published while
/// the stream was down.
fn apply_line(line: &str, since: &mut Option<i64>) -> Option<String> {
    let raw = parse_raw(line)?;
    let time = raw.time.unwrap_or(0);
    match raw.event.as_str() {
        "open" => {
            if since.is_none() && time > 0 {
                *since = Some(time);
            }
            None
        }
        "message" => {
            let message = raw.message?;
            if time > 0 {
                *since = Some(time);
            }
            Some(message)
        }
        _ => None,
    }
}

/// A long-lived subscription to an ntfy command topic.
pub struct NtfySubscriber {
    server: String,
    topic: String,
    token: Option<String>,
    client: reqwest::Client,
}

enum ConsumeEnd {
    /// The stream ended (EOF or error) — reconnect after backoff.
    Ended,
    /// Shutdown was requested — the run loop returns.
    Shutdown,
}

impl NtfySubscriber {
    pub fn new(server: &str, topic: &str, token: Option<String>) -> Self {
        NtfySubscriber {
            server: server.trim().trim_end_matches('/').to_string(),
            topic: topic.trim().to_string(),
            token,
            client: crate::provider::provider_http_client(),
        }
    }

    /// The stream URL, resuming from `since` (unix seconds) when reconnecting so
    /// messages published during a brief disconnect are not lost (duplicates
    /// from the overlap are dropped by the replay cache downstream).
    pub fn stream_url(&self, since: Option<i64>) -> String {
        let base = format!("{}/{}/json", self.server, self.topic);
        match since {
            Some(s) => format!("{base}?since={s}"),
            None => base,
        }
    }

    /// Run until `shutdown` fires: connect, stream messages to `tx`, reconnect
    /// with capped backoff. Never returns on its own except on shutdown.
    pub async fn run(&self, tx: mpsc::Sender<String>, shutdown: Arc<Notify>) {
        let mut backoff = BACKOFF_START;
        // Start from "now" (no history replay): stale commands would be dropped
        // by the freshness window anyway, and replaying a backlog on boot is
        // surprising. Resume points advance as messages arrive.
        let mut since: Option<i64> = None;
        loop {
            let opened = tokio::select! {
                _ = shutdown.notified() => return,
                r = self.open(since) => r,
            };
            match opened {
                Ok(resp) => {
                    backoff = BACKOFF_START; // reset on a successful connect
                    match self.consume(resp, &tx, &mut since, &shutdown).await {
                        ConsumeEnd::Shutdown => return,
                        ConsumeEnd::Ended => {}
                    }
                }
                Err(e) => {
                    tracing::debug!(target: "thegn::push", error = %e, "inbox subscribe failed; will retry");
                }
            }
            tokio::select! {
                _ = shutdown.notified() => return,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
    }

    async fn open(&self, since: Option<i64>) -> reqwest::Result<reqwest::Response> {
        let mut req = self.client.get(self.stream_url(since));
        if let Some(token) = &self.token {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        req.send().await?.error_for_status()
    }

    async fn consume(
        &self,
        resp: reqwest::Response,
        tx: &mpsc::Sender<String>,
        since: &mut Option<i64>,
        shutdown: &Arc<Notify>,
    ) -> ConsumeEnd {
        let mut stream = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let mut scan_from = 0;
        loop {
            let chunk = tokio::select! {
                _ = shutdown.notified() => return ConsumeEnd::Shutdown,
                c = stream.next() => c,
            };
            let Some(chunk) = chunk else {
                return ConsumeEnd::Ended; // stream closed cleanly
            };
            let Ok(bytes) = chunk else {
                return ConsumeEnd::Ended; // read error
            };
            buf.extend_from_slice(&bytes);
            // Scan by offset, sending each frame before reading another one so
            // channel backpressure applies without allocating a batch of lines.
            let mut consumed = 0;
            loop {
                let message = match complete_line_from(&buf, consumed, &mut scan_from) {
                    Ok(Some((end, line))) => {
                        consumed = end;
                        apply_line(&line, since)
                    }
                    Ok(None) => break,
                    Err(()) => {
                        tracing::warn!(target: "thegn::push", "inbox stream line exceeded 1 MiB; resetting connection");
                        return ConsumeEnd::Ended;
                    }
                };
                if let Some(message) = message
                    && tx.send(message).await.is_err()
                {
                    // The inbox loop is gone — nothing left to feed.
                    return ConsumeEnd::Shutdown;
                }
            }
            // Keep a partial frame for the next chunk, compacting only once.
            if buf.len() - consumed > MAX_LINE_BYTES {
                tracing::warn!(target: "thegn::push", "inbox stream line exceeded 1 MiB; resetting connection");
                return ConsumeEnd::Ended;
            }
            if consumed > 0 {
                let remaining = buf.len() - consumed;
                buf.copy_within(consumed.., 0);
                buf.truncate(remaining);
                scan_from = scan_from.saturating_sub(consumed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_message_events_only() {
        let open = r#"{"id":"x","time":100,"event":"open","topic":"t"}"#;
        assert_eq!(parse_ntfy_line(open), None);
        let keepalive = r#"{"id":"y","time":101,"event":"keepalive","topic":"t"}"#;
        assert_eq!(parse_ntfy_line(keepalive), None);
        let msg = r#"{"id":"z","time":102,"event":"message","topic":"t","message":"{\"v\":1}"}"#;
        assert_eq!(
            parse_ntfy_line(msg),
            Some(NtfyMessage {
                message: "{\"v\":1}".into(),
                time: 102
            })
        );
        assert_eq!(parse_ntfy_line(""), None);
        assert_eq!(parse_ntfy_line("not json"), None);
    }

    #[test]
    fn utf8_split_across_chunks_is_not_corrupted() {
        let line = "{\"event\":\"message\",\"time\":5,\"message\":\"caf\u{e9} \u{754c}\"}\n";
        let bytes = line.as_bytes();
        // Split inside the two-byte `é`.
        let split = line.find('\u{e9}').unwrap() + 1;
        let mut buf = Vec::new();
        buf.extend_from_slice(&bytes[..split]);
        assert_eq!(
            complete_line(&buf, 0).unwrap(),
            None,
            "no complete line yet"
        );
        buf.extend_from_slice(&bytes[split..]);
        let (end, decoded) = complete_line(&buf, 0).unwrap().unwrap();
        assert_eq!(end, buf.len());
        assert_eq!(
            parse_ntfy_line(&decoded).unwrap().message,
            "caf\u{e9} \u{754c}"
        );
    }

    #[test]
    fn valid_utf8_line_is_borrowed_from_the_buffer() {
        let buf = b"{\"event\":\"open\"}\n";
        let (end, line) = complete_line(buf, 0).unwrap().unwrap();
        assert_eq!(end, buf.len());
        assert!(matches!(line, Cow::Borrowed(_)));
    }

    #[test]
    fn partial_line_scan_cursor_skips_already_scanned_prefix() {
        let mut buf = b"partial".to_vec();
        let mut scan_from = 0;
        assert!(
            complete_line_from(&buf, 0, &mut scan_from)
                .unwrap()
                .is_none(),
            "no newline yet"
        );
        assert_eq!(scan_from, buf.len());
        buf.extend_from_slice(b" line\n");
        let (end, line) = complete_line_from(&buf, 0, &mut scan_from)
            .unwrap()
            .expect("extended partial line completes");
        assert_eq!(end, buf.len());
        assert_eq!(line, "partial line\n");
        assert_eq!(scan_from, buf.len());

        // Starting at the cursor skips the earlier newline before `scan_from`;
        // rescanning from offset zero would return "old\n" instead.
        let tail = b"old\ntail\n";
        let mut scan_from = 4;
        let (end, line) = complete_line_from(tail, 0, &mut scan_from)
            .unwrap()
            .expect("newline after the cursor");
        assert_eq!(end, tail.len());
        assert_eq!(line, "old\ntail\n");
    }

    #[test]
    fn frames_multiple_lines_and_keeps_partial_tail_without_front_draining() {
        let mut buf = b"{\"event\":\"open\"}\n{\"event\":\"message\"}\npartial".to_vec();
        let (first_end, first) = complete_line(&buf, 0).unwrap().unwrap();
        let (second_end, second) = complete_line(&buf, first_end).unwrap().unwrap();
        assert_eq!(first, "{\"event\":\"open\"}\n");
        assert_eq!(second, "{\"event\":\"message\"}\n");
        assert_eq!(&buf[second_end..], b"partial");
        buf.extend_from_slice(b"\n");
        let (tail_end, tail) = complete_line(&buf, second_end).unwrap().unwrap();
        assert_eq!(tail_end, buf.len());
        assert_eq!(tail, "partial\n");
    }

    #[test]
    fn rejects_oversized_line_when_next_chunk_completes_it() {
        let mut buf = vec![b'x'; MAX_LINE_BYTES];
        assert_eq!(complete_line(&buf, 0).unwrap(), None);
        buf.push(b'\n');
        assert!(complete_line(&buf, 0).is_err());
    }

    #[test]
    fn open_event_seeds_resume_point_before_any_message() {
        let mut since = None;
        let open = r#"{"id":"x","time":100,"event":"open","topic":"t"}"#;
        assert_eq!(apply_line(open, &mut since), None);
        assert_eq!(since, Some(100), "a reconnect must resume from the open");
        let msg = r#"{"id":"z","time":102,"event":"message","topic":"t","message":"m"}"#;
        assert_eq!(apply_line(msg, &mut since).as_deref(), Some("m"));
        assert_eq!(since, Some(102));
        // A later connection's open never moves the resume point forward past
        // messages published while the stream was down.
        let reopen = r#"{"id":"y","time":200,"event":"open","topic":"t"}"#;
        assert_eq!(apply_line(reopen, &mut since), None);
        assert_eq!(since, Some(102));
    }

    #[test]
    fn stream_url_appends_since() {
        let s = NtfySubscriber::new("https://ntfy.sh/", "cmd", None);
        assert_eq!(s.stream_url(None), "https://ntfy.sh/cmd/json");
        assert_eq!(
            s.stream_url(Some(123)),
            "https://ntfy.sh/cmd/json?since=123"
        );
    }

    #[tokio::test]
    async fn consume_rebases_scan_cursor_after_compacting_a_partial_line() {
        use axum::body::Body;
        use axum::http::Response;
        use axum::routing::get;
        use futures_util::StreamExt;
        use std::convert::Infallible;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new().route(
                    "/t/json",
                    get(|| async {
                        let first = futures_util::stream::once(async {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            Ok::<_, Infallible>(axum::body::Bytes::from(
                                [
                                    &b"{\"event\":\"message\",\"time\":1,\"message\":\"a\"}\n"[..],
                                    &b"{\"event\":\"message\",\"time\":2,\"message\":\"b"[..],
                                ]
                                .concat(),
                            ))
                        });
                        let second = futures_util::stream::once(async {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            Ok::<_, Infallible>(axum::body::Bytes::from_static(b"\"}\n"))
                        });
                        Response::builder()
                            .status(axum::http::StatusCode::OK)
                            .body(Body::from_stream(first.chain(second)))
                            .unwrap()
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let subscriber = NtfySubscriber::new(&format!("http://{address}"), "t", None);
        let (tx, mut rx) = mpsc::channel(4);
        let shutdown = Arc::new(Notify::new());
        let task = tokio::spawn({
            let shutdown = Arc::clone(&shutdown);
            async move { subscriber.run(tx, shutdown).await }
        });

        let first = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("subscriber should deliver the complete first line")
            .expect("channel stays open until shutdown");
        let second = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("subscriber should deliver the line completed after compaction")
            .expect("channel stays open until shutdown");
        assert_eq!(first, "a");
        assert_eq!(second, "b");
        shutdown.notify_one();
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("subscriber shuts down")
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn run_resumes_after_open_and_delivers_utf8_split_cached_message() {
        use axum::body::Body;
        use axum::extract::Request;
        use axum::http::Response;
        use axum::routing::get;
        use futures_util::stream;
        use std::convert::Infallible;
        use std::sync::Mutex;

        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen_requests = Arc::clone(&requests);
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen_connections = Arc::clone(&connections);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new().route(
                    "/t/json",
                    get(move |request: Request| {
                        let attempt =
                            seen_connections.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        seen_requests
                            .lock()
                            .unwrap()
                            .push(request.uri().query().unwrap_or_default().to_owned());
                        async move {
                            let chunks = if attempt == 0 {
                                vec![Ok::<_, Infallible>(axum::body::Bytes::from_static(
                                    b"{\"event\":\"open\",\"time\":100}\n",
                                ))]
                            } else {
                                let line = r#"{"event":"message","time":101,"message":"café"}"#;
                                let split = line.find('é').unwrap() + 1;
                                vec![
                                    Ok(axum::body::Bytes::copy_from_slice(
                                        &line.as_bytes()[..split],
                                    )),
                                    Ok(axum::body::Bytes::from(
                                        [&line.as_bytes()[split..], b"\n"].concat(),
                                    )),
                                ]
                            };
                            Response::builder()
                                .status(axum::http::StatusCode::OK)
                                .body(Body::from_stream(stream::iter(chunks)))
                                .unwrap()
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let subscriber = NtfySubscriber::new(&format!("http://{address}"), "t", None);
        let (tx, mut rx) = mpsc::channel(2);
        let shutdown = Arc::new(Notify::new());
        let task = tokio::spawn({
            let shutdown = Arc::clone(&shutdown);
            async move { subscriber.run(tx, shutdown).await }
        });

        let delivered = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("subscriber should deliver cached message")
            .expect("channel stays open until shutdown");
        assert_eq!(delivered, "café");
        assert_eq!(
            requests.lock().unwrap().as_slice(),
            &[String::new(), "since=100".to_owned()]
        );
        shutdown.notify_one();
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("subscriber shuts down")
            .unwrap();
        server.abort();
    }
}
