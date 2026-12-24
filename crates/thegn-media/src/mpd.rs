//! Native MPD backend — speaks the MPD line protocol directly over TCP
//! (`127.0.0.1:6600`) or a unix socket, so the whole MPD family (mpd, mpc, rmpc,
//! ncmpcpp, cantata) is picked up with **no `mpd-mpris` bridge**. This is what
//! makes MPD-driven playback show up out of the box under `auto`.
//!
//! Reads use a fresh connection per call (like the mpv backend — MPD connections
//! are cheap and the protocol is stateless per command). The push [`MpdWatch`]
//! holds its own long-lived connection blocked on MPD's `idle` command, which
//! returns the moment a subsystem changes — a real event stream that keeps the
//! ~0%-idle contract, parallel to MPRIS D-Bus signals.

use std::borrow::Cow;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::model::{LoopMode, MAX_QUEUE_ITEMS, MediaState, Playlist, QueueItem, QueuePage};
use crate::mpd_parse::{self, Pairs};
use crate::{MediaBackend, MediaCaps, MediaError, MediaWatch};

/// Maximum bytes in the `OK MPD <version>` greeting line.
const MAX_GREETING_BYTES: usize = 256;
/// Maximum bytes in any single reply line (tags can be long, but not unbounded).
const MAX_LINE_BYTES: usize = 16 * 1024;
/// Maximum total bytes accepted for one command's reply.
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
/// Maximum `key: value` rows accepted for one command's reply.
const MAX_RESPONSE_PAIRS: usize = 4096;
/// Songs requested per `playlistinfo` window. A tagged song is 10 to 50 rows, so
/// a whole [`MAX_QUEUE_ITEMS`] queue would not fit [`MAX_RESPONSE_PAIRS`].
const QUEUE_WINDOW: usize = 50;
/// Deadline for the greeting after the transport connects.
const GREETING_TIMEOUT: Duration = Duration::from_secs(5);
/// Deadline for writing one command frame.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Total budget (write + every reply line) for a finite command. `idle` is the
/// one long poll and is exempt from this, but not from the size caps.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
/// Each set_loop stage gets a quarter of the host budget, so the mutation and
/// its reconciliation finish within half of it, leaving room for host reads.
const LOOP_STAGE_BUDGET: Duration = match crate::MEDIA_OP_BUDGET.checked_div(4) {
    Some(duration) => duration,
    None => Duration::ZERO,
};
/// Maximum characters of peer-supplied text echoed into an error.
const MAX_DIAG_CHARS: usize = 120;

fn remaining(deadline: tokio::time::Instant) -> Duration {
    deadline.saturating_duration_since(tokio::time::Instant::now())
}

/// Peer text made safe for an error or log: terminal controls and invisible format
/// characters removed, length capped.
fn sanitize_diag(s: &str) -> String {
    let normalized = crate::model::display_text(s);
    let mut out: String = normalized.chars().take(MAX_DIAG_CHARS).collect();
    if normalized.chars().count() > MAX_DIAG_CHARS {
        out.push_str("...");
    }
    out
}

/// Read one `\n`-terminated line of at most `max` bytes (terminator excluded)
/// without ever buffering more than `max` bytes. `Ok(None)` is a clean EOF.
pub(crate) async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    io: &mut R,
    max: usize,
) -> Result<Option<String>, String> {
    let mut line: Vec<u8> = Vec::new();
    loop {
        let buf = io.fill_buf().await.map_err(|e| e.to_string())?;
        if buf.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err("unterminated line before EOF".into())
            };
        }
        let nl = buf.iter().position(|b| *b == b'\n');
        let take = nl.unwrap_or(buf.len());
        if line.len() + take > max {
            return Err(format!("line exceeds {max} bytes"));
        }
        line.extend_from_slice(&buf[..take]);
        let consumed = nl.map_or(take, |i| i + 1);
        io.consume(consumed);
        if nl.is_some() {
            return String::from_utf8(line)
                .map(Some)
                .map_err(|_| "line is not valid UTF-8".to_string());
        }
    }
}

/// Any bidirectional MPD transport (TCP or unix socket), boxed so one code path
/// drives both.
trait Duplex: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Duplex for T {}

/// Where the MPD daemon lives, plus an optional password.
pub struct MpdEndpoint {
    kind: EndpointKind,
    password: Option<crate::MpdPassword>,
}

impl std::fmt::Debug for MpdEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MpdEndpoint")
            .field("kind", &self.kind)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

#[derive(Debug, Clone)]
enum EndpointKind {
    Tcp {
        host: String,
        port: u16,
    },
    /// A unix-socket path (unix only; ignored elsewhere).
    Unix(String),
}

/// Why an MPD endpoint string was rejected. Never carries the password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpdEndpointError {
    /// The endpoint text is empty.
    Empty,
    /// No host before the port (e.g. `:6600`).
    EmptyHost,
    /// The port is missing, non-numeric, zero, or out of range.
    InvalidPort(String),
    /// Unterminated or malformed `[...]` IPv6 literal.
    InvalidIpv6(String),
    /// A bare host containing more than one `:` (IPv6 needs brackets).
    AmbiguousHost(String),
    /// Whitespace or control characters in the host.
    InvalidHost(String),
    /// Control characters in the unix-socket path.
    InvalidPath(String),
}

impl std::fmt::Display for MpdEndpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "mpd endpoint is empty"),
            Self::EmptyHost => write!(f, "mpd endpoint has an empty host"),
            Self::InvalidPort(p) => {
                write!(f, "mpd endpoint has an invalid port {:?}", sanitize_diag(p))
            }
            Self::InvalidIpv6(h) => write!(
                f,
                "mpd endpoint has an invalid IPv6 literal {:?}",
                sanitize_diag(h)
            ),
            Self::AmbiguousHost(h) => write!(
                f,
                "mpd endpoint {:?} is ambiguous; put IPv6 addresses in brackets, e.g. [::1]:6600",
                sanitize_diag(h)
            ),
            Self::InvalidHost(h) => {
                write!(f, "mpd endpoint has an invalid host {:?}", sanitize_diag(h))
            }
            Self::InvalidPath(p) => write!(
                f,
                "mpd endpoint has an invalid socket path {:?}",
                sanitize_diag(p)
            ),
        }
    }
}

impl std::error::Error for MpdEndpointError {}

impl MpdEndpoint {
    /// Resolve a sanitized host-side socket into an endpoint. A leading `/`
    /// (unix) is a socket path; otherwise `host`, `host:port`, `[v6]` or
    /// `[v6]:port` (default port 6600). Invalid text is an error, never a
    /// silent fallback to another host or port.
    pub fn resolve(
        socket: &str,
        password: Option<crate::MpdPassword>,
    ) -> Result<MpdEndpoint, MpdEndpointError> {
        let trimmed = socket.trim();
        if trimmed.is_empty() {
            return Err(MpdEndpointError::Empty);
        }
        let kind = if trimmed.starts_with('/') {
            if trimmed.chars().any(char::is_control) {
                return Err(MpdEndpointError::InvalidPath(trimmed.to_string()));
            }
            EndpointKind::Unix(trimmed.to_string())
        } else {
            parse_host_port(trimmed)?
        };
        Ok(MpdEndpoint { kind, password })
    }
}

/// Parse a port: non-empty ASCII digits only. `u16::from_str` alone would
/// also accept a leading `+`, and a caller-side trim would accept padding.
fn parse_port(p: &str) -> Result<u16, MpdEndpointError> {
    if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
        return Err(MpdEndpointError::InvalidPort(p.to_string()));
    }
    match p.parse::<u16>() {
        Ok(n) if n != 0 => Ok(n),
        _ => Err(MpdEndpointError::InvalidPort(p.to_string())),
    }
}

/// Split `host[:port]` / `[v6][:port]` (default port 6600).
fn parse_host_port(s: &str) -> Result<EndpointKind, MpdEndpointError> {
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (inner, after) = rest
            .split_once(']')
            .ok_or_else(|| MpdEndpointError::InvalidIpv6(s.to_string()))?;
        if inner.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(MpdEndpointError::InvalidIpv6(inner.to_string()));
        }
        let port = match after {
            "" => 6600,
            _ => parse_port(
                after
                    .strip_prefix(':')
                    .ok_or_else(|| MpdEndpointError::InvalidIpv6(s.to_string()))?,
            )?,
        };
        (inner, port)
    } else {
        match s.matches(':').count() {
            0 => (s, 6600),
            1 => {
                let (h, p) = s.split_once(':').unwrap_or((s, ""));
                (h, parse_port(p)?)
            }
            _ => return Err(MpdEndpointError::AmbiguousHost(s.to_string())),
        }
    };
    if host.is_empty() {
        return Err(MpdEndpointError::EmptyHost);
    }
    if host.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(MpdEndpointError::InvalidHost(host.to_string()));
    }
    Ok(EndpointKind::Tcp {
        host: host.to_string(),
        port,
    })
}

/// A live MPD connection with its greeting consumed and password (if any) sent.
struct MpdConn {
    io: BufReader<Box<dyn Duplex>>,
    // Bytes consumed from the transport but not yet terminated by `\n`.
    // Kept on the connection so dropping an `idle` future is safe.
    line_buffer: Vec<u8>,
    // The buffered line was handed out (borrowed) by the previous read and is
    // discarded at the start of the next one, so no reply line is copied out.
    line_complete: bool,
    line_wire_bytes: usize,
    line_too_long: bool,
    idle_pending: bool,
    idle_response_bytes: usize,
}

impl MpdConn {
    async fn dial(ep: &MpdEndpoint) -> Result<MpdConn, MediaError> {
        // Bound the connect so an unreachable remote endpoint can't hang the
        // watcher task (localhost refusal is already instant).
        let connect = async {
            let s: Box<dyn Duplex> = match &ep.kind {
                EndpointKind::Tcp { host, port } => {
                    let s = tokio::net::TcpStream::connect((host.as_str(), *port))
                        .await
                        .map_err(|e| {
                            MediaError::Unavailable(format!(
                                "mpd tcp {}:{port}: {e}",
                                sanitize_diag(host)
                            ))
                        })?;
                    Box::new(s)
                }
                EndpointKind::Unix(path) => dial_unix(path).await?,
            };
            Ok::<_, MediaError>(s)
        };
        let stream = tokio::time::timeout(Duration::from_secs(3), connect)
            .await
            .map_err(|_| MediaError::Unavailable("mpd connect timed out".into()))??;
        let mut conn = MpdConn {
            io: BufReader::new(stream),
            line_buffer: Vec::new(),
            line_complete: false,
            line_wire_bytes: 0,
            line_too_long: false,
            idle_pending: false,
            idle_response_bytes: 0,
        };
        // Greeting: `OK MPD <version>`, bounded in size and time.
        let line = tokio::time::timeout(
            GREETING_TIMEOUT,
            read_bounded_line(&mut conn.io, MAX_GREETING_BYTES),
        )
        .await
        .map_err(|_| MediaError::Unavailable("mpd greeting timed out".into()))?
        .map_err(|e| MediaError::Unavailable(format!("mpd greeting: {e}")))?
        .unwrap_or_default();
        if !line.starts_with("OK MPD") {
            return Err(MediaError::Backend(format!(
                "unexpected MPD greeting: {:?}",
                sanitize_diag(&line)
            )));
        }
        if let Some(pw) = &ep.password {
            let mut auth_command = zeroize::Zeroizing::new(String::from("password "));
            quote_into(&mut auth_command, pw.expose())?;
            // Never surface any failure text from the password exchange: an
            // ACK, a malformed reply or a read error may all echo the
            // credential, so every failure here is the one generic error.
            conn.command(&auth_command)
                .await
                .map_err(|_| MediaError::Backend("mpd authentication failed".into()))?;
        }
        Ok(conn)
    }

