//! The pure wire protocol for the iroh call-home reach — the framing a sandbox
//! agent and the compositor exchange over an iroh QUIC bi-stream.
//!
//! Split like [`crate::revtunnel`]: this module is **pure** (no iroh, no tokio, no
//! I/O) so the framing round-trips are exhaustively unit-tested; the async pumps
//! that feed bytes through it live in `thegn-svc::iroh` (home side) and the
//! `thegn-agent` binary (sandbox side).
//!
//! One iroh bi-stream carries exactly one logical channel (QUIC multiplexes
//! streams natively, so there is no per-connection id like `revtunnel` needs):
//! - the **handshake** stream: the agent opens it and sends [`Wire::Hello`] to
//!   authenticate itself to the compositor.
//! - one **exec** stream per shell: the compositor opens it and sends
//!   [`Wire::Exec`], then streams [`Wire::Stdin`]/[`Wire::Resize`]/[`Wire::Close`]
//!   toward the agent while the agent streams [`Wire::Stdout`]/[`Wire::Exit`] back.
//!
//! Wire layout per frame: `[tag:u8][len:u32 BE][payload:len]`. Byte-heavy frames
//! (`Stdin`/`Stdout`) carry their payload raw (no base64/JSON-array bloat); the
//! two structured frames (`Hello`, `Exec`) carry compact JSON.

use serde::{Deserialize, Serialize};

/// The ALPN both sides negotiate for the call-home reach. Bumped if the framing
/// ever changes incompatibly.
pub const ALPN: &[u8] = b"thegn/agent/1";

/// Env var injected into a sandbox with the compositor's stable home EndpointId
/// (the tg-agent's dial target). Named under the `THEGN_*` family so it clears
/// the host env allowlist and is NOT a `*_TOKEN`-suffixed credential (which the
/// bundle firewall drops).
pub const HOME_NODE_ENV: &str = "THEGN_HOME_NODE";
/// Env var injected with this sandbox's minted, short-lived auth token. Uses
/// `_AUTH` (not `_TOKEN`) deliberately to dodge the credential-key drop.
pub const SANDBOX_AUTH_ENV: &str = "THEGN_SANDBOX_AUTH";
/// Env var naming which sandbox the agent serves (the home registry key).
pub const SANDBOX_ID_ENV: &str = "THEGN_SANDBOX_ID";

/// Max payload of a single frame (1 MiB), matching [`crate::revtunnel`].
pub const MAX_WIRE_PAYLOAD: usize = 1 << 20;

const T_HELLO: u8 = 0;
const T_EXEC: u8 = 1;
const T_STDIN: u8 = 2;
const T_RESIZE: u8 = 3;
const T_CLOSE: u8 = 4;
const T_STDOUT: u8 = 5;
const T_EXIT: u8 = 6;

/// The agent's opening handshake: proves which sandbox is calling home. Its
/// `Debug` masks the token, so a logged frame never carries the credential.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// The per-sandbox auth token minted by the compositor at provision time.
    pub token: String,
    /// The sandbox id this agent serves (the compositor keys its connection
    /// registry on this).
    pub sandbox: String,
}

impl std::fmt::Debug for Hello {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hello")
            .field("token", &crate::redact::PLACEHOLDER)
            .field("sandbox", &self.sandbox)
            .finish()
    }
}

/// What the compositor asks the agent to run on an exec stream (mirrors the
/// transport-blind `ExecSpec` the pane machinery already consumes). Its `Debug`
/// prints only the argument count and environment variable names, since
/// credential grants travel in argv and env values.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecReq {
    /// Command + args (e.g. the login shell).
    pub argv: Vec<String>,
    /// Allocate a PTY (interactive panes always do).
    pub tty: bool,
    pub cols: u16,
    pub rows: u16,
    /// Extra environment as `(KEY, VALUE)` pairs.
    pub env: Vec<(String, String)>,
    /// Working directory inside the sandbox; `None` ⇒ the sandbox default.
    pub cwd: Option<String>,
}

impl std::fmt::Debug for ExecReq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env_keys: Vec<&str> = self.env.iter().map(|(key, _)| key.as_str()).collect();
        f.debug_struct("ExecReq")
            .field("argv_len", &self.argv.len())
            .field("tty", &self.tty)
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .field("env_keys", &env_keys)
            .field("cwd", &self.cwd)
            .finish()
    }
}

