//! Reverse host→sandbox tunnel: the pure, transport-agnostic multiplexing
//! protocol.
//!
//! `[forward]` exposes a *sandbox* service to the *host* (the host binds a port
//! and bridges into the container over `exec` stdio). The **reverse** — a process
//! *inside* a remote sandbox (a sprite VM that can't reach host loopback) reaching
//! a *host* service (the local `tgproxy`, a host `localhost` DB/API, a host-bound
//! MCP server) — needs the opposite: a forwarder agent in the sandbox listens on a
//! loopback port and multiplexes every accepted connection over the **single**
//! host-initiated exec byte stream back to the host, which demuxes and dials the
//! real target.
//!
//! This module is that wire protocol — pure, no I/O — so the framing + demux
//! routing is exhaustively unit-tested with in-memory mocks; the host/sandbox
//! sides just pump bytes through [`FrameDecoder`] / [`encode`]. One persistent
//! stream carries many concurrent connections, each keyed by a `u32` id.

/// A multiplexed tunnel frame. `id` keys a logical connection over the shared
/// stream; the host assigns ids when it dials, the sandbox echoes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// A new connection was accepted (sandbox→host) / should be dialed (host).
    Open(u32),
    /// Payload bytes for connection `id`, in either direction.
    Data(u32, Vec<u8>),
    /// Connection `id` closed (EOF / error) in the sending direction.
    Close(u32),
}

const T_OPEN: u8 = 1;
const T_DATA: u8 = 2;
const T_CLOSE: u8 = 3;

/// Max payload per `Data` frame the decoder will accept — a sanity bound so a
/// corrupt/garbage length can't trigger a huge allocation. Senders chunk to this.
pub const MAX_FRAME_PAYLOAD: usize = 1 << 20; // 1 MiB

/// The fixed marker the SANDBOX endpoint writes as the very FIRST bytes of the mux
/// stream, before any frame. The transport carrying the stream (a provider `exec`
/// stdout) can prepend a one-time preamble the framing protocol never produced —
/// a runtime banner/MOTD, a status line, a login-shell echo — which would
/// otherwise be read as a bogus frame header and desync the decoder for good
/// (a huge `len` → `PayloadTooLarge`). The host discards everything up to and
/// including this marker before decoding, so any such preamble is skipped. Eight
/// distinctive bytes (NUL-led + a non-frame type byte) make an accidental match in
/// real preamble text vanishingly unlikely.
pub const SYNC_MAGIC: &[u8] = b"\x00tgREV\x01\n";

/// Longest preamble (bytes before [`SYNC_MAGIC`]) or mid-stream garbage the
/// decoder will skip before giving up and treating the stream as fatally corrupt.
/// Generous vs any real banner, bounded so a stream that never syncs can't spin or
/// grow without limit.
pub const MAX_RESYNC_SKIP: usize = 64 * 1024;

/// Outcome of [`FrameDecoder::sync_to`] — skipping a startup preamble.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOutcome {
    /// The marker was found; `skipped` preamble bytes were discarded. `preview` is
    /// the leading (truncated) bytes of that preamble, for diagnostics.
    Synced { skipped: usize, preview: Vec<u8> },
    /// The marker has not arrived yet — feed more bytes and call again.
    NeedMore,
    /// No marker was found within the accepted `max_skip` bound — treat as fatal.
    Overflow,
}

/// First index of `needle` within `hay`, or `None`. Small linear scan — the
/// buffers here are a few KiB at most (a preamble + one frame).
fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Bytes to keep as a bounded preview of skipped/garbage data in logs.
const PREVIEW_LEN: usize = 48;