    /// Run one finite command under [`COMMAND_TIMEOUT`] and collect its
    /// `key: value` reply up to the terminating `OK` (an `ACK …` line becomes a
    /// [`MediaError::Backend`]).
    async fn command(&mut self, cmd: &str) -> Result<Pairs, MediaError> {
        self.command_budget(cmd, Some(COMMAND_TIMEOUT)).await
    }

    /// Like [`command`](Self::command) with an explicit total budget; `None` is
    /// the `idle` long poll (no deadline, but still size-capped; dropping the
    /// future/connection cancels it).
    async fn command_budget(
        &mut self,
        cmd: &str,
        budget: Option<Duration>,
    ) -> Result<Pairs, MediaError> {
        // One command is exactly one frame: no embedded line breaks or NUL.
        if cmd.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
            return Err(MediaError::Backend(
                "mpd command contains a forbidden control character".into(),
            ));
        }
        match budget {
            Some(d) => tokio::time::timeout(d, self.command_inner(cmd))
                .await
                .map_err(|_| MediaError::Backend("mpd command timed out".into()))?,
            None => self.command_inner(cmd).await,
        }
    }

    async fn command_inner(&mut self, cmd: &str) -> Result<Pairs, MediaError> {
        let line = zeroize::Zeroizing::new(format!("{cmd}\n"));
        tokio::time::timeout(WRITE_TIMEOUT, self.io.get_mut().write_all(line.as_bytes()))
            .await
            .map_err(|_| MediaError::Backend("mpd write timed out".into()))?
            .map_err(|e| MediaError::Backend(format!("mpd write: {e}")))?;
        let mut pairs = Pairs::default();
        let mut total = 0usize;
        loop {
            let Some((buf, line_bytes)) = self
                .next_response_line(MAX_RESPONSE_BYTES - total)
                .await
                .map_err(|e| MediaError::Backend(format!("mpd read: {e}")))?
            else {
                return Err(MediaError::Backend("mpd closed the connection".into()));
            };
            total += line_bytes;
            if total > MAX_RESPONSE_BYTES {
                return Err(MediaError::Backend(format!(
                    "mpd response exceeds {MAX_RESPONSE_BYTES} bytes"
                )));
            }
            let Some(buf) = buf else {
                // A tag may contain a very large embedded cue sheet. Drop that
                // record, but keep framing the response at the next newline.
                continue;
            };
            let t = buf.trim_end_matches('\r');
            if t == "OK" {
                return Ok(pairs);
            }
            if let Some(err) = t.strip_prefix("ACK") {
                return Err(MediaError::Backend(format!(
                    "mpd ACK{}",
                    sanitize_diag(err)
                )));
            }
            if let Some((key, value)) = mpd_parse::parse_line(t) {
                if pairs.len() >= MAX_RESPONSE_PAIRS {
                    return Err(MediaError::Backend(format!(
                        "mpd response exceeds {MAX_RESPONSE_PAIRS} rows"
                    )));
                }
                pairs.push(key, value);
            }
        }
    }

    /// Read one response line, retaining partial bytes across cancellation.
    /// An overlong line is drained through its newline and returned as `None`;
    /// its actual wire size is still charged against the response byte cap.
    /// The line is borrowed from the connection's buffer (owned only when a
    /// display tag needed lossy decoding) and stays valid until the next read.
    async fn next_response_line(
        &mut self,
        remaining_response_bytes: usize,
    ) -> Result<Option<(Option<Cow<'_, str>>, usize)>, String> {
        if self.line_complete {
            self.line_buffer.clear();
            self.line_complete = false;
        }
        loop {
            let buf = self.io.fill_buf().await.map_err(|e| e.to_string())?;
            if buf.is_empty() {
                return if self.line_wire_bytes == 0 {
                    Ok(None)
                } else {
                    Err("unterminated line before EOF".into())
                };
            }
            let nl = buf.iter().position(|b| *b == b'\n');
            let take = nl.unwrap_or(buf.len());
            self.line_wire_bytes = self.line_wire_bytes.saturating_add(take);
            if self.line_wire_bytes + 1 > remaining_response_bytes {
                return Err(format!("mpd response exceeds {MAX_RESPONSE_BYTES} bytes"));
            }
            if !self.line_too_long {
                if self.line_buffer.len().saturating_add(take) > MAX_LINE_BYTES {
                    self.line_too_long = true;
                    self.line_buffer.clear();
                } else {
                    self.line_buffer.extend_from_slice(&buf[..take]);
                }
            }
            let consumed = nl.map_or(take, |i| i + 1);
            self.io.consume(consumed);
            if nl.is_some() {
                let too_long = self.line_too_long;
                let line_bytes = self.line_wire_bytes + 1;
                self.line_wire_bytes = 0;
                self.line_too_long = false;
                self.line_complete = true;
                let parsed = if too_long {
                    None
                } else {
                    Some(decode_response_line(&self.line_buffer)?)
                };
                return Ok(Some((parsed, line_bytes)));
            }
        }
    }

    /// Start or resume MPD's long-poll command. `idle_pending` is set only
    /// after its complete frame is written; response bytes remain on `self`
    /// when the caller drops this future.
    async fn idle_changed(&mut self) -> Result<(), MediaError> {
        if !self.idle_pending {
            let line = b"idle player mixer options\n";
            tokio::time::timeout(WRITE_TIMEOUT, self.io.get_mut().write_all(line))
                .await
                .map_err(|_| MediaError::Backend("mpd write timed out".into()))?
                .map_err(|e| MediaError::Backend(format!("mpd write: {e}")))?;
            self.idle_pending = true;
        }
        loop {
            let Some((line, bytes)) = self
                .next_response_line(MAX_RESPONSE_BYTES - self.idle_response_bytes)
                .await
                .map_err(|e| MediaError::Backend(format!("mpd read: {e}")))?
            else {
                return Err(MediaError::Backend("mpd closed the connection".into()));
            };
            // Settle the outcome before touching `self` again: `line` borrows
            // the connection's line buffer.
            let outcome = match line.as_deref().map(|l| l.trim_end_matches('\r')) {
                Some("OK") => Some(Ok(())),
                Some(t) => t.strip_prefix("ACK").map(|err| {
                    Err(MediaError::Backend(format!(
                        "mpd ACK{}",
                        sanitize_diag(err)
                    )))
                }),
                None => None,
            };
            self.idle_response_bytes += bytes;
            if let Some(outcome) = outcome {
                self.idle_pending = false;
                self.idle_response_bytes = 0;
                return outcome;
            }
        }
    }
}

/// Decode MPD display tags lossily while keeping protocol and identity fields strict.
/// Valid UTF-8 (the normal case) is borrowed; only a lossily decoded display
/// tag is owned.
fn decode_response_line(bytes: &[u8]) -> Result<Cow<'_, str>, String> {
    match std::str::from_utf8(bytes) {
        Ok(line) => Ok(Cow::Borrowed(line)),
        Err(_) => {
            let key_end = bytes.iter().position(|byte| *byte == b':');
            let is_display_tag = key_end.is_some_and(|end| {
                let key = &bytes[..end];
                key == b"Title" || key == b"Artist" || key == b"Album" || key == b"AlbumArtist"
            });
            if is_display_tag {
                Ok(Cow::Owned(String::from_utf8_lossy(bytes).into_owned()))
            } else {
                Err("line is not valid UTF-8".to_string())
            }
        }
    }
}

#[cfg(unix)]
async fn dial_unix(path: &str) -> Result<Box<dyn Duplex>, MediaError> {
    let s = tokio::net::UnixStream::connect(path)
        .await
        .map_err(|e| MediaError::Unavailable(format!("mpd unix {}: {e}", sanitize_diag(path))))?;
    Ok(Box::new(s))
}
#[cfg(not(unix))]
async fn dial_unix(_path: &str) -> Result<Box<dyn Duplex>, MediaError> {
    Err(MediaError::Unavailable(
        "mpd unix socket requires a unix target".into(),
    ))
}

/// Quote a value for a single MPD command argument (only `"`/`\` need escaping).
#[cfg(test)]
fn quote(s: &str) -> String {
    if s.chars().any(|c| c == ' ' || c == '"' || c == '\\') {
        let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        s.to_string()
    }
}

/// Append one quoted-if-needed command argument. Rejects every control
/// character (CR, LF, NUL, ...) before anything is written, so an argument can
/// never end the frame. The error never includes the value.
fn quote_into(out: &mut String, s: &str) -> Result<(), MediaError> {
    if s.chars().any(char::is_control) {
        return Err(MediaError::Backend(
            "mpd argument contains a forbidden control character".into(),
        ));
    }
    // An empty argument must still be present on the wire, as `""`. MPD refuses
    // an apostrophe in an unquoted argument.
    if s.is_empty()
        || s.bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'\\'))
    {
        out.push('"');
        for ch in s.chars() {
            if ch == '"' || ch == '\\' {
                out.push('\\');
            }
            out.push(ch);
        }
        out.push('"');
    } else {
        out.push_str(s);
    }
    Ok(())
}

/// The native MPD backend. Owns one credential-bearing endpoint and dials per read.
pub struct Mpd {
    ep: MpdEndpoint,
    caps: MediaCaps,
    commands: Vec<String>,
}

impl Mpd {
    /// Connect once to verify the daemon and discover its authenticated command
    /// set, then keep the endpoint for per-call dials.
    pub async fn connect(ep: MpdEndpoint) -> Result<Mpd, MediaError> {
        let mut conn = MpdConn::dial(&ep).await?;
        let commands = conn.command("commands").await?;
        let caps = caps_from_commands(&commands);
        let commands = commands
            .iter()
            .filter(|(key, _)| *key == "command")
            .map(|(_, value)| value.to_string())
            .collect();
        Ok(Mpd { ep, caps, commands })
    }

    async fn conn(&self) -> Result<MpdConn, MediaError> {
        MpdConn::dial(&self.ep).await
    }