/// One decoded frame. Direction is by convention (see the module doc): `Hello`,
/// `Stdin`, `Resize`, `Close`, and `Exec` flow compositor↔agent per channel role;
/// `Stdout`/`Exit` flow agent→compositor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wire {
    Hello(Hello),
    Exec(ExecReq),
    Stdin(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Close,
    Stdout(Vec<u8>),
    Exit(i32),
}

/// Serialize a frame to its wire bytes.
///
/// A `Stdin`/`Stdout` payload larger than [`MAX_WIRE_PAYLOAD`] is split into
/// several frames of the same kind (the byte stream is unchanged), since the
/// peer's [`WireDecoder`] rejects an oversized frame as fatal. Any other frame
/// over the limit fails with [`WireError::PayloadTooLarge`] and must never be
/// sent: structured frames can hit this (an [`ExecReq`] with a huge argv/env).
pub fn encode(w: &Wire) -> Result<Vec<u8>, WireError> {
    match w {
        Wire::Stdin(b) | Wire::Stdout(b) if b.len() > MAX_WIRE_PAYLOAD => {
            let tag = if matches!(w, Wire::Stdin(_)) {
                T_STDIN
            } else {
                T_STDOUT
            };
            let mut out = Vec::with_capacity(b.len() + 5 * b.len().div_ceil(MAX_WIRE_PAYLOAD));
            for chunk in b.chunks(MAX_WIRE_PAYLOAD) {
                push_frame(&mut out, tag, chunk);
            }
            return Ok(out);
        }
        _ => {}
    }
    let (tag, payload): (u8, Vec<u8>) = match w {
        // JSON of these structs (strings, ints, bools) cannot fail to serialize.
        Wire::Hello(h) => (T_HELLO, serde_json::to_vec(h).expect("hello json")),
        Wire::Exec(r) => (T_EXEC, serde_json::to_vec(r).expect("exec req json")),
        Wire::Stdin(b) => (T_STDIN, b.clone()),
        Wire::Resize { cols, rows } => {
            let mut v = Vec::with_capacity(4);
            v.extend_from_slice(&cols.to_be_bytes());
            v.extend_from_slice(&rows.to_be_bytes());
            (T_RESIZE, v)
        }
        Wire::Close => (T_CLOSE, Vec::new()),
        Wire::Stdout(b) => (T_STDOUT, b.clone()),
        Wire::Exit(c) => (T_EXIT, c.to_be_bytes().to_vec()),
    };
    if payload.len() > MAX_WIRE_PAYLOAD {
        return Err(WireError::PayloadTooLarge(payload.len()));
    }
    let mut out = Vec::with_capacity(5 + payload.len());
    push_frame(&mut out, tag, &payload);
    Ok(out)
}

fn push_frame(out: &mut Vec<u8>, tag: u8, payload: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
}

/// Split raw output into `Stdout` frames no larger than [`MAX_WIRE_PAYLOAD`].
pub fn encode_stdout_chunked(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in data.chunks(MAX_WIRE_PAYLOAD) {
        out.extend_from_slice(
            &encode(&Wire::Stdout(chunk.to_vec())).expect("stdout chunk fits MAX_WIRE_PAYLOAD"),
        );
    }
    out
}

/// Why the decoder rejected the stream — a protocol violation the caller should
/// treat as fatal (tear the connection down).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    UnknownTag(u8),
    PayloadTooLarge(usize),
    /// A structured frame's payload didn't parse (bad JSON, or a fixed-width
    /// frame with the wrong length). Carries the offending tag.
    BadPayload(u8),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WireError::UnknownTag(t) => write!(f, "unknown wire tag {t}"),
            WireError::PayloadTooLarge(n) => write!(f, "wire payload too large: {n}"),
            WireError::BadPayload(t) => write!(f, "malformed wire payload for tag {t}"),
        }
    }
}

impl std::error::Error for WireError {}

/// Streaming frame decoder: feed arbitrary byte chunks (split at any boundary)
/// and drain whole [`Wire`] frames. Holds the partial trailing frame between calls.
///
/// Consumed frames advance a read offset instead of shifting the buffer, so
/// draining many small frames from one large push stays linear; the consumed
/// prefix is dropped once, on the next [`push`](Self::push).
#[derive(Debug, Default)]
pub struct WireDecoder {
    buf: Vec<u8>,
    /// Start of the first unconsumed byte in `buf`.
    start: usize,
}