/// Wire layout: `[type:u8][id:u32 BE][len:u32 BE][payload:len]`. `Open`/`Close`
/// carry `len = 0`.
pub fn encode(frame: &Frame) -> Vec<u8> {
    let (t, id, payload): (u8, u32, &[u8]) = match frame {
        Frame::Open(id) => (T_OPEN, *id, &[]),
        Frame::Close(id) => (T_CLOSE, *id, &[]),
        Frame::Data(id, d) => (T_DATA, *id, d),
    };
    let mut out = Vec::with_capacity(9 + payload.len());
    out.push(t);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Split `data` into one or more `Data` frames no larger than [`MAX_FRAME_PAYLOAD`]
/// and return the concatenated wire bytes. Empty input yields no frames.
pub fn encode_data_chunked(id: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in data.chunks(MAX_FRAME_PAYLOAD) {
        out.extend_from_slice(&encode(&Frame::Data(id, chunk.to_vec())));
    }
    out
}

/// Streaming frame decoder: feed arbitrary byte chunks (as they arrive off the
/// exec stream, split at any boundary) and drain whole [`Frame`]s. Holds a buffer
/// of the partial trailing frame between calls.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    /// Start of the undecoded bytes in `buf`. Decoding advances this cursor
    /// instead of shifting the buffer per frame; the consumed prefix is
    /// dropped once, on the next `push` (or before a sync/resync scan).
    head: usize,
    #[cfg(test)]
    resync_bytes_shifted: usize,
    #[cfg(test)]
    compact_bytes_shifted: usize,
}