    async fn reconcile_loop(
        &self,
        target: (u8, &str),
        previous: (u8, &str),
        stage: &str,
        cause: MediaError,
        deadline: tokio::time::Instant,
    ) -> Result<(), MediaError> {
        let connection = match tokio::time::timeout(remaining(deadline), self.conn()).await {
            Ok(connection) => connection,
            Err(_) => Err(MediaError::Unavailable("mpd connect timed out".into())),
        };
        let mut conn = match connection {
            Ok(conn) => conn,
            Err(error) => {
                return self
                    .restore_loop_after_unreadable(
                        previous,
                        stage,
                        error.to_string(),
                        cause,
                        deadline,
                    )
                    .await;
            }
        };
        let observed = match conn
            .command_budget("status", Some(remaining(deadline)))
            .await
        {
            Ok(status) => parse_loop_status(&status).map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };

        match observed {
            Ok((repeat, single))
                if stage != "single" && repeat == target.0 && single == target.1 =>
            {
                Ok(())
            }
            Ok((repeat, single)) if repeat == previous.0 && single == previous.1 => {
                Err(MediaError::Backend(format!(
                    "mpd {stage} update failed; loop mode unchanged: {cause}"
                )))
            }
            Ok((repeat, single)) => {
                if repeat != previous.0 {
                    conn.command_budget(
                        &format!("repeat {}", previous.0),
                        Some(remaining(deadline)),
                    )
                    .await
                    .map_err(|error| {
                        MediaError::Backend(format!(
                            "mpd {stage} update failed; loop mode rollback failed: {cause}; {error}"
                        ))
                    })?;
                }
                if single != previous.1 {
                    conn.command_budget(
                        &format!("single {}", previous.1),
                        Some(remaining(deadline)),
                    )
                    .await
                    .map_err(|error| {
                        MediaError::Backend(format!(
                            "mpd {stage} update failed; loop mode rollback failed: {cause}; {error}"
                        ))
                    })?;
                }
                Err(MediaError::Backend(format!(
                    "mpd {stage} update failed; loop mode was rolled back: {cause}"
                )))
            }
            Err(error) => {
                self.restore_loop_after_unreadable(previous, stage, error, cause, deadline)
                    .await
            }
        }
    }

    async fn restore_loop_after_unreadable(
        &self,
        previous: (u8, &str),
        stage: &str,
        status_error: String,
        cause: MediaError,
        deadline: tokio::time::Instant,
    ) -> Result<(), MediaError> {
        let connection = match tokio::time::timeout(remaining(deadline), self.conn()).await {
            Ok(connection) => connection,
            Err(_) => Err(MediaError::Unavailable("mpd connect timed out".into())),
        };
        let restore = match connection {
            Ok(mut conn) => match conn
                .command_budget(&format!("repeat {}", previous.0), Some(remaining(deadline)))
                .await
            {
                Ok(_) => conn
                    .command_budget(&format!("single {}", previous.1), Some(remaining(deadline)))
                    .await
                    .map(|_| ()),
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        };
        match restore {
            Ok(()) => Err(MediaError::Backend(format!(
                "mpd {stage} update failed; status could not be re-read ({status_error}); restored previous loop mode: {cause}"
            ))),
            Err(error) => Err(MediaError::Backend(format!(
                "mpd {stage} update failed; status could not be re-read ({status_error}); restore failed: {cause}; {error}"
            ))),
        }
    }

    fn caps_from_command(&self, name: &str) -> bool {
        self.commands.iter().any(|command| command == name)
    }

    fn require_commands(&self, names: &[&str]) -> Result<(), MediaError> {
        for name in names {
            if !self.caps_from_command(name) {
                return Err(MediaError::Unsupported(format!(
                    "mpd command `{name}` is not permitted for this connection"
                )));
            }
        }
        Ok(())
    }

    /// Open a push watcher on its own connection.
    pub async fn watch(&self) -> Result<MpdWatch, MediaError> {
        let conn = self.conn().await?;
        Ok(MpdWatch { conn: Some(conn) })
    }
}

fn parse_loop_status(status: &Pairs) -> Result<(u8, String), MediaError> {
    let repeat = match mpd_parse::field(status, "repeat") {
        Some("0") => 0,
        Some("1") => 1,
        other => {
            return Err(MediaError::Backend(format!(
                "mpd status has an unknown repeat flag {:?}",
                other.map(sanitize_diag)
            )));
        }
    };
    let single = match mpd_parse::field(status, "single") {
        Some("0") => "0",
        Some("1") => "1",
        Some("oneshot") => "oneshot",
        other => {
            return Err(MediaError::Backend(format!(
                "mpd status has an unknown single flag {:?}",
                other.map(sanitize_diag)
            )));
        }
    };
    Ok((repeat, single.to_string()))
}

/// Everything reading and playing the queue needs.
const QUEUE_COMMANDS: &[&str] = &["status", "playlistinfo", "playid"];
/// Everything listing and starting a stored playlist needs.
const PLAYLIST_COMMANDS: &[&str] = &["listplaylists", "status", "load", "play"];

/// The queue length from a `status` reply.
fn parse_queue_length(status: &Pairs) -> Result<usize, MediaError> {
    mpd_parse::field(status, "playlistlength")
        .and_then(|length| length.trim().parse().ok())
        .ok_or_else(|| MediaError::Backend("mpd status has no readable queue length".into()))
}

fn caps_from_commands(commands: &Pairs) -> MediaCaps {
    let has = |name: &str| {
        commands
            .iter()
            .any(|(key, value)| key == "command" && value == name)
    };
    let repeat_single = has("status") && has("repeat") && has("single");
    MediaCaps {
        shuffle: has("random"),
        loop_mode: repeat_single,
        volume: has("status") && has("setvol"),
        playlists: PLAYLIST_COMMANDS.iter().all(|name| has(name)),
        signals: has("idle"),
        seek: has("seekcur"),
        // MPD serves covers only as binary data over this protocol, never as a
        // URL `MediaState::art_url` could carry.
        art: false,
        queue: QUEUE_COMMANDS.iter().all(|name| has(name)),
        abs_volume: has("setvol"),
        chapters: false,
        fullscreen: false,
    }
}

/// Observed volume from a `status` reply: `Ok(None)` when MPD reports none
/// (no mixer: field absent or the `-1` sentinel); `Err` when malformed.
fn parse_volume(status: &Pairs) -> Result<Option<u8>, MediaError> {
    let Some(v) = mpd_parse::field(status, "volume") else {
        return Ok(None);
    };
    match v.trim().parse::<i64>() {
        Ok(n) if n < 0 => Ok(None),
        Ok(n) => Ok(Some(n.clamp(0, 100) as u8)),
        Err(_) => Err(MediaError::Backend(
            "mpd status has a malformed volume".into(),
        )),
    }
}

/// Compute a relative volume target from an observed base. Pure.
fn relative_volume(cur: u8, delta: f64) -> u8 {
    // A NaN delta would clamp to NaN and saturate to 0 (mute); keep the volume.
    if delta.is_nan() {
        return cur;
    }
    (f64::from(cur) + delta * 100.0).clamp(0.0, 100.0).round() as u8
}

impl MediaBackend for Mpd {
    fn snapshot(&self) -> BoxFuture<'_, Result<Option<MediaState>, MediaError>> {
        Box::pin(async move {
            let mut c = self.conn().await?;
            let status = c.command("status").await?;
            match mpd_parse::field(&status, "state") {
                Some("play" | "pause" | "stop") => {}
                other => {
                    return Err(MediaError::Backend(format!(
                        "mpd status has an unknown state {:?}",
                        other.map(sanitize_diag)
                    )));
                }
            }
            // Nothing loaded (`state: stop` with no song) still yields a valid
            // stopped state; the badge hides it. A failed `currentsong` is an
            // error, not an empty song.
            let song = c.command("currentsong").await?;
            let mut state = mpd_parse::to_state(&status, &song);
            state.can_go_next &= self.caps_from_command("next");
            state.can_go_previous &= self.caps_from_command("previous");
            state.can_seek &= self.caps.seek && state.state.is_active();
            Ok(Some(state))
        })
    }