impl WireDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append freshly-read bytes. Pair with [`next_frame`](Self::next_frame).
    pub fn push(&mut self, bytes: &[u8]) {
        if self.start > 0 {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// Pop the next complete frame, or `Ok(None)` if more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<Wire>, WireError> {
        let pending = &self.buf[self.start..];
        if pending.len() < 5 {
            return Ok(None);
        }
        let tag = pending[0];
        let len = u32::from_be_bytes([pending[1], pending[2], pending[3], pending[4]]) as usize;
        if len > MAX_WIRE_PAYLOAD {
            return Err(WireError::PayloadTooLarge(len));
        }
        let total = 5 + len;
        if pending.len() < total {
            return Ok(None);
        }
        let payload = pending[5..total].to_vec();
        self.start += total;
        if self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
        let w = match tag {
            T_HELLO => Wire::Hello(
                serde_json::from_slice(&payload).map_err(|_| WireError::BadPayload(T_HELLO))?,
            ),
            T_EXEC => Wire::Exec(
                serde_json::from_slice(&payload).map_err(|_| WireError::BadPayload(T_EXEC))?,
            ),
            T_STDIN => Wire::Stdin(payload),
            T_RESIZE => {
                if payload.len() != 4 {
                    return Err(WireError::BadPayload(T_RESIZE));
                }
                Wire::Resize {
                    cols: u16::from_be_bytes([payload[0], payload[1]]),
                    rows: u16::from_be_bytes([payload[2], payload[3]]),
                }
            }
            T_CLOSE => Wire::Close,
            T_STDOUT => Wire::Stdout(payload),
            T_EXIT => {
                if payload.len() != 4 {
                    return Err(WireError::BadPayload(T_EXIT));
                }
                Wire::Exit(i32::from_be_bytes([
                    payload[0], payload[1], payload[2], payload[3],
                ]))
            }
            other => return Err(WireError::UnknownTag(other)),
        };
        Ok(Some(w))
    }

    /// Drain all currently-complete frames.
    pub fn drain(&mut self) -> Result<Vec<Wire>, WireError> {
        let mut out = Vec::new();
        while let Some(w) = self.next_frame()? {
            out.push(w);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(w: Wire) {
        let bytes = encode(&w).unwrap();
        let mut d = WireDecoder::new();
        d.push(&bytes);
        assert_eq!(d.next_frame().unwrap(), Some(w));
        assert_eq!(d.next_frame().unwrap(), None);
    }

    #[test]
    fn every_variant_round_trips() {
        roundtrip(Wire::Hello(Hello {
            token: "tok-123".into(),
            sandbox: "wt-abc".into(),
        }));
        roundtrip(Wire::Exec(ExecReq {
            argv: vec!["/bin/sh".into(), "-lc".into(), "echo hi".into()],
            tty: true,
            cols: 120,
            rows: 40,
            env: vec![("TERM".into(), "xterm-256color".into())],
            cwd: Some("/work".into()),
        }));
        roundtrip(Wire::Stdin(b"ls -la\n".to_vec()));
        roundtrip(Wire::Resize {
            cols: 200,
            rows: 50,
        });
        roundtrip(Wire::Close);
        roundtrip(Wire::Stdout(vec![0u8, 255, 1, 254, b'\n']));
        roundtrip(Wire::Exit(137));
        roundtrip(Wire::Exit(-1));
    }

    #[test]
    fn debug_output_never_carries_the_token_or_secret_env() {
        let hello = Wire::Hello(Hello {
            token: "tgi_s3cr3t".into(),
            sandbox: "wt-abc".into(),
        });
        let shown = format!("{hello:?}");
        assert!(!shown.contains("tgi_s3cr3t"), "{shown}");
        assert!(shown.contains("wt-abc"), "{shown}");

        let exec = Wire::Exec(ExecReq {
            argv: vec![
                "/bin/sh".into(),
                "-lc".into(),
                "curl -H 'Authorization: Bearer fixture-secret' https://example.invalid".into(),
            ],
            tty: true,
            cols: 80,
            rows: 24,
            env: vec![
                ("GITHUB_TOKEN".into(), "ghp_s3cr3t".into()),
                (
                    "NIX_CONFIG".into(),
                    "access-tokens = github.com=ghp_nix_s3cr3t".into(),
                ),
                ("TERM".into(), "xterm".into()),
            ],
            cwd: Some("/work".into()),
        });
        let shown = format!("{exec:?}");
        assert!(!shown.contains("ghp_s3cr3t"), "{shown}");
        assert!(!shown.contains("ghp_nix_s3cr3t"), "{shown}");
        assert!(!shown.contains("fixture-secret"), "{shown}");
        assert!(!shown.contains("xterm"), "{shown}");
        assert!(shown.contains("TERM"), "{shown}");
        assert!(shown.contains("NIX_CONFIG"), "{shown}");
    }

    #[test]
    fn decodes_across_arbitrary_chunk_boundaries() {
        let mut bytes = encode(&Wire::Stdout(b"hello ".to_vec())).unwrap();
        bytes.extend(encode(&Wire::Exit(0)).unwrap());
        let mut d = WireDecoder::new();
        // Feed one byte at a time — the decoder must buffer partial frames.
        let mut got = Vec::new();
        for b in &bytes {
            d.push(&[*b]);
            while let Some(w) = d.next_frame().unwrap() {
                got.push(w);
            }
        }
        assert_eq!(got, vec![Wire::Stdout(b"hello ".to_vec()), Wire::Exit(0)]);
    }

    #[test]
    fn drain_returns_all_ready_frames() {
        let mut bytes = encode(&Wire::Stdin(b"a".to_vec())).unwrap();
        bytes.extend(encode(&Wire::Stdin(b"b".to_vec())).unwrap());
        bytes.extend(encode(&Wire::Close).unwrap());
        let mut d = WireDecoder::new();
        d.push(&bytes);
        assert_eq!(
            d.drain().unwrap(),
            vec![
                Wire::Stdin(b"a".to_vec()),
                Wire::Stdin(b"b".to_vec()),
                Wire::Close
            ]
        );
    }

    #[test]
    fn consuming_a_frame_does_not_shift_the_unread_bytes() {
        // Shifting the remainder after every frame made a burst of N small
        // frames cost O(N^2) byte moves.
        let mut bytes = Vec::new();
        for _ in 0..3 {
            bytes.extend(encode(&Wire::Close).unwrap());
        }
        let mut d = WireDecoder::new();
        d.push(&bytes);
        assert_eq!(d.next_frame().unwrap(), Some(Wire::Close));
        assert_eq!(d.buf.len(), bytes.len(), "unread bytes were moved");
        assert_eq!(d.start, 5);
        // The consumed prefix is released by the next push, so the buffer
        // never holds more than the unread bytes plus one push.
        d.push(&encode(&Wire::Exit(3)).unwrap());
        assert_eq!(d.start, 0);
        assert_eq!(d.buf.len(), 2 * 5 + 9);
        assert_eq!(
            d.drain().unwrap(),
            vec![Wire::Close, Wire::Close, Wire::Exit(3)]
        );
        assert!(d.buf.is_empty() && d.start == 0);
    }

    #[test]
    fn a_large_burst_of_small_frames_drains_every_frame() {
        // Structural coverage of a 4 MiB burst; linear behavior comes from the
        // offset mechanism asserted by consuming_a_frame_does_not_shift_the_unread_bytes.
        let frame = encode(&Wire::Close).unwrap();
        let count = (4 << 20) / frame.len();
        let bytes = frame.repeat(count);
        let mut d = WireDecoder::new();
        d.push(&bytes);
        let mut seen = 0usize;
        while let Some(w) = d.next_frame().unwrap() {
            assert_eq!(w, Wire::Close);
            seen += 1;
        }
        assert_eq!(seen, count);
        assert!(d.buf.is_empty() && d.start == 0);
    }

    #[test]
    fn errors_after_partial_consumption_read_the_unread_frame() {
        let mut bytes = encode(&Wire::Close).unwrap();
        bytes.extend_from_slice(&[99, 0, 0, 0, 0]);
        let mut d = WireDecoder::new();
        d.push(&bytes);
        assert_eq!(d.next_frame(), Ok(Some(Wire::Close)));
        assert_eq!(d.next_frame(), Err(WireError::UnknownTag(99)));
    }

    #[test]
    fn unknown_tag_is_fatal() {
        let mut d = WireDecoder::new();
        d.push(&[99, 0, 0, 0, 0]); // tag 99, len 0
        assert_eq!(d.next_frame(), Err(WireError::UnknownTag(99)));
    }

    #[test]
    fn oversized_len_is_fatal() {
        let mut d = WireDecoder::new();
        let huge = (MAX_WIRE_PAYLOAD as u32 + 1).to_be_bytes();
        d.push(&[T_STDOUT, huge[0], huge[1], huge[2], huge[3]]);
        assert_eq!(
            d.next_frame(),
            Err(WireError::PayloadTooLarge(MAX_WIRE_PAYLOAD + 1))
        );
    }

    #[test]
    fn wrong_width_fixed_frame_is_bad_payload() {
        let mut d = WireDecoder::new();
        // A RESIZE frame with a 3-byte payload.
        d.push(&[T_RESIZE, 0, 0, 0, 3, 1, 2, 3]);
        assert_eq!(d.next_frame(), Err(WireError::BadPayload(T_RESIZE)));
    }

    #[test]
    fn oversized_exec_request_is_refused_at_encode() {
        // An ExecReq whose JSON exceeds MAX_WIRE_PAYLOAD would be rejected by the
        // peer's decoder (tearing the stream down), so encode must refuse it.
        let req = ExecReq {
            argv: vec!["/bin/sh".into()],
            tty: true,
            cols: 80,
            rows: 24,
            env: vec![("BIG".into(), "x".repeat(MAX_WIRE_PAYLOAD))],
            cwd: None,
        };
        let len = serde_json::to_vec(&req).unwrap().len();
        assert!(len > MAX_WIRE_PAYLOAD);
        assert_eq!(
            encode(&Wire::Exec(req)),
            Err(WireError::PayloadTooLarge(len))
        );
    }

    #[test]
    fn payload_at_the_limit_still_encodes_and_decodes() {
        roundtrip(Wire::Stdin(vec![1u8; MAX_WIRE_PAYLOAD]));
        // One byte over splits into two decodable frames instead of failing.
        let mut d = WireDecoder::new();
        d.push(&encode(&Wire::Stdin(vec![1u8; MAX_WIRE_PAYLOAD + 1])).unwrap());
        assert_eq!(d.drain().unwrap().len(), 2);
    }

    #[test]
    fn oversized_stdin_encodes_as_decodable_frames() {
        // A paste larger than one frame must not produce a frame the peer's
        // decoder rejects as PayloadTooLarge (which tears the shell down).
        let big: Vec<u8> = (0..MAX_WIRE_PAYLOAD * 2 + 7)
            .map(|i| (i % 251) as u8)
            .collect();
        let mut d = WireDecoder::new();
        d.push(&encode(&Wire::Stdin(big.clone())).unwrap());
        let frames = d.drain().unwrap();
        assert_eq!(frames.len(), 3);
        let mut reassembled = Vec::new();
        for f in frames {
            match f {
                Wire::Stdin(b) => reassembled.extend(b),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(reassembled, big);
    }

    #[test]
    fn chunked_stdout_splits_at_max_payload() {
        let big = vec![7u8; MAX_WIRE_PAYLOAD + 100];
        let bytes = encode_stdout_chunked(&big);
        let mut d = WireDecoder::new();
        d.push(&bytes);
        let frames = d.drain().unwrap();
        assert_eq!(frames.len(), 2);
        let mut reassembled = Vec::new();
        for f in frames {
            match f {
                Wire::Stdout(b) => reassembled.extend(b),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(reassembled, big);
    }

    #[test]
    fn oversized_stdout_encode_uses_stdout_frames() {
        let big = vec![7u8; MAX_WIRE_PAYLOAD + 1];
        let bytes = encode(&Wire::Stdout(big.clone())).unwrap();
        let mut decoder = WireDecoder::new();
        decoder.push(&bytes);
        let frames = decoder.drain().unwrap();

        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], Wire::Stdout(vec![7u8; MAX_WIRE_PAYLOAD]));
        assert_eq!(frames[1], Wire::Stdout(vec![7u8]));
        let reassembled = frames
            .into_iter()
            .flat_map(|frame| match frame {
                Wire::Stdout(bytes) => bytes,
                other => panic!("unexpected {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(reassembled, big);
    }
}