/// Why the decoder rejected the stream — a protocol violation the caller should
/// treat as fatal (tear the tunnel down) rather than skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    UnknownType(u8),
    PayloadTooLarge(usize),
    InvalidControlFrameLength(usize),
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append freshly-read bytes. Pair with [`next_frame`](Self::next_frame) to drain.
    pub fn push(&mut self, bytes: &[u8]) {
        self.compact();
        self.buf.extend_from_slice(bytes);
    }

    /// Drop the already-decoded prefix in one move (or none when everything
    /// was consumed), so `buf` starts at the undecoded bytes again.
    fn compact(&mut self) {
        if self.head == 0 {
            return;
        }
        if self.head >= self.buf.len() {
            self.buf.clear();
        } else {
            #[cfg(test)]
            {
                self.compact_bytes_shifted += self.buf.len() - self.head;
            }
            self.buf.drain(..self.head);
        }
        self.head = 0;
    }

    /// Pop the next complete frame, or `Ok(None)` if more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, DecodeError> {
        let buf = &self.buf[self.head..];
        if buf.len() < 9 {
            return Ok(None);
        }
        let t = buf[0];
        // Reject an unknown type before trusting its length: consuming a bogus
        // header's "payload" would swallow the real frames behind it (and wait
        // for bytes that may never come) before `resync` gets a chance.
        if !matches!(t, T_OPEN | T_DATA | T_CLOSE) {
            return Err(DecodeError::UnknownType(t));
        }
        let id = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
        let len = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]) as usize;
        if len > MAX_FRAME_PAYLOAD {
            return Err(DecodeError::PayloadTooLarge(len));
        }
        if matches!(t, T_OPEN | T_CLOSE) && len != 0 {
            return Err(DecodeError::InvalidControlFrameLength(len));
        }
        let total = 9 + len;
        if buf.len() < total {
            return Ok(None); // payload not fully arrived yet
        }
        let frame = match t {
            T_OPEN => Frame::Open(id),
            T_CLOSE => Frame::Close(id),
            _ => Frame::Data(id, buf[9..total].to_vec()),
        };
        // Consume the frame by advancing the cursor: draining the front of
        // the buffer here would shift every byte behind it once per frame,
        // quadratic over a read that carries many small frames.
        self.head += total;
        if self.head == self.buf.len() {
            self.buf.clear();
            self.head = 0;
        }
        Ok(Some(frame))
    }

    /// Drain all currently-complete frames.
    pub fn drain(&mut self) -> Result<Vec<Frame>, DecodeError> {
        let mut out = Vec::new();
        while let Some(f) = self.next_frame()? {
            out.push(f);
        }
        Ok(out)
    }

    /// Bytes buffered but not yet a complete frame (for tests / backpressure).
    pub fn pending(&self) -> usize {
        self.buf.len() - self.head
    }

    /// Skip a startup preamble: discard buffered bytes up to and including the
    /// first occurrence of `marker`. Call after each `push` until it returns
    /// [`SyncOutcome::Synced`] (then decode frames normally). Bounds the scan at
    /// `max_skip` so a stream that never carries the marker fails fast instead of
    /// buffering forever. See [`SYNC_MAGIC`].
    pub fn sync_to(&mut self, marker: &[u8], max_skip: usize) -> SyncOutcome {
        self.compact();
        match find_subslice(&self.buf, marker) {
            Some(pos) if pos <= max_skip => {
                let preview: Vec<u8> = self.buf[..pos.min(PREVIEW_LEN)].to_vec();
                self.buf.drain(..pos + marker.len());
                SyncOutcome::Synced {
                    skipped: pos,
                    preview,
                }
            }
            // The marker arrived past the accepted preamble bound: treat it
            // the same as never syncing so a contaminated stream cannot
            // exceed `max_skip` just by carrying a late marker.
            Some(_) => SyncOutcome::Overflow,
            // Not yet — but if we've buffered well past the bound (and could still
            // hold a partial marker at the tail), give up.
            None if self.buf.len() > max_skip.saturating_add(marker.len()) => SyncOutcome::Overflow,
            None => SyncOutcome::NeedMore,
        }
    }

    /// Attempt to re-align after a mid-stream [`DecodeError`]: drop leading bytes
    /// (up to `max_skip`) until the head of the buffer is a plausible frame header
    /// (known type + `len <= MAX_FRAME_PAYLOAD`) or more bytes are needed. It scans
    /// offsets first, then drains the skipped prefix once. Returns
    /// `Some((dropped, preview))` on re-alignment (resume decoding), or `None` if
    /// `max_skip` was exceeded without one (caller treats as fatal).
    /// Defense-in-depth beyond the startup handshake; mirrors the LSP framing's
    /// resync-on-garbage behavior.
    pub fn resync(&mut self, max_skip: usize) -> Option<(usize, Vec<u8>)> {
        self.compact();
        let preview: Vec<u8> = self.buf[..self.buf.len().min(PREVIEW_LEN)].to_vec();
        // Scan for the first plausible offset, then drain once: dropping a
        // byte at a time memmoves the whole buffer per byte, which is
        // quadratic over a large pushed read.
        let limit = max_skip.min(self.buf.len());
        match (0..=limit).find(|&off| plausible_header(&self.buf[off..])) {
            Some(dropped) => {
                self.discard_resync_prefix(dropped);
                Some((dropped, preview))
            }
            None => {
                self.discard_resync_prefix(limit);
                None
            }
        }
    }

    fn discard_resync_prefix(&mut self, count: usize) {
        #[cfg(test)]
        if count > 0 {
            self.resync_bytes_shifted += self.buf.len() - count;
        }
        self.buf.drain(..count);
    }
}

/// Whether `head` could begin a valid frame: fewer than 9 bytes (need more —
/// inconclusive but not garbage) or a known type byte with an in-bound length.
/// Used only by [`FrameDecoder::resync`] to decide where to stop dropping.
fn plausible_header(head: &[u8]) -> bool {
    if head.len() < 9 {
        return true;
    }
    let known = matches!(head[0], T_OPEN | T_DATA | T_CLOSE);
    let len = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) as usize;
    // Open and Close carry no payload, so a non-zero length is not a header.
    known && len <= MAX_FRAME_PAYLOAD && (!matches!(head[0], T_OPEN | T_CLOSE) || len == 0)
}