    fn play_pause(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            self.require_commands(&["status", "play", "pause"])?;
            // From stopped, `play` starts. The target is always explicit: a bare
            // `pause` toggle is deprecated, and would undo another client's change.
            let mut c = self.conn().await?;
            let status = c.command("status").await?;
            // A missing or unknown state must not select an arbitrary mutation.
            match mpd_parse::field(&status, "state") {
                Some("stop") => c.command("play").await.map(|_| ()),
                Some("play") => c.command("pause 1").await.map(|_| ()),
                Some("pause") => c.command("pause 0").await.map(|_| ()),
                other => Err(MediaError::Backend(format!(
                    "mpd status has an unknown state {:?}",
                    other.map(sanitize_diag)
                ))),
            }
        })
    }
    fn next(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            self.require_commands(&["next"])?;
            self.conn().await?.command("next").await.map(|_| ())
        })
    }
    fn previous(&self) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            self.require_commands(&["previous"])?;
            self.conn().await?.command("previous").await.map(|_| ())
        })
    }
    fn set_shuffle(&self, on: bool) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            self.require_commands(&["random"])?;
            self.conn()
                .await?
                .command(&format!("random {}", on as u8))
                .await
                .map(|_| ())
        })
    }
    fn set_loop(&self, mode: LoopMode) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            self.require_commands(&["status", "repeat", "single"])?;
            let deadline = tokio::time::Instant::now() + LOOP_STAGE_BUDGET;
            let (repeat, single) = match mode {
                LoopMode::None => (0, "0"),
                LoopMode::Playlist => (1, "0"),
                LoopMode::Track => (1, "1"),
            };
            let (previous, stage, cause) = {
                let mut c = tokio::time::timeout(remaining(deadline), self.conn())
                    .await
                    .map_err(|_| MediaError::Unavailable("mpd connect timed out".into()))??;
                let status = c
                    .command_budget("status", Some(remaining(deadline)))
                    .await?;
                let previous = parse_loop_status(&status)?;
                if let Err(error) = c
                    .command_budget(&format!("repeat {repeat}"), Some(remaining(deadline)))
                    .await
                {
                    (previous, "repeat", error)
                } else if let Err(error) = c
                    .command_budget(&format!("single {single}"), Some(remaining(deadline)))
                    .await
                {
                    (previous, "single", error)
                } else {
                    return Ok(());
                }
            };
            self.reconcile_loop(
                (repeat, single),
                (previous.0, previous.1.as_str()),
                stage,
                cause,
                tokio::time::Instant::now() + LOOP_STAGE_BUDGET,
            )
            .await
        })
    }
    fn volume_step(&self, delta: f64) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            if delta.is_nan() {
                return Ok(());
            }
            self.require_commands(&["status", "setvol"])?;
            // One connection: observe, then write. Never write from a guess.
            let mut c = self.conn().await?;
            let status = c.command("status").await?;
            let Some(cur) = parse_volume(&status)? else {
                return Err(MediaError::Unsupported("mpd volume is unavailable".into()));
            };
            let next = relative_volume(cur, delta);
            c.command(&format!("setvol {next}")).await.map(|_| ())
        })
    }

    fn playlists(&self) -> BoxFuture<'_, Result<Vec<Playlist>, MediaError>> {
        Box::pin(async move {
            self.require_commands(&["listplaylists"])?;
            let rows = self.conn().await?.command("listplaylists").await?;
            Ok(mpd_parse::playlist_rows(&rows))
        })
    }
    /// Append the stored playlist to the queue and play its first song. The
    /// existing queue is kept: replacing it could not be undone.
    fn activate_playlist<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async move {
            self.require_commands(PLAYLIST_COMMANDS)?;
            let mut load = String::from("load ");
            quote_into(&mut load, id)?;
            let mut c = self.conn().await?;
            let first = parse_queue_length(&c.command("status").await?)?;
            c.command(&load).await?;
            if parse_queue_length(&c.command("status").await?)? <= first {
                return Err(MediaError::Backend("mpd playlist is empty".into()));
            }
            c.command(&format!("play {first}")).await.map(|_| ())
        })
    }

    fn queue(&self) -> BoxFuture<'_, Result<Vec<QueueItem>, MediaError>> {
        Box::pin(async move { self.queue_page().await.map(|page| page.items) })
    }
    fn queue_page(&self) -> BoxFuture<'_, Result<QueuePage, MediaError>> {
        Box::pin(async move {
            self.require_commands(QUEUE_COMMANDS)?;
            let mut c = self.conn().await?;
            let status = c.command("status").await?;
            let total = parse_queue_length(&status)?;
            let current = mpd_parse::field(&status, "songid");
            let shown = total.min(MAX_QUEUE_ITEMS);
            let mut items = Vec::with_capacity(shown);
            for start in (0..shown).step_by(QUEUE_WINDOW) {
                let end = (start + QUEUE_WINDOW).min(shown);
                let songs = c.command(&format!("playlistinfo {start}:{end}")).await?;
                items.extend(mpd_parse::queue_rows(&songs, current));
            }
            items.truncate(MAX_QUEUE_ITEMS);
            Ok(QueuePage { items, total })
        })
    }
    /// Play by MPD's stable song id, so a reordered queue cannot redirect the
    /// pick; a removed song is refused by the server.
    fn play_queue_item<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async move {
            self.require_commands(&["playid"])?;
            let id: u32 = id
                .parse()
                .map_err(|_| MediaError::Backend(format!("bad mpd song id {id:?}")))?;
            self.conn()
                .await?
                .command(&format!("playid {id}"))
                .await
                .map(|_| ())
        })
    }

    fn seek(&self, offset: Duration, forward: bool) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            self.require_commands(&["seekcur"])?;
            let sign = if forward { '+' } else { '-' };
            self.conn()
                .await?
                .command(&format!("seekcur {sign}{:.3}", offset.as_secs_f64()))
                .await
                .map(|_| ())
        })
    }
    fn set_position<'a>(
        &'a self,
        pos: Duration,
        _track_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), MediaError>> {
        Box::pin(async move {
            self.require_commands(&["seekcur"])?;
            self.conn()
                .await?
                .command(&format!("seekcur {:.3}", pos.as_secs_f64()))
                .await
                .map(|_| ())
        })
    }
    fn set_volume(&self, level: u8) -> BoxFuture<'_, Result<(), MediaError>> {
        Box::pin(async move {
            self.require_commands(&["setvol"])?;
            self.conn()
                .await?
                .command(&format!("setvol {}", level.min(100)))
                .await
                .map(|_| ())
        })
    }

    /// One daemon per endpoint.
    fn players(&self) -> BoxFuture<'_, Result<Vec<String>, MediaError>> {
        Box::pin(async { Ok(vec!["mpd".to_string()]) })
    }

    /// The `idle` push watcher.
    fn watch(&self) -> BoxFuture<'_, Result<Option<Box<dyn MediaWatch + Send>>, MediaError>> {
        Box::pin(async move {
            match Mpd::watch(self).await {
                Ok(w) => Ok(Some(Box::new(w) as Box<dyn MediaWatch + Send>)),
                Err(e) => {
                    tracing::debug!(target: "thegn::media", error = %e, "MPD watcher unavailable");
                    Err(e)
                }
            }
        })
    }

    fn caps(&self) -> MediaCaps {
        self.caps
    }
}

/// A push watcher blocked on MPD's `idle` command. Each `changed()` starts
/// `idle player mixer options` once and resumes the same response after future
/// cancellation. A dropped connection ends the stream.
pub struct MpdWatch {
    conn: Option<MpdConn>,
}