/// Parse a reverse-forward spec into `(sandbox_port, host_target)` — i.e. "bind
/// this loopback port inside the sandbox; forward it to this host target". Forms:
/// - `"5432"`            → `(5432, "127.0.0.1:5432")` (same port both sides)
/// - `"8080:5432"`       → `(8080, "127.0.0.1:5432")` (host loopback port)
/// - `"8080:db.lan:5432"`→ `(8080, "db.lan:5432")` (explicit host:port)
///
/// `None` on a malformed/empty spec, including port `0` on either side, an
/// invalid explicit host, or a target port that is not a valid `u16`. Explicit
/// hosts are DNS names, IPv4 literals, or bracketed IPv6 literals; parsing does
/// not resolve DNS. Used for `[sandbox.home] reverse_forwards` (host DB/API +
/// host-bound MCP servers reachable from the sandbox).
pub fn parse_reverse_forward(spec: &str) -> Option<(u16, String)> {
    let s = spec.trim();
    if s.is_empty() {
        return None;
    }
    let port = |p: &str| p.trim().parse::<u16>().ok().filter(|p| *p != 0);
    match s.split_once(':') {
        None => {
            let p = port(s)?;
            Some((p, format!("127.0.0.1:{p}")))
        }
        Some((sp, rest)) => {
            let sandbox_port = port(sp)?;
            let rest = rest.trim();
            let host = match rest.rsplit_once(':') {
                Some((h, hp)) => {
                    let h = h.trim();
                    if !valid_target_host(h) {
                        return None;
                    }
                    format!("{h}:{}", port(hp)?)
                }
                None => format!("127.0.0.1:{}", port(rest)?),
            };
            Some((sandbox_port, host))
        }
    }
}