impl MediaWatch for MpdWatch {
    fn changed(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            let Some(conn) = self.conn.as_mut() else {
                return false;
            };
            match conn.idle_changed().await {
                Ok(()) => {
                    tracing::debug!(target: "thegn::media", "MPD idle tick");
                    true
                }
                Err(e) => {
                    // Connection lost — end the stream so the host reconnects.
                    tracing::debug!(target: "thegn::media", error = %e, "MPD idle stream ended");
                    self.conn = None;
                    false
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_defaults_to_localhost_tcp() {
        // Environment parsing belongs to the audited host boundary.
        let ep = MpdEndpoint::resolve("127.0.0.1:6600", None).unwrap();
        match ep.kind {
            EndpointKind::Tcp { host, port } => {
                assert_eq!(host, "127.0.0.1");
                assert_eq!(port, 6600);
            }
            _ => panic!("expected tcp"),
        }
    }

    #[test]
    fn endpoint_debug_redacts_password() {
        let sentinel = "mpd-debug-secret-sentinel";
        let endpoint = MpdEndpoint::resolve(
            "music.lan:6601",
            Some(crate::MpdPassword::new(sentinel.to_string())),
        )
        .unwrap();
        let rendered = format!("{endpoint:?}");
        assert!(!rendered.contains(sentinel));
        assert!(rendered.contains("REDACTED"));
    }

    #[test]
    fn resolve_explicit_host_port() {
        let ep = MpdEndpoint::resolve("music.lan:6601", None).unwrap();
        match ep.kind {
            EndpointKind::Tcp { host, port } => {
                assert_eq!(host, "music.lan");
                assert_eq!(port, 6601);
            }
            _ => panic!("expected tcp"),
        }
    }

    #[test]
    fn resolve_bare_host_defaults_port() {
        match MpdEndpoint::resolve("music.lan", None).unwrap().kind {
            EndpointKind::Tcp { host, port } => {
                assert_eq!(host, "music.lan");
                assert_eq!(port, 6600);
            }
            _ => panic!("expected tcp"),
        }
    }

    #[test]
    fn resolve_unix_path() {
        match MpdEndpoint::resolve("/run/mpd/socket", None).unwrap().kind {
            EndpointKind::Unix(p) => assert_eq!(p, "/run/mpd/socket"),
            _ => panic!("expected unix"),
        }
    }

    #[test]
    fn resolve_rejects_control_chars_in_unix_path() {
        for bad in [
            "/run/mpd/socket\nOK",
            "/run/mpd/\u{1b}socket",
            "/run/mpd/socket\0",
        ] {
            assert!(
                matches!(
                    MpdEndpoint::resolve(bad, None),
                    Err(MpdEndpointError::InvalidPath(_))
                ),
                "path must be rejected: {bad:?}"
            );
        }
        assert!(MpdEndpoint::resolve("/run/my mpd/socket", None).is_ok());
    }

    #[tokio::test]
    async fn dial_error_sanitizes_unix_socket_path() {
        for path in [
            "/nonexistent-thegn-mpd/\u{2028}socket",
            "/nonexistent-thegn-mpd/\u{202e}socket",
        ] {
            let ep = MpdEndpoint::resolve(path, None).unwrap();
            let err = MpdConn::dial(&ep).await.err().unwrap().to_string();
            assert!(!err.contains('\u{2028}'), "{err:?}");
            assert!(!err.contains('\u{202e}'), "{err:?}");
            assert!(err.contains("mpd unix"), "{err:?}");
            #[cfg(unix)]
            {
                let sanitized = sanitize_diag(path);
                assert!(err.contains(sanitized.as_str()), "{err:?}");
            }
        }
    }

    #[test]
    fn quote_escapes_only_when_needed() {
        assert_eq!(quote("hunter2"), "hunter2");
        assert_eq!(quote("two words"), "\"two words\"");
        assert_eq!(quote("a\"b"), "\"a\\\"b\"");
    }

    #[test]
    fn quote_into_rejects_control_chars_without_echoing() {
        for bad in ["a\nOK", "a\rb", "a\0b", "tab\there", "x\u{7f}"] {
            let mut out = String::from("password ");
            let err = quote_into(&mut out, bad).unwrap_err().to_string();
            assert_eq!(out, "password ");
            assert!(!err.contains("OK"));
        }
        let mut out = String::new();
        quote_into(&mut out, "two words").unwrap();
        assert_eq!(out, "\"two words\"");
    }

    /// MPD answers an unquoted apostrophe with "Invalid unquoted character".
    #[test]
    fn quote_into_quotes_an_apostrophe() {
        let mut out = String::new();
        quote_into(&mut out, "Bob's").unwrap();
        assert_eq!(out, "\"Bob's\"");
    }

    #[test]
    fn quote_into_emits_empty_argument_as_empty_quotes() {
        let mut out = String::from("password ");
        quote_into(&mut out, "").unwrap();
        assert_eq!(out, "password \"\"");
    }

    #[test]
    fn relative_volume_nan_delta_keeps_current_volume() {
        assert_eq!(relative_volume(40, f64::NAN), 40);
        assert_eq!(relative_volume(40, 0.1), 50);
        assert_eq!(relative_volume(40, f64::NEG_INFINITY), 0);
    }

    #[test]
    fn sanitize_diag_caps_and_strips_controls() {
        let long = format!("a\x1b[31m{}", "b".repeat(500));
        let d = sanitize_diag(&long);
        assert!(!d.contains('\x1b'));
        assert!(d.chars().count() <= MAX_DIAG_CHARS + 3);
    }

    #[test]
    fn sanitize_diag_drops_bidi_and_invisible_format_chars() {
        assert_eq!(
            sanitize_diag("a\u{202e}b\u{200b}c\u{e0041}d\u{feff}e"),
            "abcde"
        );
        assert_eq!(sanitize_diag("line\nbreak"), "line break");
    }

    #[tokio::test]
    async fn bounded_line_rejects_unterminated_overlong_input() {
        let data = vec![b'a'; 10_000];
        let mut r = BufReader::new(&data[..]);
        assert!(read_bounded_line(&mut r, 64).await.is_err());
    }

    #[tokio::test]
    async fn bounded_line_splits_and_rejects_bad_utf8() {
        let mut r = BufReader::new(&b"one\ntwo\n"[..]);
        assert_eq!(read_bounded_line(&mut r, 16).await.unwrap().unwrap(), "one");
        assert_eq!(read_bounded_line(&mut r, 16).await.unwrap().unwrap(), "two");
        assert!(read_bounded_line(&mut r, 16).await.unwrap().is_none());
        let mut bad = BufReader::new(&[0xff, 0xfe, b'\n'][..]);
        assert!(read_bounded_line(&mut bad, 16).await.is_err());
    }

    /// Serve `script` to the first TCP client after sending `greeting`, then
    /// keep the socket open (silent) until the test ends.
    async fn fake_server(greeting: Vec<u8>, reply: Vec<u8>) -> MpdEndpoint {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(&greeting).await.unwrap();
            let mut buf = [0u8; 256];
            if sock.read(&mut buf).await.is_err() {
                return;
            }
            if sock.write_all(&reply).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        MpdEndpoint::resolve(&format!("127.0.0.1:{port}"), None).unwrap()
    }

    #[tokio::test]
    async fn oversized_greeting_is_rejected() {
        let ep = fake_server(vec![b'x'; 4096], Vec::new()).await;
        assert!(MpdConn::dial(&ep).await.is_err());
    }

    #[tokio::test]
    async fn invalid_password_is_rejected_without_echoing_it() {
        let ep = fake_server(b"OK MPD 0.23.0\n".to_vec(), Vec::new()).await;
        let ep = MpdEndpoint::resolve(
            &format!(
                "127.0.0.1:{}",
                match ep.kind {
                    EndpointKind::Tcp { port, .. } => port,
                    EndpointKind::Unix(_) => unreachable!(),
                }
            ),
            Some(crate::MpdPassword::new("secret\nvalue".into())),
        )
        .unwrap();
        let err = MpdConn::dial(&ep).await.err().unwrap().to_string();
        assert!(err.contains("forbidden control character"));
        assert!(!err.contains("secret"));
    }

    #[tokio::test]
    async fn authentication_ack_is_not_echoed() {
        let sentinel = "mpd-auth-secret-sentinel";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept MPD client");
            let (r, mut w) = tokio::io::split(sock);
            w.write_all(b"OK MPD 0.23.0\n")
                .await
                .expect("write MPD greeting");
            let mut r = BufReader::new(r);
            let line = read_bounded_line(&mut r, 1024)
                .await
                .expect("read password command")
                .expect("password command line present");
            assert_eq!(line, format!("password {sentinel}"));
            w.write_all(b"ACK [3@0] {password} incorrect password mpd-auth-secret-sentinel\n")
                .await
                .expect("write authentication ACK");
        });
        let ep = MpdEndpoint::resolve(
            &format!("127.0.0.1:{port}"),
            Some(crate::MpdPassword::new(sentinel.to_string())),
        )
        .unwrap();
        let err = MpdConn::dial(&ep).await.err().unwrap().to_string();
        assert!(err.contains("authentication failed"), "{err}");
        assert!(!err.contains(sentinel), "{err}");
        server.await.expect("fake MPD server task failed");
    }

    #[tokio::test]
    async fn endless_rows_hit_the_pair_cap() {
        let reply = "a: b\n".repeat(MAX_RESPONSE_PAIRS + 10).into_bytes();
        let ep = fake_server(b"OK MPD 0.23.0\n".to_vec(), reply).await;
        let mut c = MpdConn::dial(&ep).await.unwrap();
        let err = c.command("status").await.unwrap_err().to_string();
        assert!(err.contains("rows"), "{err}");
    }

    #[tokio::test]
    async fn oversized_reply_line_is_discarded_and_later_rows_survive() {
        let reply = format!(
            "comment: {}\nTitle: visible\nOK\n",
            "x".repeat(MAX_LINE_BYTES + 100)
        );
        let ep = fake_server(b"OK MPD 0.23.0\n".to_vec(), reply.into_bytes()).await;
        let mut c = MpdConn::dial(&ep).await.unwrap();
        let rows = c.command("currentsong").await.unwrap();
        assert_eq!(mpd_parse::field(&rows, "Title"), Some("visible"));
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    async fn non_utf8_reply_line_is_decoded_lossily_and_command_succeeds() {
        let reply = b"Title: caf\xff\nArtist: visible\nOK\n".to_vec();
        let ep = fake_server(b"OK MPD 0.23.0\n".to_vec(), reply).await;
        let mut c = MpdConn::dial(&ep).await.unwrap();
        let rows = c.command("currentsong").await.unwrap();
        assert_eq!(mpd_parse::field(&rows, "Title"), Some("caf\u{fffd}"));
        assert_eq!(mpd_parse::field(&rows, "Artist"), Some("visible"));
    }

    #[tokio::test]
    async fn borrowed_reply_lines_do_not_leak_into_the_next_row() {
        // THE-3844: a line is now borrowed from the connection buffer and only
        // discarded by the next read, so a shorter row after a longer one (and
        // a row after a lossily decoded or oversized one) must start clean.
        let mut reply = b"Title: a much longer title than the rest\nfile: a.flac\n".to_vec();
        reply.extend_from_slice(b"Artist: caf\xff\nAlbum: x\nTime: 3\r\n");
        reply
            .extend_from_slice(format!("comment: {}\n", "x".repeat(MAX_LINE_BYTES + 1)).as_bytes());
        reply.extend_from_slice(b"Id: 7\nOK\n");
        let ep = fake_server(b"OK MPD 0.23.0\n".to_vec(), reply).await;
        let mut c = MpdConn::dial(&ep).await.unwrap();
        let rows = c.command("currentsong").await.unwrap();
        assert_eq!(
            rows.iter().collect::<Vec<_>>(),
            [
                ("Title", "a much longer title than the rest"),
                ("file", "a.flac"),
                ("Artist", "caf\u{fffd}"),
                ("Album", "x"),
                ("Time", "3"),
                ("Id", "7"),
            ]
        );
    }

    #[test]
    fn valid_utf8_reply_lines_are_borrowed_not_copied() {
        // THE-3844: only a lossily decoded display tag may own its text.
        let line = b"songid: 12";
        assert!(matches!(
            decode_response_line(line),
            Ok(Cow::Borrowed("songid: 12"))
        ));
        assert!(matches!(
            decode_response_line(b"Title: caf\xff"),
            Ok(Cow::Owned(_))
        ));
        assert!(decode_response_line(b"songid: 1\xff").is_err());
    }

    #[tokio::test]
    async fn non_utf8_identity_line_is_rejected() {
        let reply = b"songid: 1\xff\nOK\n".to_vec();
        let ep = fake_server(b"OK MPD 0.23.0\n".to_vec(), reply).await;
        let mut c = MpdConn::dial(&ep).await.unwrap();
        assert!(c.command("status").await.is_err());
    }

    #[tokio::test]
    async fn authentication_ack_does_not_echo_password() {
        let sentinel = "mpd-auth-secret-sentinel";
        let mut ep = fake_server(
            b"OK MPD 0.23.0\n".to_vec(),
            format!("ACK [5@0] {{password}} {sentinel}\n").into_bytes(),
        )
        .await;
        ep.password = Some(crate::MpdPassword::new(sentinel.into()));
        let err = MpdConn::dial(&ep).await.err().unwrap().to_string();
        assert!(err.contains("authentication failed"), "{err}");
        assert!(!err.contains(sentinel), "{err}");
    }

    /// Not only an ACK: any failed reply to the password command (here a
    /// malformed line echoing the credential) surfaces only the generic error.
    #[tokio::test]
    async fn any_authentication_failure_is_redacted_not_only_ack() {
        let sentinel = "mpd-auth-secret-sentinel";
        let mut reply = format!("password: {sentinel}").into_bytes();
        reply.extend_from_slice(b"\xff\n");
        let mut ep = fake_server(b"OK MPD 0.23.0\n".to_vec(), reply).await;
        ep.password = Some(crate::MpdPassword::new(sentinel.into()));
        let err = MpdConn::dial(&ep).await.err().unwrap().to_string();
        assert!(err.contains("authentication failed"), "{err}");
        assert!(!err.contains(sentinel), "{err}");
    }

    #[tokio::test]
    async fn non_utf8_greeting_is_still_rejected() {
        let ep = fake_server(b"OK MPD 0.23\xff\n".to_vec(), Vec::new()).await;
        assert!(MpdConn::dial(&ep).await.is_err());
    }

    #[tokio::test]
    async fn silent_peer_times_out_within_budget() {
        let ep = fake_server(b"OK MPD 0.23.0\n".to_vec(), Vec::new()).await;
        let mut c = MpdConn::dial(&ep).await.unwrap();
        let err = c
            .command_budget("status", Some(Duration::from_millis(100)))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("timed out"), "{err}");
    }

    #[tokio::test]
    async fn command_with_line_break_is_refused_before_writing() {
        let ep = fake_server(b"OK MPD 0.23.0\n".to_vec(), b"OK\n".to_vec()).await;
        let mut c = MpdConn::dial(&ep).await.unwrap();
        assert!(c.command("status\nclear").await.is_err());
    }

    #[tokio::test]
    async fn idle_resume_after_cancellation_does_not_send_a_second_frame() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (idle_tx, idle_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(sock);
            w.write_all(b"OK MPD 0.23.0\n").await.unwrap();
            let mut r = BufReader::new(r);
            let first = read_bounded_line(&mut r, 1024).await.unwrap().unwrap();
            idle_tx
                .send(first)
                .expect("idle receiver remains alive until the first frame arrives");
            let second =
                tokio::time::timeout(Duration::from_millis(100), read_bounded_line(&mut r, 1024))
                    .await;
            w.write_all(b"changed: player\nOK\n").await.unwrap();
            second
        });
        let ep = MpdEndpoint::resolve(&format!("127.0.0.1:{port}"), None).unwrap();
        let watch = MpdWatch {
            conn: Some(MpdConn::dial(&ep).await.unwrap()),
        };
        let mut watch = watch;
        async fn cancel_after_write(
            watch: &mut MpdWatch,
            idle_rx: tokio::sync::oneshot::Receiver<String>,
        ) {
            let changed = watch.changed();
            tokio::pin!(changed);
            tokio::select! {
                _ = &mut changed => panic!("idle unexpectedly completed"),
                first = idle_rx => assert_eq!(first.unwrap(), "idle player mixer options"),
            }
        }
        cancel_after_write(&mut watch, idle_rx).await;
        assert!(watch.changed().await);
        assert!(
            server.await.unwrap().is_err(),
            "server received a duplicate idle frame"
        );
    }

    fn tcp(s: &str) -> Result<(String, u16), MpdEndpointError> {
        match MpdEndpoint::resolve(s, None)?.kind {
            EndpointKind::Tcp { host, port } => Ok((host, port)),
            EndpointKind::Unix(_) => panic!("expected tcp"),
        }
    }

    #[test]
    fn endpoint_parser_table() {
        assert_eq!(tcp("[::1]:6601"), Ok(("::1".into(), 6601)));
        assert_eq!(tcp("[::1]"), Ok(("::1".into(), 6600)));
        assert_eq!(tcp("host:65535"), Ok(("host".into(), 65535)));
        assert!(matches!(
            tcp("host:0"),
            Err(MpdEndpointError::InvalidPort(_))
        ));
        assert!(matches!(
            tcp("host:65536"),
            Err(MpdEndpointError::InvalidPort(_))
        ));
        assert!(matches!(
            tcp("host:abc"),
            Err(MpdEndpointError::InvalidPort(_))
        ));
        assert!(matches!(
            tcp("host:"),
            Err(MpdEndpointError::InvalidPort(_))
        ));
        // THE-3780: `u16` parsing accepts a leading `+`, and the old trim
        // accepted padding; both are non-numeric port text.
        for bad in [
            "host:+80",
            "host: 80",
            "host:80 x",
            "host:-80",
            "[::1]:+80",
            "[::1]: 80",
        ] {
            assert!(
                matches!(tcp(bad), Err(MpdEndpointError::InvalidPort(_))),
                "{bad:?} must be an invalid port"
            );
        }
        assert_eq!(tcp("host:080"), Ok(("host".into(), 80)));
        assert_eq!(tcp(":6600"), Err(MpdEndpointError::EmptyHost));
        assert!(matches!(
            tcp("::1"),
            Err(MpdEndpointError::AmbiguousHost(_))
        ));
        assert!(matches!(tcp("[::1"), Err(MpdEndpointError::InvalidIpv6(_))));
        assert!(matches!(
            tcp("[nope]:1"),
            Err(MpdEndpointError::InvalidIpv6(_))
        ));
        assert!(matches!(
            tcp("[::1]x"),
            Err(MpdEndpointError::InvalidIpv6(_))
        ));
        assert!(matches!(
            tcp("a b:1"),
            Err(MpdEndpointError::InvalidHost(_))
        ));
        assert_eq!(tcp("   ").unwrap_err(), MpdEndpointError::Empty);
        assert!(MpdEndpoint::resolve("/run/mpd/socket", None).is_ok());
    }

    #[test]
    fn volume_parse_never_fabricates() {
        let p = |v: &str| {
            let mut status = Pairs::default();
            status.push("volume", v);
            status
        };
        assert_eq!(parse_volume(&Pairs::default()).unwrap(), None);
        assert_eq!(parse_volume(&p("-1")).unwrap(), None);
        assert_eq!(parse_volume(&p("40")).unwrap(), Some(40));
        assert!(parse_volume(&p("loud")).is_err());
        assert_eq!(relative_volume(40, 0.05), 45);
        assert_eq!(relative_volume(98, 0.05), 100);
    }

    #[test]
    fn command_capabilities_require_each_advertised_command() {
        let pairs = |names: &[&str]| {
            let mut out = Pairs::default();
            for name in names {
                out.push("command", name);
            }
            out
        };
        let caps = caps_from_commands(&pairs(&[
            "status", "setvol", "random", "repeat", "single", "seekcur", "idle",
        ]));
        assert!(caps.volume && caps.abs_volume);
        assert!(caps.shuffle && caps.loop_mode && caps.seek && caps.signals);
        assert!(!caps.playlists && !caps.queue && !caps.art);
        let caps = caps_from_commands(&pairs(&["status", "play", "repeat", "seekcur"]));
        assert!(!caps.volume && !caps.abs_volume);
        assert!(!caps.loop_mode && !caps.shuffle && !caps.signals);
        assert!(caps.seek);
        let caps = caps_from_commands(&pairs(&["repeat", "single"]));
        assert!(!caps.loop_mode);
        let queue = ["status", "playlistinfo", "playid"];
        let playlists = ["listplaylists", "status", "load", "play"];
        assert!(caps_from_commands(&pairs(&queue)).queue);
        assert!(caps_from_commands(&pairs(&playlists)).playlists);
        for missing in 0..queue.len() {
            let mut names = queue.to_vec();
            names.remove(missing);
            assert!(!caps_from_commands(&pairs(&names)).queue, "{names:?}");
        }
        for missing in 0..playlists.len() {
            let mut names = playlists.to_vec();
            names.remove(missing);
            assert!(!caps_from_commands(&pairs(&names)).playlists, "{names:?}");
        }
    }

    /// Fake server that answers every command with `reply` and records them.
    async fn recording_server(
        reply: &'static str,
    ) -> (MpdEndpoint, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let (r, mut w) = tokio::io::split(sock);
            if w.write_all(b"OK MPD 0.23.0\n").await.is_err() {
                return;
            }
            let mut r = BufReader::new(r);
            while let Ok(Some(l)) = read_bounded_line(&mut r, 1024).await {
                log.lock().unwrap().push(l);
                if w.write_all(reply.as_bytes()).await.is_err() {
                    return;
                }
            }
        });
        (
            MpdEndpoint::resolve(&format!("127.0.0.1:{port}"), None).unwrap(),
            seen,
        )
    }

    /// Fake server that gives each received command its corresponding reply.
    async fn scripted_server(
        replies: Vec<&'static str>,
    ) -> (MpdEndpoint, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let index = std::sync::Arc::new(std::sync::Mutex::new(0));
            while let Ok((sock, _)) = listener.accept().await {
                let (r, mut w) = tokio::io::split(sock);
                if w.write_all(b"OK MPD 0.23.0\n").await.is_err() {
                    continue;
                }
                let mut r = BufReader::new(r);
                let log = log.clone();
                let replies = replies.clone();
                let index = index.clone();
                tokio::spawn(async move {
                    while let Ok(Some(line)) = read_bounded_line(&mut r, 1024).await {
                        log.lock().unwrap().push(line);
                        let reply = {
                            let mut next = index.lock().unwrap();
                            let reply = replies.get(*next).copied().unwrap_or("OK\n");
                            *next += 1;
                            reply
                        };
                        if w.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (
            MpdEndpoint::resolve(&format!("127.0.0.1:{port}"), None).unwrap(),
            seen,
        )
    }

    async fn closed_connection_server() -> MpdEndpoint {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            socket.write_all(b"OK MPD 0.23.0\n").await.unwrap();
        });
        MpdEndpoint::resolve(&format!("127.0.0.1:{port}"), None).unwrap()
    }

    fn all_commands() -> Vec<String> {
        [
            "status",
            "play",
            "pause",
            "next",
            "previous",
            "random",
            "repeat",
            "single",
            "setvol",
            "seekcur",
            "currentsong",
            "idle",
            "playlistinfo",
            "playid",
            "listplaylists",
            "load",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    }

    #[derive(Clone, Copy)]
    enum TestControl {
        PlayPause,
        Next,
        Previous,
        Shuffle,
        Loop,
        VolumeStep,
        Seek,
        Position,
        Volume,
    }

    async fn run_control(m: &Mpd, control: TestControl) -> Result<(), MediaError> {
        match control {
            TestControl::PlayPause => m.play_pause().await,
            TestControl::Next => m.next().await,
            TestControl::Previous => m.previous().await,
            TestControl::Shuffle => m.set_shuffle(true).await,
            TestControl::Loop => m.set_loop(LoopMode::Playlist).await,
            TestControl::VolumeStep => m.volume_step(0.05).await,
            TestControl::Seek => m.seek(Duration::from_millis(2500), true).await,
            TestControl::Position => m.set_position(Duration::from_secs(3), None).await,
            TestControl::Volume => m.set_volume(30).await,
        }
    }

    struct ControlCase {
        name: &'static str,
        control: TestControl,
        expected: &'static [&'static str],
        first_mutation: &'static str,
        status_reply: Option<&'static str>,
        ack_reply: &'static str,
        success_replies: &'static [&'static str],
    }

    fn control_cases() -> [ControlCase; 9] {
        [
            ControlCase {
                name: "play_pause",
                control: TestControl::PlayPause,
                expected: &["status", "pause 1"],
                first_mutation: "pause",
                status_reply: Some("state: play\nOK\n"),
                ack_reply: "ACK [4@0] {pause} you don't have permission for \"cmd\"\n",
                success_replies: &["state: play\nOK\n", "OK\n"],
            },
            ControlCase {
                name: "next",
                control: TestControl::Next,
                expected: &["next"],
                first_mutation: "next",
                status_reply: None,
                ack_reply: "ACK [4@0] {next} you don't have permission for \"cmd\"\n",
                success_replies: &["OK\n"],
            },
            ControlCase {
                name: "previous",
                control: TestControl::Previous,
                expected: &["previous"],
                first_mutation: "previous",
                status_reply: None,
                ack_reply: "ACK [4@0] {previous} you don't have permission for \"cmd\"\n",
                success_replies: &["OK\n"],
            },
            ControlCase {
                name: "set_shuffle",
                control: TestControl::Shuffle,
                expected: &["random 1"],
                first_mutation: "random",
                status_reply: None,
                ack_reply: "ACK [4@0] {random} you don't have permission for \"cmd\"\n",
                success_replies: &["OK\n"],
            },
            ControlCase {
                name: "set_loop",
                control: TestControl::Loop,
                expected: &["status", "repeat 1", "single 0"],
                first_mutation: "repeat",
                status_reply: Some("repeat: 0\nsingle: 0\nOK\n"),
                ack_reply: "ACK [4@0] {repeat} you don't have permission for \"cmd\"\n",
                success_replies: &["repeat: 0\nsingle: 0\nOK\n", "OK\n", "OK\n"],
            },
            ControlCase {
                name: "volume_step",
                control: TestControl::VolumeStep,
                expected: &["status", "setvol 45"],
                first_mutation: "setvol",
                status_reply: Some("volume: 40\nstate: play\nOK\n"),
                ack_reply: "ACK [4@0] {setvol} you don't have permission for \"cmd\"\n",
                success_replies: &["volume: 40\nstate: play\nOK\n", "OK\n"],
            },
            ControlCase {
                name: "seek",
                control: TestControl::Seek,
                expected: &["seekcur +2.500"],
                first_mutation: "seekcur",
                status_reply: None,
                ack_reply: "ACK [4@0] {seekcur} you don't have permission for \"cmd\"\n",
                success_replies: &["OK\n"],
            },
            ControlCase {
                name: "set_position",
                control: TestControl::Position,
                expected: &["seekcur 3.000"],
                first_mutation: "seekcur",
                status_reply: None,
                ack_reply: "ACK [4@0] {seekcur} you don't have permission for \"cmd\"\n",
                success_replies: &["OK\n"],
            },
            ControlCase {
                name: "set_volume",
                control: TestControl::Volume,
                expected: &["setvol 30"],
                first_mutation: "setvol",
                status_reply: None,
                ack_reply: "ACK [4@0] {setvol} you don't have permission for \"cmd\"\n",
                success_replies: &["OK\n"],
            },
        ]
    }

    #[tokio::test]
    async fn controls_refuse_commands_the_connection_did_not_advertise() {
        for case in control_cases() {
            let (ep, seen) = recording_server("OK\n").await;
            let mut commands = all_commands();
            commands.retain(|command| command != case.first_mutation);
            let m = Mpd {
                ep,
                caps: MediaCaps::default(),
                commands,
            };

            let result = run_control(&m, case.control).await;
            assert!(
                matches!(&result, Err(MediaError::Unsupported(_))),
                "{}: {result:?}",
                case.name
            );
            if let Err(MediaError::Unsupported(reason)) = &result {
                assert!(
                    reason.contains(case.first_mutation),
                    "{}: refusal must name `{}`: {reason}",
                    case.name,
                    case.first_mutation
                );
            }
            assert!(
                seen.lock().unwrap().is_empty(),
                "{}: refused command must not dial or write a frame",
                case.name
            );
        }
    }

    // Positive control at 1244379d1, except where the fixture had commands: vec![].
    #[tokio::test]
    async fn control_matrix_success_ack_and_closed_connection() {
        for case in control_cases() {
            let (ep, seen) = scripted_server(case.success_replies.to_vec()).await;
            let m = Mpd {
                ep,
                caps: MediaCaps::default(),
                commands: all_commands(),
            };
            let result = run_control(&m, case.control).await;
            assert!(result.is_ok(), "{}: {result:?}", case.name);
            let expected = case
                .expected
                .iter()
                .map(|frame| (*frame).to_string())
                .collect::<Vec<_>>();
            assert_eq!(
                seen.lock().unwrap().clone(),
                expected,
                "{}: success frames",
                case.name
            );

            let mut ack_replies = Vec::new();
            if let Some(status_reply) = case.status_reply {
                ack_replies.push(status_reply);
            }
            ack_replies.push(case.ack_reply);
            if matches!(case.control, TestControl::Loop) {
                ack_replies.push("repeat: 0\nsingle: 0\nOK\n");
            }
            let (ep, _) = scripted_server(ack_replies).await;
            let m = Mpd {
                ep,
                caps: MediaCaps::default(),
                commands: all_commands(),
            };
            let result = run_control(&m, case.control).await;
            if matches!(case.control, TestControl::Loop) {
                assert!(result.is_err(), "{}: {result:?}", case.name);
            } else {
                assert!(
                    matches!(&result, Err(MediaError::Backend(_))),
                    "{}: {result:?}",
                    case.name
                );
            }

            let ep = closed_connection_server().await;
            let m = Mpd {
                ep,
                caps: MediaCaps::default(),
                commands: all_commands(),
            };
            let result = run_control(&m, case.control).await;
            assert!(result.is_err(), "{}: {result:?}", case.name);
        }
    }

    /// Fake server that leaves `single` unanswered on the first connection,
    /// then answers the rollback only on a newly accepted connection.
    async fn single_timeout_server() -> (MpdEndpoint, std::sync::Arc<std::sync::Mutex<Vec<String>>>)
    {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let (r, mut w) = tokio::io::split(sock);
            if w.write_all(b"OK MPD 0.23.0\n").await.is_err() {
                return;
            }
            let first_log = log.clone();
            tokio::spawn(async move {
                let mut r = BufReader::new(r);
                while let Ok(Some(line)) = read_bounded_line(&mut r, 1024).await {
                    first_log.lock().unwrap().push(line.clone());
                    match line.as_str() {
                        "status" => {
                            if w.write_all(b"repeat: 0\nsingle: 0\nOK\n").await.is_err() {
                                return;
                            }
                        }
                        "repeat 1" if w.write_all(b"OK\n").await.is_err() => return,
                        "repeat 1" => {}
                        _ => {}
                    }
                }
            });

            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let (r, mut w) = tokio::io::split(sock);
            if w.write_all(b"OK MPD 0.23.0\n").await.is_err() {
                return;
            }
            let mut r = BufReader::new(r);
            while let Ok(Some(line)) = read_bounded_line(&mut r, 1024).await {
                log.lock().unwrap().push(line.clone());
                let reply = match line.as_str() {
                    "status" => "repeat: 1\nsingle: 0\nOK\n",
                    "repeat 0" => "OK\n",
                    _ => continue,
                };
                if let Err(error) = w.write_all(reply.as_bytes()).await {
                    tracing::debug!(target: "thegn::media", %error, "fake MPD rollback response failed");
                    return;
                }
            }
        });
        (
            MpdEndpoint::resolve(&format!("127.0.0.1:{port}"), None).unwrap(),
            seen,
        )
    }

    /// Fake server that applies `repeat 1` but withholds its reply, then reports
    /// that committed value to the fresh reconciliation connection.
    async fn repeat_timeout_server() -> (MpdEndpoint, std::sync::Arc<std::sync::Mutex<Vec<String>>>)
    {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let (r, mut w) = tokio::io::split(sock);
            if w.write_all(b"OK MPD 0.23.0\n").await.is_err() {
                return;
            }
            let mut r = BufReader::new(r);
            // Keep the socket open after `repeat 1`; the timeout must come from
            // the client deadline rather than an early EOF.
            while let Ok(Some(line)) = read_bounded_line(&mut r, 1024).await {
                log.lock().unwrap().push(line.clone());
                if line == "status" && w.write_all(b"repeat: 0\nsingle: 0\nOK\n").await.is_err() {
                    return;
                }
            }

            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let (r, mut w) = tokio::io::split(sock);
            if w.write_all(b"OK MPD 0.23.0\n").await.is_err() {
                return;
            }
            let mut r = BufReader::new(r);
            while let Ok(Some(line)) = read_bounded_line(&mut r, 1024).await {
                log.lock().unwrap().push(line.clone());
                let reply = match line.as_str() {
                    "status" => "repeat: 1\nsingle: 0\nOK\n",
                    "repeat 0" => "OK\n",
                    _ => continue,
                };
                if w.write_all(reply.as_bytes()).await.is_err() {
                    return;
                }
            }
        });
        (
            MpdEndpoint::resolve(&format!("127.0.0.1:{port}"), None).unwrap(),
            seen,
        )
    }

    #[tokio::test]
    async fn volume_step_without_observed_volume_writes_nothing() {
        let (ep, seen) = recording_server("volume: -1\nstate: play\nOK\n").await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        let err = m.volume_step(0.05).await.unwrap_err();
        assert!(matches!(err, MediaError::Unsupported(_)), "{err:?}");
        let cmds = seen.lock().unwrap().clone();
        assert_eq!(cmds, vec!["status".to_string()]);
    }

    #[tokio::test]
    async fn volume_step_writes_relative_to_observed_on_one_connection() {
        let (ep, seen) = recording_server("volume: 40\nstate: play\nOK\n").await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        m.volume_step(0.05).await.unwrap();
        let cmds = seen.lock().unwrap().clone();
        assert_eq!(cmds, vec!["status".to_string(), "setvol 45".to_string()]);
    }

    #[tokio::test]
    async fn volume_step_with_nan_does_not_write() {
        let (ep, seen) = recording_server("volume: 40\nstate: play\nOK\n").await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        m.volume_step(f64::NAN).await.unwrap();
        let cmds = seen.lock().unwrap().clone();
        assert!(cmds.iter().all(|cmd| cmd != "setvol 40"));
        assert!(cmds.iter().all(|cmd| !cmd.starts_with("setvol ")));
    }

    #[tokio::test]
    async fn play_pause_with_missing_state_does_not_mutate() {
        let (ep, seen) = recording_server("volume: 40\nOK\n").await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        assert!(m.play_pause().await.is_err());
        assert_eq!(seen.lock().unwrap().clone(), vec!["status".to_string()]);
    }

    #[tokio::test]
    async fn stopped_snapshot_does_not_advertise_seek() {
        let (ep, _) = recording_server("state: stop\nOK\n").await;
        let m = Mpd {
            ep,
            caps: MediaCaps {
                seek: true,
                ..MediaCaps::default()
            },
            commands: vec!["seekcur".into()],
        };

        let snapshot = m.snapshot().await.unwrap().unwrap();
        assert!(!snapshot.can_seek);
    }

    #[tokio::test]
    async fn queue_and_playlists_need_advertised_commands_and_send_nothing() {
        let (ep, seen) = recording_server("OK\n").await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: vec!["status".into(), "play".into()],
        };
        let refused = |result: Result<(), MediaError>| {
            assert!(matches!(result, Err(MediaError::Unsupported(_))));
        };
        refused(m.playlists().await.map(|_| ()));
        refused(m.activate_playlist("x").await);
        refused(m.queue_page().await.map(|_| ()));
        refused(m.play_queue_item("1").await);
        assert!(seen.lock().unwrap().is_empty());
    }

    /// An [`Mpd`] allowed every command, against a scripted server.
    async fn scripted_mpd(
        replies: Vec<&'static str>,
    ) -> (Mpd, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let (ep, seen) = scripted_server(replies).await;
        let mpd = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        (mpd, seen)
    }

    fn leak(reply: String) -> &'static str {
        Box::leak(reply.into_boxed_str())
    }

    #[tokio::test]
    async fn play_pause_sends_an_explicit_target() {
        for (state, expected) in [
            ("state: play\nOK\n", "pause 1"),
            ("state: pause\nOK\n", "pause 0"),
            ("state: stop\nOK\n", "play"),
        ] {
            let (m, seen) = scripted_mpd(vec![state, "OK\n"]).await;
            m.play_pause().await.unwrap();
            assert_eq!(*seen.lock().unwrap(), ["status", expected]);
        }
    }

    /// 510 songs of 20 rows are over twice [`MAX_RESPONSE_PAIRS`] in one reply.
    #[tokio::test]
    async fn long_tagged_queue_is_read_in_windows_and_capped() {
        let mut replies = vec!["state: play\nplaylistlength: 510\nsongid: 1001\nOK\n"];
        let mut expected = vec!["status".to_string()];
        for start in (0..MAX_QUEUE_ITEMS).step_by(QUEUE_WINDOW) {
            let end = start + QUEUE_WINDOW;
            expected.push(format!("playlistinfo {start}:{end}"));
            let songs = (start..end)
                .map(|n| {
                    let tags = "Performer: someone\n".repeat(17);
                    format!("file: {n}.flac\nTitle: Song {n}\n{tags}Id: {}\n", 1000 + n)
                })
                .collect::<String>();
            replies.push(leak(songs + "OK\n"));
        }
        let (m, seen) = scripted_mpd(replies).await;
        let page = m.queue_page().await.unwrap();
        assert_eq!(*seen.lock().unwrap(), expected);
        assert_eq!((page.items.len(), page.total), (MAX_QUEUE_ITEMS, 510));
        assert_eq!(page.items[499].title, "Song 499");
        let current: Vec<_> = page.items.iter().filter(|row| row.is_current).collect();
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].id, "1001");
    }

    #[tokio::test]
    async fn empty_queue_needs_no_listing_and_an_unreadable_length_is_an_error() {
        let (m, seen) = scripted_mpd(vec!["state: stop\nplaylistlength: 0\nOK\n"]).await;
        assert_eq!(m.queue_page().await.unwrap(), QueuePage::default());
        assert_eq!(*seen.lock().unwrap(), ["status"]);
        let (m, _) = scripted_mpd(vec!["state: stop\nOK\n"]).await;
        assert!(matches!(m.queue().await, Err(MediaError::Backend(_))));
    }

    #[tokio::test]
    async fn queue_and_playlist_replies_stay_inside_the_row_cap() {
        let flood = leak("file: x\n".repeat(MAX_RESPONSE_PAIRS + 1) + "OK\n");
        let (m, _) = scripted_mpd(vec!["playlistlength: 1\nOK\n", flood]).await;
        let error = m.queue_page().await.unwrap_err().to_string();
        assert!(error.contains("rows"), "{error}");

        let flood = leak("playlist: x\n".repeat(MAX_RESPONSE_PAIRS + 1) + "OK\n");
        let (m, _) = scripted_mpd(vec![flood]).await;
        let error = m.playlists().await.unwrap_err().to_string();
        assert!(error.contains("rows"), "{error}");
    }

    #[tokio::test]
    async fn queue_item_plays_by_song_id_and_rejects_anything_else() {
        let (m, seen) = scripted_mpd(vec!["OK\n", "ACK [50@0] {playid} No such song\n"]).await;
        m.play_queue_item("1001").await.unwrap();
        assert!(matches!(
            m.play_queue_item("1002").await,
            Err(MediaError::Backend(message)) if message.contains("No such song")
        ));
        for bad in ["", "-1", "1 2", "1:4", "song"] {
            assert!(m.play_queue_item(bad).await.is_err(), "{bad:?}");
        }
        assert_eq!(*seen.lock().unwrap(), ["playid 1001", "playid 1002"]);
    }

    #[tokio::test]
    async fn playlists_are_listed_and_activation_plays_the_appended_songs() {
        let (m, seen) = scripted_mpd(vec![
            "playlist: Bob's mix\nLast-Modified: 2026-01-01T00:00:00Z\nplaylist: jazz\nOK\n",
            "playlistlength: 4\nOK\n",
            "OK\n",
            "playlistlength: 9\nOK\n",
            "OK\n",
        ])
        .await;
        let lists = m.playlists().await.unwrap();
        let names: Vec<_> = lists.iter().map(|list| list.name.as_str()).collect();
        assert_eq!(names, ["Bob's mix", "jazz"]);
        m.activate_playlist(&lists[0].id).await.unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "listplaylists",
                "status",
                "load \"Bob's mix\"",
                "status",
                "play 4",
            ]
        );
    }

    #[tokio::test]
    async fn failed_or_empty_playlist_load_never_plays() {
        let (m, seen) = scripted_mpd(vec![
            "playlistlength: 4\nOK\n",
            "ACK [50@0] {load} No such playlist\n",
        ])
        .await;
        assert!(m.activate_playlist("gone").await.is_err());
        assert_eq!(*seen.lock().unwrap(), ["status", "load gone"]);

        let (m, seen) = scripted_mpd(vec![
            "playlistlength: 4\nOK\n",
            "OK\n",
            "playlistlength: 4\nOK\n",
        ])
        .await;
        assert!(m.activate_playlist("empty").await.is_err());
        assert_eq!(*seen.lock().unwrap(), ["status", "load empty", "status"]);

        let (m, seen) = scripted_mpd(Vec::new()).await;
        assert!(m.activate_playlist("a\nclear").await.is_err());
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn connect_discovers_conservative_command_capabilities() {
        let (ep, _seen) = recording_server("command: status\ncommand: play\nOK\n").await;
        let m = Mpd::connect(ep).await.unwrap();
        assert!(!m.caps().volume);
        assert!(!m.caps().seek);
        assert!(!m.caps().signals);
    }

    #[tokio::test]
    async fn snapshot_rejects_unknown_state() {
        let (ep, _seen) = recording_server("volume: 40\nOK\n").await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: vec![],
        };
        assert!(matches!(m.snapshot().await, Err(MediaError::Backend(_))));
    }

    #[tokio::test]
    async fn snapshot_reports_daemon_disappearance() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let ep = MpdEndpoint::resolve(&format!("127.0.0.1:{port}"), None).unwrap();
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: vec![],
        };
        assert!(matches!(
            m.snapshot().await,
            Err(MediaError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn set_loop_rolls_back_repeat_when_single_fails() {
        let (ep, seen) = scripted_server(vec![
            "repeat: 0\nsingle: 0\nOK\n",
            "OK\n",
            "ACK [4@0] {single} denied\n",
            "repeat: 1\nsingle: 0\nOK\n",
            "OK\n",
        ])
        .await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        let error = m.set_loop(LoopMode::Track).await.unwrap_err();
        assert!(error.to_string().contains("rolled back"), "{error}");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                "status".to_string(),
                "repeat 1".to_string(),
                "single 1".to_string(),
                "status".to_string(),
                "repeat 0".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn set_loop_rolls_back_on_a_fresh_connection_after_single_timeout() {
        // The stage deadline bounds this timeout path to LOOP_STAGE_BUDGET.
        let (ep, seen) = single_timeout_server().await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        let error = m.set_loop(LoopMode::Track).await.unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(error.to_string().contains("rolled back"), "{error}");
        assert!(!error.to_string().contains("rollback failed"), "{error}");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                "status".to_string(),
                "repeat 1".to_string(),
                "single 1".to_string(),
                "status".to_string(),
                "repeat 0".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn set_loop_with_unknown_repeat_does_not_mutate() {
        let (ep, seen) = scripted_server(vec!["single: 0\nOK\n"]).await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        assert!(matches!(
            m.set_loop(LoopMode::Track).await,
            Err(MediaError::Backend(_))
        ));
        assert_eq!(seen.lock().unwrap().clone(), vec!["status".to_string()]);
    }

    #[tokio::test]
    async fn set_loop_repeat_ack_with_unchanged_status_reports_unchanged() {
        let (ep, seen) = scripted_server(vec![
            "repeat: 0\nsingle: 0\nOK\n",
            "ACK [4@0] {repeat} denied\n",
            "repeat: 0\nsingle: 0\nOK\n",
        ])
        .await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        let error = m.set_loop(LoopMode::Track).await.unwrap_err();
        assert!(error.to_string().contains("unchanged"), "{error}");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                "status".to_string(),
                "repeat 1".to_string(),
                "status".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn set_loop_repeat_timeout_that_committed_is_rolled_back() {
        let (ep, seen) = repeat_timeout_server().await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        let error = m.set_loop(LoopMode::Track).await.unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(error.to_string().contains("rolled back"), "{error}");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                "status".to_string(),
                "repeat 1".to_string(),
                "status".to_string(),
                "repeat 0".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn set_loop_single_ack_preserves_oneshot_and_restores_repeat() {
        let (ep, seen) = scripted_server(vec![
            "repeat: 0\nsingle: oneshot\nOK\n",
            "OK\n",
            "ACK [4@0] {single} denied\n",
            "repeat: 1\nsingle: 0\nOK\n",
            "OK\n",
            "OK\n",
        ])
        .await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        let error = m.set_loop(LoopMode::Playlist).await.unwrap_err();
        assert!(error.to_string().contains("rolled back"), "{error}");
        assert!(error.to_string().contains("single} denied"), "{error}");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                "status".to_string(),
                "repeat 1".to_string(),
                "single 0".to_string(),
                "status".to_string(),
                "repeat 0".to_string(),
                "single oneshot".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn set_loop_unreadable_status_reports_cause_and_stops_after_failed_restore_repeat() {
        let (ep, seen) = scripted_server(vec![
            "repeat: 0\nsingle: 0\nOK\n",
            "OK\n",
            "ACK [4@0] {single} denied\n",
            "ACK [4@0] {status} unavailable\n",
            "ACK [4@0] {repeat} denied\n",
        ])
        .await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        let error = m.set_loop(LoopMode::Track).await.unwrap_err();
        assert!(
            error.to_string().contains("status could not be re-read"),
            "{error}"
        );
        assert!(error.to_string().contains("unavailable"), "{error}");
        assert!(error.to_string().contains("single} denied"), "{error}");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                "status".to_string(),
                "repeat 1".to_string(),
                "single 1".to_string(),
                "status".to_string(),
                "repeat 0".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn set_loop_with_unknown_single_does_not_mutate() {
        let (ep, seen) = scripted_server(vec!["repeat: 0\nsingle: 2\nOK\n"]).await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        assert!(matches!(
            m.set_loop(LoopMode::Track).await,
            Err(MediaError::Backend(_))
        ));
        assert_eq!(seen.lock().unwrap().clone(), vec!["status".to_string()]);
    }

    #[tokio::test]
    async fn set_loop_single_failure_observing_target_restores_and_reports_cause() {
        let (ep, seen) = scripted_server(vec![
            "repeat: 0\nsingle: 0\nOK\n",
            "OK\n",
            "ACK [4@0] {single} late\n",
            "repeat: 1\nsingle: 1\nOK\n",
            "OK\n",
            "OK\n",
        ])
        .await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        let error = m.set_loop(LoopMode::Track).await.unwrap_err();
        assert!(error.to_string().contains("single} late"), "{error}");
        assert!(error.to_string().contains("rolled back"), "{error}");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                "status".to_string(),
                "repeat 1".to_string(),
                "single 1".to_string(),
                "status".to_string(),
                "repeat 0".to_string(),
                "single 0".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn seek_preserves_subsecond_precision() {
        let (ep, seen) = recording_server("OK\n").await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        m.seek(Duration::from_millis(1500), true).await.unwrap();
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec!["seekcur +1.500".to_string()]
        );
    }

    #[tokio::test]
    async fn set_loop_single_timeout_rolls_back_inside_the_op_budget() {
        let (ep, seen) = single_timeout_server().await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        let result =
            tokio::time::timeout(crate::MEDIA_OP_BUDGET, m.set_loop(LoopMode::Track)).await;
        assert!(
            result.is_ok(),
            "set_loop must finish inside MEDIA_OP_BUDGET"
        );
        let error = result.unwrap().unwrap_err().to_string();
        assert!(error.contains("rolled back"), "{error}");
        assert!(!error.contains("rollback failed"), "{error}");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                "status".to_string(),
                "repeat 1".to_string(),
                "single 1".to_string(),
                "status".to_string(),
                "repeat 0".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn set_loop_repeat_timeout_rolls_back_inside_the_op_budget() {
        let (ep, seen) = repeat_timeout_server().await;
        let m = Mpd {
            ep,
            caps: MediaCaps::default(),
            commands: all_commands(),
        };
        let result =
            tokio::time::timeout(crate::MEDIA_OP_BUDGET, m.set_loop(LoopMode::Track)).await;
        assert!(
            result.is_ok(),
            "set_loop must finish inside MEDIA_OP_BUDGET"
        );
        let error = result.unwrap().unwrap_err().to_string();
        assert!(error.contains("rolled back"), "{error}");
        assert!(!error.contains("rollback failed"), "{error}");
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                "status".to_string(),
                "repeat 1".to_string(),
                "status".to_string(),
                "repeat 0".to_string(),
            ]
        );
    }

    #[test]
    fn loop_stage_budgets_fit_inside_the_op_budget() {
        assert!(LOOP_STAGE_BUDGET > Duration::ZERO);
        assert!(LOOP_STAGE_BUDGET * 2 < crate::MEDIA_OP_BUDGET);
    }
}