fn valid_target_host(host: &str) -> bool {
    if let Some(ipv6) = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
    {
        return ipv6.parse::<std::net::Ipv6Addr>().is_ok();
    }
    if host.is_empty() || host.chars().any(|ch| matches!(ch, '[' | ']' | ':')) {
        return false;
    }
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    let hostname = host.strip_suffix('.').unwrap_or(host);
    hostname.len() <= 253
        && !hostname.is_empty()
        && hostname.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_reverse_forward_forms() {
        assert_eq!(
            parse_reverse_forward("5432"),
            Some((5432, "127.0.0.1:5432".into()))
        );
        assert_eq!(
            parse_reverse_forward("8080:5432"),
            Some((8080, "127.0.0.1:5432".into()))
        );
        assert_eq!(
            parse_reverse_forward("8080:db.lan:5432"),
            Some((8080, "db.lan:5432".into()))
        );
        assert_eq!(
            parse_reverse_forward("  3000 "),
            Some((3000, "127.0.0.1:3000".into()))
        );
        assert_eq!(parse_reverse_forward(""), None);
        assert_eq!(parse_reverse_forward("notaport"), None);
        assert_eq!(parse_reverse_forward("99999"), None); // > u16
    }

    fn roundtrip(f: Frame) {
        let mut d = FrameDecoder::new();
        d.push(&encode(&f));
        assert_eq!(d.next_frame().unwrap(), Some(f));
        assert_eq!(d.next_frame().unwrap(), None);
        assert_eq!(d.pending(), 0);
    }

    #[test]
    fn roundtrips_each_frame_kind() {
        roundtrip(Frame::Open(0));
        roundtrip(Frame::Open(4_000_000_000));
        roundtrip(Frame::Close(7));
        roundtrip(Frame::Data(3, b"hello".to_vec()));
        roundtrip(Frame::Data(1, vec![])); // empty data frame is valid
    }

    #[test]
    fn decodes_multiple_concatenated_frames_in_order() {
        let mut wire = Vec::new();
        wire.extend(encode(&Frame::Open(1)));
        wire.extend(encode(&Frame::Data(1, b"ab".to_vec())));
        wire.extend(encode(&Frame::Data(2, b"xy".to_vec())));
        wire.extend(encode(&Frame::Close(1)));
        let mut d = FrameDecoder::new();
        d.push(&wire);
        assert_eq!(
            d.drain().unwrap(),
            vec![
                Frame::Open(1),
                Frame::Data(1, b"ab".to_vec()),
                Frame::Data(2, b"xy".to_vec()),
                Frame::Close(1),
            ]
        );
    }

    #[test]
    fn reassembles_frames_split_across_arbitrary_chunk_boundaries() {
        let wire = {
            let mut w = Vec::new();
            w.extend(encode(&Frame::Open(9)));
            w.extend(encode(&Frame::Data(9, b"streamed-payload".to_vec())));
            w
        };
        // Feed one byte at a time — the decoder must hold partials and only yield
        // whole frames.
        let mut d = FrameDecoder::new();
        let mut got = Vec::new();
        for b in &wire {
            d.push(&[*b]);
            while let Some(f) = d.next_frame().unwrap() {
                got.push(f);
            }
        }
        assert_eq!(
            got,
            vec![Frame::Open(9), Frame::Data(9, b"streamed-payload".to_vec())]
        );
    }

    #[test]
    fn partial_header_yields_none_without_consuming() {
        let mut d = FrameDecoder::new();
        d.push(&[T_DATA, 0, 0]); // only 3 of 9 header bytes
        assert_eq!(d.next_frame().unwrap(), None);
        assert_eq!(d.pending(), 3, "partial header is retained");
    }

    #[test]
    fn chunked_data_respects_max_payload() {
        let big = vec![0xABu8; MAX_FRAME_PAYLOAD * 2 + 5];
        let wire = encode_data_chunked(42, &big);
        let mut d = FrameDecoder::new();
        d.push(&wire);
        let frames = d.drain().unwrap();
        assert_eq!(frames.len(), 3, "2 full + 1 remainder chunk");
        // Reassembled payload matches and never exceeds the per-frame bound.
        let mut reassembled = Vec::new();
        for f in frames {
            match f {
                Frame::Data(id, d) => {
                    assert_eq!(id, 42);
                    assert!(d.len() <= MAX_FRAME_PAYLOAD);
                    reassembled.extend(d);
                }
                _ => panic!("expected data frames"),
            }
        }
        assert_eq!(reassembled, big);
    }

    #[test]
    fn rejects_unknown_type_and_oversized_length() {
        let mut d = FrameDecoder::new();
        d.push(&[9u8, 0, 0, 0, 1, 0, 0, 0, 0]); // type 9, len 0
        assert_eq!(d.next_frame(), Err(DecodeError::UnknownType(9)));

        let mut d2 = FrameDecoder::new();
        let huge = (MAX_FRAME_PAYLOAD as u32 + 1).to_be_bytes();
        d2.push(&[T_DATA, 0, 0, 0, 1, huge[0], huge[1], huge[2], huge[3]]);
        assert_eq!(
            d2.next_frame(),
            Err(DecodeError::PayloadTooLarge(MAX_FRAME_PAYLOAD + 1))
        );
    }

    #[test]
    fn rejects_payload_on_open_and_close_frames() {
        for tag in [T_OPEN, T_CLOSE] {
            let mut d = FrameDecoder::new();
            d.push(&[tag, 0, 0, 0, 1, 0, 0, 0, 1, b'x']);
            assert_eq!(
                d.next_frame(),
                Err(DecodeError::InvalidControlFrameLength(1))
            );
            assert!(!plausible_header(&d.buf[d.head..]));
        }
    }

    #[test]
    fn empty_input_is_none() {
        let mut d = FrameDecoder::new();
        assert_eq!(d.next_frame().unwrap(), None);
        assert!(d.drain().unwrap().is_empty());
    }

    #[test]
    fn sync_to_skips_startup_preamble_then_decodes() {
        // A runtime banner precedes the magic + a real frame.
        let mut wire = b"Welcome to sprite-vm 1.2\r\n$ ".to_vec();
        wire.extend_from_slice(SYNC_MAGIC);
        wire.extend(encode(&Frame::Open(7)));
        let mut d = FrameDecoder::new();
        d.push(&wire);
        match d.sync_to(SYNC_MAGIC, MAX_RESYNC_SKIP) {
            SyncOutcome::Synced { skipped, preview } => {
                assert_eq!(skipped, 28, "the banner bytes before the marker");
                assert!(preview.starts_with(b"Welcome"));
            }
            other => panic!("expected Synced, got {other:?}"),
        }
        // After syncing, the real frame decodes cleanly.
        assert_eq!(d.next_frame().unwrap(), Some(Frame::Open(7)));
    }

    #[test]
    fn sync_to_needs_more_until_marker_arrives() {
        let mut d = FrameDecoder::new();
        d.push(b"partial-banner-no-marker-yet");
        assert_eq!(
            d.sync_to(SYNC_MAGIC, MAX_RESYNC_SKIP),
            SyncOutcome::NeedMore
        );
        // Marker split across a later push still syncs.
        d.push(SYNC_MAGIC);
        assert!(matches!(
            d.sync_to(SYNC_MAGIC, MAX_RESYNC_SKIP),
            SyncOutcome::Synced { .. }
        ));
    }

    #[test]
    fn sync_to_overflows_past_the_bound() {
        let mut d = FrameDecoder::new();
        d.push(&[b'x'; 64]);
        assert_eq!(d.sync_to(SYNC_MAGIC, 32), SyncOutcome::Overflow);
    }

    #[test]
    fn sync_to_rejects_a_marker_past_the_bound() {
        // A late marker must not let the accepted preamble exceed max_skip.
        let mut d = FrameDecoder::new();
        d.push(&[b'x'; 64]);
        d.push(SYNC_MAGIC);
        assert_eq!(d.sync_to(SYNC_MAGIC, 32), SyncOutcome::Overflow);
        // A marker starting exactly at the bound is still accepted.
        let mut d = FrameDecoder::new();
        d.push(&[b'x'; 32]);
        d.push(SYNC_MAGIC);
        assert!(matches!(
            d.sync_to(SYNC_MAGIC, 32),
            SyncOutcome::Synced { skipped: 32, .. }
        ));
    }

    #[test]
    fn sync_to_saturates_the_bound_without_overflowing() {
        // `max_skip + marker.len()` overflowed for `usize::MAX`; the saturated
        // bound must keep a marker-free partial buffer waiting for more bytes.
        let mut d = FrameDecoder::new();
        d.push(&[b'x'; 64]);
        assert_eq!(d.sync_to(SYNC_MAGIC, usize::MAX), SyncOutcome::NeedMore);
    }

    #[test]
    fn resync_realigns_after_midstream_garbage() {
        // Garbage bytes, then a valid frame. next_frame errors on the garbage;
        // resync drops bytes until the real frame's header is at the head.
        let good = encode(&Frame::Data(3, b"payload".to_vec()));
        let mut wire = vec![0x74u8, 0x63, 0x0A, 0x2C, 0xFF]; // "tc\n," + junk
        wire.extend_from_slice(&good);
        let mut d = FrameDecoder::new();
        d.push(&wire);
        // First decode hits the garbage as a bogus header.
        assert!(d.next_frame().is_err());
        let (dropped, _preview) = d.resync(MAX_RESYNC_SKIP).expect("should realign");
        assert_eq!(dropped, 5, "dropped the 5 junk bytes");
        assert_eq!(
            d.next_frame().unwrap(),
            Some(Frame::Data(3, b"payload".to_vec()))
        );
    }

    #[test]
    fn resync_drops_exactly_up_to_the_bound() {
        // Plausible header exactly at `max_skip`: realigns (the old loop
        // checked before giving up at each offset, including the last).
        let good = encode(&Frame::Data(3, b"x".to_vec()));
        let mut wire = vec![0xFFu8; 64];
        wire.extend_from_slice(&good);
        let mut d = FrameDecoder::new();
        d.push(&wire);
        assert_eq!(d.resync(64).map(|(n, _)| n), Some(64));
        assert_eq!(d.next_frame().unwrap(), Some(Frame::Data(3, b"x".to_vec())));
        // A short garbage buffer keeps its final 8 bytes: they may be a
        // partial header completed by the next push.
        let mut d = FrameDecoder::new();
        d.push(&[0xFFu8; 20]);
        assert_eq!(d.resync(64).map(|(n, _)| n), Some(12));
    }

    #[test]
    fn resync_over_a_large_buffer_is_linear() {
        // Regression: dropping one byte at a time shifted the frame bytes once
        // per garbage byte. One prefix drain shifts the remaining bytes once.
        let mut wire = vec![0xFFu8; MAX_RESYNC_SKIP - 1];
        let frame = encode(&Frame::Data(1, vec![0u8; MAX_FRAME_PAYLOAD]));
        for _ in 0..4 {
            wire.extend_from_slice(&frame);
        }
        let mut d = FrameDecoder::new();
        d.push(&wire);
        let (dropped, _) = d.resync(MAX_RESYNC_SKIP).expect("should realign");
        assert_eq!(dropped, MAX_RESYNC_SKIP - 1);
        assert_eq!(d.resync_bytes_shifted, wire.len() - dropped);
        assert!(matches!(d.next_frame(), Ok(Some(Frame::Data(1, _)))));
    }

    #[test]
    fn draining_many_small_frames_does_not_shift_the_buffer_per_frame() {
        // Regression: each decoded frame drained the front of the buffer,
        // moving every byte behind it — quadratic over one read carrying
        // thousands of small frames. The cursor moves the bytes at most once.
        const FRAMES: u32 = 4_000;
        let mut wire = Vec::new();
        for id in 0..FRAMES {
            wire.extend(encode(&Frame::Open(id)));
            wire.extend(encode(&Frame::Data(id, b"xy".to_vec())));
        }
        // A trailing partial frame stays buffered across the next push.
        let tail = encode(&Frame::Close(7));
        wire.extend_from_slice(&tail[..4]);
        let mut d = FrameDecoder::new();
        d.push(&wire);
        let frames = d.drain().unwrap();
        assert_eq!(frames.len(), 2 * FRAMES as usize);
        assert_eq!(frames[1], Frame::Data(0, b"xy".to_vec()));
        assert_eq!(d.pending(), 4, "only the partial header is pending");
        assert_eq!(d.compact_bytes_shifted, 0, "no per-frame shifting");
        d.push(&tail[4..]);
        assert!(
            d.compact_bytes_shifted <= tail.len(),
            "the consumed prefix is dropped in one move: {}",
            d.compact_bytes_shifted
        );
        assert_eq!(d.drain().unwrap(), vec![Frame::Close(7)]);
        assert_eq!(d.pending(), 0);
    }

    #[test]
    fn decode_error_after_consumed_frames_still_resyncs() {
        // The cursor must be honoured by error paths: a garbage header after
        // already-decoded frames resyncs onto the real frame behind it.
        let mut wire = encode(&Frame::Open(1));
        wire.extend_from_slice(b"junk");
        wire.extend(encode(&Frame::Close(1)));
        let mut d = FrameDecoder::new();
        d.push(&wire);
        assert_eq!(d.next_frame(), Ok(Some(Frame::Open(1))));
        assert_eq!(d.next_frame(), Err(DecodeError::UnknownType(b'j')));
        assert_eq!(d.pending(), wire.len() - 9);
        let (dropped, preview) = d.resync(MAX_RESYNC_SKIP).expect("realigns");
        assert_eq!(dropped, 4);
        assert!(preview.starts_with(b"junk"));
        assert_eq!(d.drain().unwrap(), vec![Frame::Close(1)]);
    }

    #[test]
    fn unknown_type_does_not_swallow_the_following_frame() {
        // Four junk bytes ahead of a real Open(1): the bogus header's `len`
        // field reads 1 out of the Open frame. The error must not consume
        // anything, so resync can realign onto the real frame.
        let mut wire = b"abcd".to_vec();
        wire.extend(encode(&Frame::Open(1)));
        wire.extend(encode(&Frame::Close(1)));
        let mut d = FrameDecoder::new();
        d.push(&wire);
        assert_eq!(d.next_frame(), Err(DecodeError::UnknownType(b'a')));
        assert_eq!(d.pending(), wire.len(), "the error consumed nothing");
        let (dropped, _) = d.resync(MAX_RESYNC_SKIP).expect("realigns");
        assert_eq!(dropped, 4);
        assert_eq!(d.drain().unwrap(), vec![Frame::Open(1), Frame::Close(1)]);
    }

    #[test]
    fn resync_does_not_misread_control_frame_id_as_a_header() {
        let mut wire = vec![9, 1, 0, 0, 0, 0, 0, 0, 0];
        wire.extend(encode(&Frame::Open(42)));
        wire.extend(encode(&Frame::Close(42)));
        let mut d = FrameDecoder::new();
        d.push(&wire);
        assert_eq!(d.next_frame(), Err(DecodeError::UnknownType(9)));
        let (dropped, _) = d.resync(MAX_RESYNC_SKIP).expect("realigns");
        assert_eq!(dropped, 9, "rejects the false Open header at byte one");
        assert_eq!(d.drain().unwrap(), vec![Frame::Open(42), Frame::Close(42)]);
    }

    #[test]
    fn unknown_type_errors_without_waiting_for_its_payload() {
        // A garbage header claiming a 1000-byte payload must be rejected now,
        // not after the stream delivers 1000 more bytes.
        let mut d = FrameDecoder::new();
        d.push(&[0x7Fu8, 0, 0, 0, 1, 0, 0, 0x03, 0xE8]);
        assert_eq!(d.next_frame(), Err(DecodeError::UnknownType(0x7F)));
    }

    #[test]
    fn parse_reverse_forward_rejects_malformed_targets() {
        assert_eq!(parse_reverse_forward("8080:db.lan:"), None);
        assert_eq!(parse_reverse_forward("8080::5432"), None);
        assert_eq!(parse_reverse_forward("8080:db.lan:http"), None);
        assert_eq!(parse_reverse_forward("8080:db.lan:99999"), None);
        assert_eq!(parse_reverse_forward("8080:db.lan:extra:5432"), None);
        assert_eq!(parse_reverse_forward("8080:[::1:5432"), None);
        assert_eq!(parse_reverse_forward("8080:[::gg]:5432"), None);
        assert_eq!(parse_reverse_forward("8080:::1:5432"), None);
        assert_eq!(parse_reverse_forward("8080:db..lan:5432"), None);
        assert_eq!(parse_reverse_forward("0"), None);
        assert_eq!(parse_reverse_forward("0:5432"), None);
        assert_eq!(parse_reverse_forward("8080:0"), None);
        assert_eq!(parse_reverse_forward("8080:db.lan:0"), None);
        assert_eq!(
            parse_reverse_forward("8080:[::1]:5432"),
            Some((8080, "[::1]:5432".into()))
        );
        assert_eq!(
            parse_reverse_forward("8080: db.lan:5432 "),
            Some((8080, "db.lan:5432".into()))
        );
    }

    #[test]
    fn resync_gives_up_past_the_bound() {
        let mut d = FrameDecoder::new();
        // A long run of bytes that never forms a plausible header (type 0xFF).
        d.push(&[0xFFu8; 200]);
        assert!(d.next_frame().is_err());
        assert_eq!(d.resync(64), None, "exceeds max_skip without realigning");
    }
}
