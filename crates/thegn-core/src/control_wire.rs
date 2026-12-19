//! The pure wire protocol for the control-plane event feed — the frames a pane
//! daemon streams to attached clients (compositor, CLI, thin/mobile clients).
//!
//! Split like [`crate::iroh_wire`]: this module is **pure** (no tokio, no
//! network) so the framing round-trips are exhaustively unit-tested; the async
//! pumps live in `thegn-svc::control` (WebSocket/gRPC adapters) and the
//! daemon (host side).
//!
//! One encoded frame per WebSocket **binary message** (WS supplies message
//! boundaries, but keeping the tag/len framing means one codec serves every
//! transport — a raw unix-socket stream needs it, and gRPC mirrors the enum
//! mechanically). Wire layout per frame: `[tag:u8][len:u32 BE][payload:len]`.
//! Byte-heavy frames (`PaneSnapshot`/`PaneDelta`) carry a compact JSON header
//! length-prefixed before the raw bytes (no base64 bloat); structured frames
//! are compact JSON.

use serde::{Deserialize, Serialize};

use crate::control::Scope;

/// Protocol version advertised in [`EventFrame::Hello`]. Bumped on any
/// incompatible framing change.
pub const PROTO_VERSION: u32 = 1;

/// Max payload of a single frame (1 MiB), matching [`crate::iroh_wire`].
pub const MAX_WIRE_PAYLOAD: usize = 1 << 20;
/// Maximum encoded control frame, including its five-byte tag/length header.
pub const MAX_WIRE_FRAME: usize = MAX_WIRE_PAYLOAD + 5;

const T_HELLO: u8 = 0;
const T_SNAPSHOT: u8 = 1;
const T_DELTA: u8 = 2;
const T_ACTIVITY: u8 = 3;
const T_LEASE: u8 = 4;
const T_PAIRING: u8 = 5;
const T_SESSIONS: u8 = 6;
const T_EXIT: u8 = 7;
const T_LAGGED: u8 = 8;
const T_NOTICE: u8 = 9;
const T_SESSION_MODEL: u8 = 10;
const T_LAYOUT_DELTA: u8 = 11;
const T_FOCUS_CHANGED: u8 = 12;

/// The maximum number of bytes accepted for a session filter, and for a session
/// id at creation: bounding ids keeps every pane frame header representable in
/// its `u16` length prefix (see `EventFrame::try_encode`).
pub const MAX_FEED_SESSION_LEN: usize = 256;

/// Stable kinds accepted by generic observer subscriptions.
///
/// Pane snapshots and deltas deliberately do not appear here: they are only
/// produced by the session-attach stream, whose bootstrap and ordering
/// contract is different from the lossy observer feed.
pub const OBSERVER_KINDS: &[&str] = &["activity", "lease", "pairing", "sessions", "exit"];

/// Opt-in Lead feed kinds (THE-2172): delivered only to subscribers whose
/// `FeedFilter.kinds` names them, never under `kinds: None`.
pub const NOTICE_KINDS: &[&str] = &["notification", "dispatch", "automation_run"];

/// Which Lead-feed family an [`EventFrame::Notice`] belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Notification,
    Dispatch,
    AutomationRun,
}

impl NoticeKind {
    /// The stable wire/filter name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Notification => "notification",
            Self::Dispatch => "dispatch",
            Self::AutomationRun => "automation_run",
        }
    }

    /// Parse a wire/filter name.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "notification" => Some(Self::Notification),
            "dispatch" => Some(Self::Dispatch),
            "automation_run" => Some(Self::AutomationRun),
            _ => None,
        }
    }
}

/// Stable kinds that can appear on a session-attach stream.
pub const PANE_ATTACH_KINDS: &[&str] = &["hello", "snapshot", "delta", "exit"];

/// Legacy union of every frame name from before observer and pane-attach
/// vocabularies became distinct. Kept for downstream Rust source compatibility;
/// new consumers must select the contract for the stream they subscribe to.
#[deprecated(note = "use OBSERVER_KINDS or PANE_ATTACH_KINDS for the specific stream contract")]
pub const FEED_KINDS: &[&str] = &[
    "hello", "snapshot", "delta", "activity", "lease", "pairing", "sessions", "exit", "lagged",
];

/// Server greeting on a fresh event stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub proto: u32,
    /// Human-readable server identity (hostname + version).
    pub server: String,
    /// The scopes the presented token holds (what this stream may see/do).
    /// Unknown scope names from a newer server are dropped on decode (never an
    /// escalation, matching `ScopeSet::parse` and the gRPC projection) rather
    /// than failing the whole greeting and tearing the stream down.
    #[serde(deserialize_with = "deserialize_known_scopes")]
    pub scopes: Vec<Scope>,
}

/// A semantic session snapshot. `model` contains the structural groups, tabs,
/// and pane trees; focus and other presentation state remain client-local.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SessionModel {
    pub session_id: String,
    pub revision: u64,
    pub model: serde_json::Value,
}

/// An ordered semantic layout change from one model revision to the next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LayoutDelta {
    pub session_id: String,
    pub base_revision: u64,
    pub revision: u64,
    pub operations: Vec<serde_json::Value>,
}

/// Request to apply ordered semantic layout operations against one revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApplyLayoutRequest {
    pub session_id: String,
    pub expected_epoch: String,
    pub base_revision: u64,
    pub operation_id: String,
    pub operations: Vec<serde_json::Value>,
}

/// Outcome of a revision-fenced semantic layout batch.
///
/// `Ack` confirms an accepted operation without carrying a change, `Delta`
/// carries the structural change, and `NeedsSnapshot` asks the caller to read
/// a fresh `SessionModel` before retrying.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum LayoutApplyReply {
    Ack { operation_id: String },
    Delta { delta: LayoutDelta },
    NeedsSnapshot { current_revision: u64 },
}

/// A client-local focus notification. It is intentionally separate from
/// structural layout deltas and is never part of the shared model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FocusChanged {
    pub session_id: String,
    pub pane: Option<u32>,
}

fn deserialize_known_scopes<'de, D>(deserializer: D) -> Result<Vec<Scope>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let names = Vec::<String>::deserialize(deserializer)?;
    Ok(names
        .iter()
        .filter_map(|name| {
            serde_json::from_value::<Scope>(serde_json::Value::String(name.clone())).ok()
        })
        .collect())
}

/// Header of a byte-carrying pane frame (rides length-prefixed before the raw
/// bytes inside the frame payload).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PaneHeader {
    session: String,
    /// Monotone per-session output sequence. A snapshot at `seq` folds bytes
    /// `..=seq`; the first delta after it carries `seq + 1`.
    seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rows: Option<u16>,
}

/// What a lease event reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LeaseEventKind {
    Opened,
    Refreshed,
    Released,
    Reaped,
}

/// Where a pairing sits in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PairingState {
    Requested,
    Approved,
    Revoked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LeaseBody {
    session: String,
    kind: LeaseEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ExitBody {
    session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LaggedBody {
    missed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PairingBody {
    pairing_id: String,
    label: String,
    scope: String,
    state: PairingState,
}

/// One decoded event frame. Direction is daemon → client only (client → daemon
/// traffic is plain RPC, not this feed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventFrame {
    Hello(Hello),
    SessionModel(SessionModel),
    LayoutDelta(LayoutDelta),
    FocusChanged(FocusChanged),
    /// Full emulator screen for warm-reattach (ANSI repaint bytes from
    /// [`crate::term_snapshot`]). `seq` tags the last output chunk folded in.
    PaneSnapshot {
        session: String,
        seq: u64,
        cols: u16,
        rows: u16,
        bytes: Vec<u8>,
    },
    /// Live raw PTY output.
    PaneDelta {
        session: String,
        seq: u64,
        bytes: Vec<u8>,
    },
    /// A serialized [`crate::activity`] event (opaque JSON to the wire).
    Activity {
        json: String,
    },
    Lease {
        session: String,
        kind: LeaseEventKind,
        expires_at: Option<i64>,
    },
    Pairing {
        pairing_id: String,
        label: String,
        scope: String,
        state: PairingState,
    },
    /// The session/worktree list changed — clients re-list.
    Sessions,
    /// A session's process exited (terminal — distinct from a dropped
    /// transport, which reconnects). `code` is `None` when unreapable.
    SessionExit {
        session: String,
        code: Option<i32>,
    },
    /// A subscriber fell behind the bounded broadcast by `missed` frames.
    /// This is emitted only when the subscription opts into lag signaling.
    Lagged {
        missed: u64,
    },
    /// An opt-in Lead feed notice (`json` is a small opaque object).
    Notice {
        kind: NoticeKind,
        json: String,
    },
}

/// Per-connection narrowing options for the control event feed.
///
/// An absent `kinds` or `session` field means no narrowing. The transport
/// adapters parse their query/request representation through [`Self::parse`]
/// or [`Self::from_parts`] before creating a subscription.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedFilter {
    /// A subset of [`OBSERVER_KINDS`]. `None` means every observer kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<Vec<String>>,
    /// Limit session-keyed frames to this session. Unkeyed frames still pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Emit [`EventFrame::Lagged`] when the bounded broadcast reports loss.
    #[serde(default)]
    pub signal_lag: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedFilterError {
    EmptyKind,
    UnknownKind(String),
    TooManyKinds,
    EmptySession,
    SessionTooLong,
}

impl std::fmt::Display for FeedFilterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Name every kind the filter accepts: the opt-in notice kinds are valid
        // filter values too, so omitting them would misreport the vocabulary.
        let supported = format!(
            "supported observer kinds: {}; opt-in notice kinds: {}",
            OBSERVER_KINDS.join(", "),
            NOTICE_KINDS.join(", ")
        );
        match self {
            Self::EmptyKind => write!(f, "observer event kind must not be empty; {supported}"),
            Self::UnknownKind(kind) => {
                write!(f, "unknown observer event kind {kind:?}; {supported}")
            }
            Self::TooManyKinds => write!(f, "too many observer event kinds; {supported}"),
            Self::EmptySession => write!(f, "session filter must not be empty"),
            Self::SessionTooLong => write!(
                f,
                "session filter exceeds {MAX_FEED_SESSION_LEN}-byte limit"
            ),
        }
    }
}

impl std::error::Error for FeedFilterError {}

impl FeedFilter {
    /// Parse HTTP-style comma-separated kinds and optional session id.
    pub fn parse(
        kinds: Option<&str>,
        session: Option<&str>,
        signal_lag: bool,
    ) -> Result<Self, FeedFilterError> {
        let kinds = kinds.map(Self::parse_kinds).transpose()?.flatten();
        Self::from_parts(kinds, session.map(str::to_string), signal_lag)
    }

    /// Validate gRPC-style repeated kind names and an optional session id.
    pub fn from_parts(
        kinds: Option<Vec<String>>,
        session: Option<String>,
        signal_lag: bool,
    ) -> Result<Self, FeedFilterError> {
        let kinds = kinds.map(Self::validated_kinds).transpose()?.flatten();
        if let Some(session) = &session {
            if session.is_empty() {
                return Err(FeedFilterError::EmptySession);
            }
            if session.len() > MAX_FEED_SESSION_LEN {
                return Err(FeedFilterError::SessionTooLong);
            }
        }
        Ok(Self {
            kinds,
            session,
            signal_lag,
        })
    }

    fn validated_kinds(kinds: Vec<String>) -> Result<Option<Vec<String>>, FeedFilterError> {
        if kinds.is_empty() {
            return Err(FeedFilterError::EmptyKind);
        }
        if kinds.len() > OBSERVER_KINDS.len() + NOTICE_KINDS.len() {
            return Err(FeedFilterError::TooManyKinds);
        }
        let mut validated = Vec::with_capacity(kinds.len());
        for kind in kinds {
            if kind.is_empty() {
                return Err(FeedFilterError::EmptyKind);
            }
            if !OBSERVER_KINDS.contains(&kind.as_str()) && !NOTICE_KINDS.contains(&kind.as_str()) {
                return Err(FeedFilterError::UnknownKind(kind));
            }
            if !validated.iter().any(|seen| seen == &kind) {
                validated.push(kind);
            }
        }
        Ok(Some(validated))
    }

    fn parse_kinds(kinds: &str) -> Result<Option<Vec<String>>, FeedFilterError> {
        let mut parsed = Vec::new();
        for (index, kind) in kinds.split(',').map(str::trim).enumerate() {
            if index >= OBSERVER_KINDS.len() + NOTICE_KINDS.len() {
                return Err(FeedFilterError::TooManyKinds);
            }
            if kind.is_empty() {
                return Err(FeedFilterError::EmptyKind);
            }
            if !OBSERVER_KINDS.contains(&kind) && !NOTICE_KINDS.contains(&kind) {
                return Err(FeedFilterError::UnknownKind(kind.to_string()));
            }
            if !parsed.iter().any(|seen| seen == kind) {
                parsed.push(kind.to_string());
            }
        }
        Ok(Some(parsed))
    }

    /// Whether a frame should be delivered to this subscription.
    pub fn matches(&self, frame: &EventFrame) -> bool {
        // Defend the generic observer boundary even if an attach-only frame is
        // accidentally published on the shared broadcast channel.
        if let EventFrame::Notice { kind, .. } = frame {
            // Opt-in: only an explicit kinds list naming this notice admits it.
            let named = self
                .kinds
                .as_ref()
                .is_some_and(|kinds| kinds.iter().any(|k| k == kind.as_str()));
            if !named {
                return false;
            }
        } else if !OBSERVER_KINDS.contains(&frame.kind()) {
            return false;
        }
        if let Some(kinds) = &self.kinds
            && !matches!(frame, EventFrame::Notice { .. })
            && !kinds.iter().any(|kind| kind == frame.kind())
        {
            return false;
        }
        let Some(wanted) = &self.session else {
            return true;
        };
        match frame.session_id() {
            Some(session) => session == wanted,
            None => match frame {
                // Activity payloads are intentionally opaque on the core wire,
                // but the current event contract carries their session id.
                EventFrame::Activity { json } => serde_json::from_str::<serde_json::Value>(json)
                    .ok()
                    .and_then(|value| value.get("session")?.as_str().map(str::to_string))
                    .is_some_and(|session| session == *wanted),
                // Unkeyed event families pass a session narrowing filter.
                _ => true,
            },
        }
    }
}

/// Why the decoder rejected the stream — fatal; tear the connection down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    UnknownTag(u8),
    PayloadTooLarge(usize),
    MessageTooLarge(usize),
    EmptyMessage,
    TruncatedFrame {
        expected: usize,
        actual: usize,
    },
    TrailingBytes(usize),
    MultipleFrames,
    /// A frame's payload didn't parse. Carries the offending tag.
    BadPayload(u8),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WireError::UnknownTag(t) => write!(f, "unknown control wire tag {t}"),
            WireError::PayloadTooLarge(n) => write!(f, "control wire payload too large: {n}"),
            WireError::MessageTooLarge(n) => {
                write!(f, "control websocket message too large: {n} bytes")
            }
            WireError::EmptyMessage => write!(f, "empty control websocket message"),
            WireError::TruncatedFrame { expected, actual } => write!(
                f,
                "truncated control frame: expected {expected} bytes, received {actual}"
            ),
            WireError::TrailingBytes(n) => {
                write!(f, "trailing {n} bytes after one complete control frame")
            }
            WireError::MultipleFrames => write!(f, "second control frame in one websocket message"),
            WireError::BadPayload(t) => write!(f, "malformed control wire payload for tag {t}"),
        }
    }
}

impl std::error::Error for WireError {}

/// Prepended when a snapshot's bytes get truncated (below), so a cut that lands
/// mid-escape doesn't leave the reattached terminal in a broken SGR/mode state:
/// SGR reset + reset-to-ground for any half-consumed CSI/OSC. It also visibly
/// clears anything stale. Small, so it never itself pushes over the cap.
const TRUNCATE_PREFIX: &[u8] = b"\x1b[0m\x1b\\\x1b[2J\x1b[H";

/// `[header-len:u16 BE][header JSON][raw bytes]` inside a pane frame's payload.
/// The whole frame is `[tag:u8][len:u32][payload]`, and the decoder fatals on
/// `len > MAX_WIRE_PAYLOAD` (tearing the stream down permanently on reconnect),
/// so a snapshot whose bytes overflow the cap must be bounded *here* rather than
/// trusting the producer — the producer path (daemon `snapshot_frame`) has no
/// per-line or total size guard. We keep the **tail** (most recent output) and
/// prepend a reset so a mid-sequence cut is harmless.
///
/// The header length is a `u16`, so a header over `u16::MAX` bytes (a session
/// id beyond ~64 KiB) cannot be represented: it is refused with
/// [`WireError::PayloadTooLarge`] rather than written with a wrapped length the
/// decoder would reject as `BadPayload`. Bounding the header this way also
/// guarantees the bytes budget below always has room for the reset prefix.
fn encode_pane_payload(header: &PaneHeader, bytes: &[u8]) -> Result<Vec<u8>, WireError> {
    let h = serde_json::to_vec(header).expect("pane header json");
    let Ok(hlen) = u16::try_from(h.len()) else {
        return Err(WireError::PayloadTooLarge(2 + h.len() + bytes.len()));
    };
    // Bytes budget so `[tag][len][hdr-len][hdr][bytes]` fits MAX_WIRE_PAYLOAD.
    let overhead = 5 + 2 + h.len();
    let budget = MAX_WIRE_PAYLOAD.saturating_sub(overhead);
    let bytes: std::borrow::Cow<'_, [u8]> = if bytes.len() > budget {
        // Keep the tail; reserve room for the reset prefix we prepend.
        let keep = budget.saturating_sub(TRUNCATE_PREFIX.len());
        let tail = &bytes[bytes.len() - keep..];
        let mut trunc = Vec::with_capacity(TRUNCATE_PREFIX.len() + tail.len());
        trunc.extend_from_slice(TRUNCATE_PREFIX);
        trunc.extend_from_slice(tail);
        std::borrow::Cow::Owned(trunc)
    } else {
        std::borrow::Cow::Borrowed(bytes)
    };
    let mut out = Vec::with_capacity(2 + h.len() + bytes.len());
    out.extend_from_slice(&hlen.to_be_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(&bytes);
    debug_assert!(out.len() <= MAX_WIRE_PAYLOAD, "bounded pane payload");
    Ok(out)
}

fn decode_pane_payload(tag: u8, payload: &[u8]) -> Result<(PaneHeader, Vec<u8>), WireError> {
    if payload.len() < 2 {
        return Err(WireError::BadPayload(tag));
    }
    let hlen = u16::from_be_bytes([payload[0], payload[1]]) as usize;
    if payload.len() < 2 + hlen {
        return Err(WireError::BadPayload(tag));
    }
    let header: PaneHeader =
        serde_json::from_slice(&payload[2..2 + hlen]).map_err(|_| WireError::BadPayload(tag))?;
    Ok((header, payload[2 + hlen..].to_vec()))
}

impl EventFrame {
    /// Stable frame-kind name shared by filters and all transport formatters.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Hello(_) => "hello",
            Self::SessionModel(_) => "session_model",
            Self::LayoutDelta(_) => "layout_delta",
            Self::FocusChanged(_) => "focus_changed",
            Self::PaneSnapshot { .. } => "snapshot",
            Self::PaneDelta { .. } => "delta",
            Self::Activity { .. } => "activity",
            Self::Lease { .. } => "lease",
            Self::Pairing { .. } => "pairing",
            Self::Sessions => "sessions",
            Self::SessionExit { .. } => "exit",
            Self::Lagged { .. } => "lagged",
            Self::Notice { kind, .. } => kind.as_str(),
        }
    }

    /// Return the explicit session key carried by a frame, if it has one.
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::PaneSnapshot { session, .. }
            | Self::PaneDelta { session, .. }
            | Self::Lease { session, .. }
            | Self::SessionExit { session, .. } => Some(session),
            Self::SessionModel(model) => Some(&model.session_id),
            Self::LayoutDelta(delta) => Some(&delta.session_id),
            Self::FocusChanged(focus) => Some(&focus.session_id),
            _ => None,
        }
    }

    /// Serialize a frame to its wire bytes.
    ///
    /// Infallible convenience for frames known to fit the wire cap (tests and
    /// fixed-size frames). **Panics** on a frame [`try_encode`](Self::try_encode)
    /// refuses; transport send paths must use `try_encode` and drop the frame.
    pub fn encode(&self) -> Vec<u8> {
        self.try_encode()
            .unwrap_or_else(|error| panic!("{} frame cannot be encoded: {error}", self.kind()))
    }

    /// Serialize a frame to its wire bytes, refusing any frame the decoder
    /// would reject.
    ///
    /// [`EventDecoder`] treats `len > MAX_WIRE_PAYLOAD` as fatal and tears the
    /// stream down, so one oversized frame (an activity/notice JSON body, a
    /// hello, or a pairing label over the cap) must never reach the wire: this
    /// returns [`WireError::PayloadTooLarge`] instead, and the sender drops that
    /// one frame while the subscriber stays connected. Pane frames bound their
    /// raw bytes themselves and only fail when the session id makes the header
    /// unrepresentable.
    pub fn try_encode(&self) -> Result<Vec<u8>, WireError> {
        let (tag, payload): (u8, Vec<u8>) = match self {
            EventFrame::Hello(h) => (T_HELLO, serde_json::to_vec(h).expect("hello json")),
            EventFrame::SessionModel(model) => (
                T_SESSION_MODEL,
                serde_json::to_vec(model).expect("session model json"),
            ),
            EventFrame::LayoutDelta(delta) => (
                T_LAYOUT_DELTA,
                serde_json::to_vec(delta).expect("layout delta json"),
            ),
            EventFrame::FocusChanged(focus) => (
                T_FOCUS_CHANGED,
                serde_json::to_vec(focus).expect("focus changed json"),
            ),
            EventFrame::PaneSnapshot {
                session,
                seq,
                cols,
                rows,
                bytes,
            } => (
                T_SNAPSHOT,
                encode_pane_payload(
                    &PaneHeader {
                        session: session.clone(),
                        seq: *seq,
                        cols: Some(*cols),
                        rows: Some(*rows),
                    },
                    bytes,
                )?,
            ),
            EventFrame::PaneDelta {
                session,
                seq,
                bytes,
            } => (
                T_DELTA,
                encode_pane_payload(
                    &PaneHeader {
                        session: session.clone(),
                        seq: *seq,
                        cols: None,
                        rows: None,
                    },
                    bytes,
                )?,
            ),
            EventFrame::Activity { json } => (T_ACTIVITY, json.as_bytes().to_vec()),
            EventFrame::Lease {
                session,
                kind,
                expires_at,
            } => (
                T_LEASE,
                serde_json::to_vec(&LeaseBody {
                    session: session.clone(),
                    kind: *kind,
                    expires_at: *expires_at,
                })
                .expect("lease json"),
            ),
            EventFrame::Pairing {
                pairing_id,
                label,
                scope,
                state,
            } => (
                T_PAIRING,
                serde_json::to_vec(&PairingBody {
                    pairing_id: pairing_id.clone(),
                    label: label.clone(),
                    scope: scope.clone(),
                    state: *state,
                })
                .expect("pairing json"),
            ),
            EventFrame::Sessions => (T_SESSIONS, Vec::new()),
            EventFrame::SessionExit { session, code } => (
                T_EXIT,
                serde_json::to_vec(&ExitBody {
                    session: session.clone(),
                    code: *code,
                })
                .expect("exit json"),
            ),
            EventFrame::Lagged { missed } => (
                T_LAGGED,
                serde_json::to_vec(&LaggedBody { missed: *missed }).expect("lagged json"),
            ),
            EventFrame::Notice { kind, json } => {
                let mut payload = Vec::with_capacity(1 + json.len());
                payload.push(match kind {
                    NoticeKind::Notification => 0,
                    NoticeKind::Dispatch => 1,
                    NoticeKind::AutomationRun => 2,
                });
                payload.extend_from_slice(json.as_bytes());
                (T_NOTICE, payload)
            }
        };
        if payload.len() > MAX_WIRE_PAYLOAD {
            return Err(WireError::PayloadTooLarge(payload.len()));
        }
        let mut out = Vec::with_capacity(5 + payload.len());
        out.push(tag);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&payload);
        Ok(out)
    }
}

/// Streaming frame decoder: feed arbitrary byte chunks (split at any boundary)
/// and drain whole [`EventFrame`]s. Holds the partial trailing frame between calls.
#[derive(Debug, Default)]
pub struct EventDecoder {
    buf: Vec<u8>,
    cursor: usize,
    #[cfg(test)]
    compacted_bytes: usize,
}

impl EventDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append freshly-read bytes. Pair with [`next_frame`](Self::next_frame).
    pub fn push(&mut self, bytes: &[u8]) {
        if self.cursor == self.buf.len() {
            self.buf.clear();
            self.cursor = 0;
        } else if self.cursor > self.buf.len() / 2 {
            // Amortize compaction: shifting the unread suffix only after the
            // consumed prefix is larger keeps total copied bytes linear over
            // fragmented input while still reclaiming space in long streams.
            #[cfg(test)]
            {
                self.compacted_bytes += self.buf.len() - self.cursor;
            }
            self.buf.drain(..self.cursor);
            self.cursor = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// Pop the next complete frame, or `Ok(None)` if more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<EventFrame>, WireError> {
        let remaining = &self.buf[self.cursor..];
        if remaining.len() < 5 {
            return Ok(None);
        }
        let tag = remaining[0];
        let len =
            u32::from_be_bytes([remaining[1], remaining[2], remaining[3], remaining[4]]) as usize;
        if len > MAX_WIRE_PAYLOAD {
            return Err(WireError::PayloadTooLarge(len));
        }
        let total = 5 + len;
        if remaining.len() < total {
            return Ok(None);
        }
        let payload = remaining[5..total].to_vec();
        self.cursor += total;
        let frame = match tag {
            T_HELLO => EventFrame::Hello(
                serde_json::from_slice(&payload).map_err(|_| WireError::BadPayload(T_HELLO))?,
            ),
            T_SESSION_MODEL => EventFrame::SessionModel(
                serde_json::from_slice(&payload)
                    .map_err(|_| WireError::BadPayload(T_SESSION_MODEL))?,
            ),
            T_LAYOUT_DELTA => EventFrame::LayoutDelta(
                serde_json::from_slice(&payload)
                    .map_err(|_| WireError::BadPayload(T_LAYOUT_DELTA))?,
            ),
            T_FOCUS_CHANGED => EventFrame::FocusChanged(
                serde_json::from_slice(&payload)
                    .map_err(|_| WireError::BadPayload(T_FOCUS_CHANGED))?,
            ),
            T_SNAPSHOT => {
                let (h, bytes) = decode_pane_payload(T_SNAPSHOT, &payload)?;
                let (Some(cols), Some(rows)) = (h.cols, h.rows) else {
                    return Err(WireError::BadPayload(T_SNAPSHOT));
                };
                EventFrame::PaneSnapshot {
                    session: h.session,
                    seq: h.seq,
                    cols,
                    rows,
                    bytes,
                }
            }
            T_DELTA => {
                let (h, bytes) = decode_pane_payload(T_DELTA, &payload)?;
                EventFrame::PaneDelta {
                    session: h.session,
                    seq: h.seq,
                    bytes,
                }
            }
            T_ACTIVITY => EventFrame::Activity {
                json: String::from_utf8(payload).map_err(|_| WireError::BadPayload(T_ACTIVITY))?,
            },
            T_LEASE => {
                let b: LeaseBody =
                    serde_json::from_slice(&payload).map_err(|_| WireError::BadPayload(T_LEASE))?;
                EventFrame::Lease {
                    session: b.session,
                    kind: b.kind,
                    expires_at: b.expires_at,
                }
            }
            T_PAIRING => {
                let b: PairingBody = serde_json::from_slice(&payload)
                    .map_err(|_| WireError::BadPayload(T_PAIRING))?;
                EventFrame::Pairing {
                    pairing_id: b.pairing_id,
                    label: b.label,
                    scope: b.scope,
                    state: b.state,
                }
            }
            T_SESSIONS => EventFrame::Sessions,
            T_EXIT => {
                let b: ExitBody =
                    serde_json::from_slice(&payload).map_err(|_| WireError::BadPayload(T_EXIT))?;
                EventFrame::SessionExit {
                    session: b.session,
                    code: b.code,
                }
            }
            T_LAGGED => {
                let b: LaggedBody = serde_json::from_slice(&payload)
                    .map_err(|_| WireError::BadPayload(T_LAGGED))?;
                EventFrame::Lagged { missed: b.missed }
            }
            T_NOTICE => {
                let (head, rest) = payload
                    .split_first()
                    .ok_or(WireError::BadPayload(T_NOTICE))?;
                let kind = match head {
                    0 => NoticeKind::Notification,
                    1 => NoticeKind::Dispatch,
                    2 => NoticeKind::AutomationRun,
                    _ => return Err(WireError::BadPayload(T_NOTICE)),
                };
                EventFrame::Notice {
                    kind,
                    json: String::from_utf8(rest.to_vec())
                        .map_err(|_| WireError::BadPayload(T_NOTICE))?,
                }
            }
            other => return Err(WireError::UnknownTag(other)),
        };
        Ok(Some(frame))
    }

    /// Drain all currently-complete frames.
    pub fn drain(&mut self) -> Result<Vec<EventFrame>, WireError> {
        let mut out = Vec::new();
        while let Some(f) = self.next_frame()? {
            out.push(f);
        }
        Ok(out)
    }

    /// Decode a WebSocket binary message, which must contain exactly one frame.
    /// The length check precedes the bounded decoder copy.
    pub fn decode_message(bytes: &[u8]) -> Result<EventFrame, WireError> {
        if bytes.is_empty() {
            return Err(WireError::EmptyMessage);
        }
        if bytes.len() > MAX_WIRE_FRAME {
            return Err(WireError::MessageTooLarge(bytes.len()));
        }
        let mut decoder = Self::new();
        decoder.push(bytes);
        let Some(frame) = decoder.next_frame()? else {
            let expected = if bytes.len() < 5 {
                5
            } else {
                let len = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]) as usize;
                if len > MAX_WIRE_PAYLOAD {
                    return Err(WireError::PayloadTooLarge(len));
                }
                5 + len
            };
            return Err(WireError::TruncatedFrame {
                expected,
                actual: bytes.len(),
            });
        };
        let consumed = decoder.cursor;
        let trailing = &bytes[consumed..];
        if !trailing.is_empty() {
            if trailing.len() >= 5 {
                let len = u32::from_be_bytes([trailing[1], trailing[2], trailing[3], trailing[4]])
                    as usize;
                if len > MAX_WIRE_PAYLOAD {
                    return Err(WireError::PayloadTooLarge(len));
                }
                if len <= trailing.len().saturating_sub(5) {
                    return Err(WireError::MultipleFrames);
                }
            }
            return Err(WireError::TrailingBytes(trailing.len()));
        }
        Ok(frame)
    }
}

/// `mcp_proxy.profile_env` (Read; HTTP + CLI; b155 THE-2222): which
/// `[mcp_proxy.profiles]` entry's resolved server env to return.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileEnvRequest {
    pub profile: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_env_body_is_strict() {
        let ok: ProfileEnvRequest = serde_json::from_str(r#"{"profile":"lead"}"#).unwrap();
        assert_eq!(ok.profile, "lead");
        assert!(serde_json::from_str::<ProfileEnvRequest>("{}").is_err());
        assert!(
            serde_json::from_str::<ProfileEnvRequest>(r#"{"profile":"lead","env":{}}"#).is_err()
        );
    }

    #[test]
    fn layout_replies_ignore_unknown_fields_but_requests_stay_strict() {
        let model: SessionModel = serde_json::from_value(serde_json::json!({
            "session_id": "sess-1",
            "revision": 7,
            "model": {},
            "future": "value",
        }))
        .unwrap();
        assert_eq!(model.session_id, "sess-1");

        let delta: LayoutDelta = serde_json::from_value(serde_json::json!({
            "session_id": "sess-1",
            "base_revision": 7,
            "revision": 8,
            "operations": [],
            "future": true,
        }))
        .unwrap();
        assert_eq!(delta.revision, 8);

        let reply: LayoutApplyReply = serde_json::from_value(serde_json::json!({
            "outcome": "ack",
            "operation_id": "op-1",
            "future": true,
        }))
        .unwrap();
        assert_eq!(
            reply,
            LayoutApplyReply::Ack {
                operation_id: "op-1".into()
            }
        );

        let request = serde_json::json!({
            "session_id": "sess-1",
            "expected_epoch": "epoch-1",
            "base_revision": 7,
            "operation_id": "op-1",
            "operations": [],
            "future": true,
        });
        assert!(serde_json::from_value::<ApplyLayoutRequest>(request).is_err());
    }

    fn roundtrip(f: EventFrame) {
        let bytes = f.encode();
        let mut d = EventDecoder::new();
        d.push(&bytes);
        assert_eq!(d.next_frame().unwrap(), Some(f));
        assert_eq!(d.next_frame().unwrap(), None);
    }

    #[test]
    fn every_variant_round_trips() {
        roundtrip(EventFrame::Hello(Hello {
            proto: PROTO_VERSION,
            server: "testhost thegn 0.1".into(),
            scopes: vec![Scope::Read, Scope::Git],
        }));
        roundtrip(EventFrame::SessionModel(SessionModel {
            session_id: "sess-1".into(),
            revision: 7,
            model: serde_json::json!({"groups": [{"tabs": []}]}),
        }));
        roundtrip(EventFrame::LayoutDelta(LayoutDelta {
            session_id: "sess-1".into(),
            base_revision: 7,
            revision: 8,
            operations: vec![serde_json::json!({"op": "split", "pane": 4})],
        }));
        roundtrip(EventFrame::FocusChanged(FocusChanged {
            session_id: "sess-1".into(),
            pane: Some(4),
        }));
        roundtrip(EventFrame::PaneSnapshot {
            session: "sess-1".into(),
            seq: 42,
            cols: 120,
            rows: 40,
            bytes: b"\x1b[2J\x1b[Hhello".to_vec(),
        });
        roundtrip(EventFrame::PaneDelta {
            session: "sess-1".into(),
            seq: 43,
            bytes: vec![0u8, 255, 27, b'[', b'm'],
        });
        roundtrip(EventFrame::Activity {
            json: r#"{"kind":"agent_idle","worktree":"wt"}"#.into(),
        });
        roundtrip(EventFrame::Lease {
            session: "sess-1".into(),
            kind: LeaseEventKind::Reaped,
            expires_at: None,
        });
        roundtrip(EventFrame::Lease {
            session: "sess-2".into(),
            kind: LeaseEventKind::Opened,
            expires_at: Some(99_000),
        });
        roundtrip(EventFrame::Pairing {
            pairing_id: "0123abcd".into(),
            label: "phone".into(),
            scope: "read,git".into(),
            state: PairingState::Requested,
        });
        roundtrip(EventFrame::Sessions);
        roundtrip(EventFrame::SessionExit {
            session: "sess-1".into(),
            code: Some(137),
        });
        roundtrip(EventFrame::SessionExit {
            session: "sess-2".into(),
            code: None,
        });
        roundtrip(EventFrame::Lagged { missed: 17 });
    }

    #[test]
    fn layout_apply_reply_covers_all_public_outcomes() {
        let replies = [
            LayoutApplyReply::Ack {
                operation_id: "op-1".into(),
            },
            LayoutApplyReply::Delta {
                delta: LayoutDelta {
                    session_id: "sess-1".into(),
                    base_revision: 7,
                    revision: 8,
                    operations: vec![],
                },
            },
            LayoutApplyReply::NeedsSnapshot {
                current_revision: 8,
            },
        ];
        for reply in replies {
            let value = serde_json::to_value(&reply).unwrap();
            let decoded: LayoutApplyReply = serde_json::from_value(value).unwrap();
            assert_eq!(decoded, reply);
        }
    }

    #[test]
    fn oversized_semantic_frames_are_refused_by_fallible_encoder() {
        let oversized = "x".repeat(MAX_WIRE_PAYLOAD);
        for frame in [
            EventFrame::SessionModel(SessionModel {
                session_id: "sess-1".into(),
                revision: 1,
                model: serde_json::Value::String(oversized.clone()),
            }),
            EventFrame::LayoutDelta(LayoutDelta {
                session_id: "sess-1".into(),
                base_revision: 1,
                revision: 2,
                operations: vec![serde_json::Value::String(oversized)],
            }),
        ] {
            assert!(matches!(
                frame.try_encode(),
                Err(WireError::PayloadTooLarge(size)) if size > MAX_WIRE_PAYLOAD
            ));
        }
    }

    #[test]
    fn decodes_across_arbitrary_chunk_boundaries() {
        let mut bytes = EventFrame::PaneDelta {
            session: "s".into(),
            seq: 1,
            bytes: b"chunk".to_vec(),
        }
        .encode();
        bytes.extend(EventFrame::Sessions.encode());
        let mut d = EventDecoder::new();
        let mut got = Vec::new();
        // One byte at a time — the decoder must buffer partial frames.
        for b in &bytes {
            d.push(&[*b]);
            while let Some(f) = d.next_frame().unwrap() {
                got.push(f);
            }
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[1], EventFrame::Sessions);
    }

    #[test]
    fn drain_returns_all_ready_frames() {
        let mut bytes = EventFrame::Sessions.encode();
        bytes.extend(EventFrame::Activity { json: "{}".into() }.encode());
        let mut d = EventDecoder::new();
        d.push(&bytes);
        assert_eq!(d.drain().unwrap().len(), 2);
    }

    #[test]
    fn websocket_message_accepts_one_frame_and_rejects_trailing_or_second_frames() {
        let hello = EventFrame::Hello(Hello {
            proto: PROTO_VERSION,
            server: "test".into(),
            scopes: vec![Scope::Read],
        });
        let encoded = hello.encode();
        assert_eq!(EventDecoder::decode_message(&encoded), Ok(hello.clone()));

        assert_eq!(
            EventDecoder::decode_message(&[]),
            Err(WireError::EmptyMessage)
        );
        assert_eq!(
            EventDecoder::decode_message(&encoded[..3]),
            Err(WireError::TruncatedFrame {
                expected: 5,
                actual: 3
            })
        );
        let mut truncated = encoded.clone();
        truncated.pop();
        assert_eq!(
            EventDecoder::decode_message(&truncated),
            Err(WireError::TruncatedFrame {
                expected: encoded.len(),
                actual: truncated.len(),
            })
        );

        let mut concatenated = encoded.clone();
        concatenated.extend(EventFrame::Sessions.encode());
        assert_eq!(
            EventDecoder::decode_message(&concatenated),
            Err(WireError::MultipleFrames)
        );

        // Reproduce the former bootstrap deadlock burst: Hello plus 256 tiny
        // frames used to be queued before the receiver was returned.
        let mut burst = encoded;
        for _ in 0..256 {
            burst.extend(EventFrame::Sessions.encode());
        }
        assert_eq!(
            EventDecoder::decode_message(&burst),
            Err(WireError::MultipleFrames)
        );

        let mut trailing = EventFrame::Sessions.encode();
        trailing.extend_from_slice(&[1, 2, 3]);
        assert_eq!(
            EventDecoder::decode_message(&trailing),
            Err(WireError::TrailingBytes(3))
        );
    }

    #[test]
    fn websocket_message_rejects_declared_oversize_and_large_input_before_copy() {
        let oversized = (MAX_WIRE_PAYLOAD as u32 + 1).to_be_bytes();
        assert_eq!(
            EventDecoder::decode_message(&[
                T_SESSIONS,
                oversized[0],
                oversized[1],
                oversized[2],
                oversized[3]
            ]),
            Err(WireError::PayloadTooLarge(MAX_WIRE_PAYLOAD + 1))
        );

        let large = vec![0; MAX_WIRE_FRAME + 1];
        assert_eq!(
            EventDecoder::decode_message(&large),
            Err(WireError::MessageTooLarge(MAX_WIRE_FRAME + 1))
        );
    }

    #[test]
    fn streaming_decoder_handles_a_frame_one_byte_at_a_time() {
        let expected = EventFrame::Sessions;
        let encoded = expected.encode();
        let mut decoder = EventDecoder::new();
        let mut decoded = None;
        for byte in encoded {
            decoder.push(&[byte]);
            if let Some(frame) = decoder.next_frame().unwrap() {
                decoded = Some(frame);
            }
        }
        assert_eq!(decoded, Some(expected));
        assert_eq!(decoder.next_frame().unwrap(), None);
    }

    #[test]
    fn streaming_decoder_compaction_is_linear_with_consumed_prefix_and_partial_tail() {
        let first = EventFrame::Sessions.encode();
        let large = EventFrame::Activity {
            json: "x".repeat(64 * 1024),
        }
        .encode();
        let initial_tail = 128;
        let mut decoder = EventDecoder::new();
        let mut initial = first.clone();
        initial.extend_from_slice(&large[..initial_tail]);
        decoder.push(&initial);
        assert_eq!(decoder.next_frame().unwrap(), Some(EventFrame::Sessions));
        assert_eq!(decoder.next_frame().unwrap(), None);

        for chunk in large[initial_tail..].chunks(64) {
            decoder.push(chunk);
            let _ = decoder.next_frame().unwrap();
        }
        assert!(decoder.next_frame().unwrap().is_none());

        // Each compaction shifts the still-incomplete tail. This must remain
        // amortized linear in input size, even with a consumed prefix before
        // a large frame arrives in small chunks.
        assert!(
            decoder.compacted_bytes <= (first.len() + large.len()) * 2,
            "decoder shifted {} bytes for {} bytes of input",
            decoder.compacted_bytes,
            first.len() + large.len()
        );
    }

    #[test]
    fn unknown_tag_is_fatal() {
        let mut d = EventDecoder::new();
        d.push(&[99, 0, 0, 0, 0]);
        assert_eq!(d.next_frame(), Err(WireError::UnknownTag(99)));
    }

    #[test]
    fn oversized_len_is_fatal() {
        let mut d = EventDecoder::new();
        let huge = (MAX_WIRE_PAYLOAD as u32 + 1).to_be_bytes();
        d.push(&[T_DELTA, huge[0], huge[1], huge[2], huge[3]]);
        assert_eq!(
            d.next_frame(),
            Err(WireError::PayloadTooLarge(MAX_WIRE_PAYLOAD + 1))
        );
    }

    #[test]
    fn truncated_or_bad_pane_header_is_bad_payload() {
        // Payload shorter than its header-length prefix.
        let mut d = EventDecoder::new();
        d.push(&[T_DELTA, 0, 0, 0, 3, 0, 200, b'x']);
        assert_eq!(d.next_frame(), Err(WireError::BadPayload(T_DELTA)));
        // Header that isn't JSON.
        let mut payload = vec![0u8, 3];
        payload.extend_from_slice(b"???bytes");
        let mut framed = vec![T_DELTA];
        framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        framed.extend_from_slice(&payload);
        let mut d = EventDecoder::new();
        d.push(&framed);
        assert_eq!(d.next_frame(), Err(WireError::BadPayload(T_DELTA)));
        // A snapshot without geometry is malformed.
        let delta_shaped = EventFrame::PaneDelta {
            session: "s".into(),
            seq: 1,
            bytes: b"x".to_vec(),
        }
        .encode();
        let mut as_snapshot = delta_shaped.clone();
        as_snapshot[0] = T_SNAPSHOT;
        let mut d = EventDecoder::new();
        d.push(&as_snapshot);
        assert_eq!(d.next_frame(), Err(WireError::BadPayload(T_SNAPSHOT)));
    }

    #[test]
    fn non_utf8_activity_is_bad_payload() {
        let mut framed = vec![T_ACTIVITY];
        framed.extend_from_slice(&2u32.to_be_bytes());
        framed.extend_from_slice(&[0xff, 0xfe]);
        let mut d = EventDecoder::new();
        d.push(&framed);
        assert_eq!(d.next_frame(), Err(WireError::BadPayload(T_ACTIVITY)));
    }

    #[test]
    fn pane_header_over_u16_is_refused_not_wrapped() {
        // THE-3357: a session id past ~64 KiB made `h.len() as u16` wrap, so the
        // decoder failed `BadPayload` and tore the attach stream down. The
        // encoder must refuse the frame instead of emitting a corrupt one.
        let session = "s".repeat(u16::MAX as usize + 1);
        for frame in [
            EventFrame::PaneDelta {
                session: session.clone(),
                seq: 1,
                bytes: b"x".to_vec(),
            },
            EventFrame::PaneSnapshot {
                session: session.clone(),
                seq: 1,
                cols: 80,
                rows: 24,
                bytes: b"x".to_vec(),
            },
        ] {
            assert!(
                matches!(frame.try_encode(), Err(WireError::PayloadTooLarge(_))),
                "{} with an unrepresentable header must be refused",
                frame.kind()
            );
        }
        // A header near 1 MiB is refused too (it used to zero the bytes budget
        // and still append the reset prefix, overflowing the cap).
        let huge = EventFrame::PaneSnapshot {
            session: "s".repeat(MAX_WIRE_PAYLOAD - 16),
            seq: 1,
            cols: 80,
            rows: 24,
            bytes: vec![b'x'; 64],
        };
        assert!(matches!(
            huge.try_encode(),
            Err(WireError::PayloadTooLarge(_))
        ));
        // The longest session id the daemon accepts still round-trips.
        let ok = EventFrame::PaneDelta {
            session: "s".repeat(MAX_FEED_SESSION_LEN),
            seq: 2,
            bytes: vec![b'x'; MAX_WIRE_PAYLOAD],
        };
        let mut d = EventDecoder::new();
        d.push(&ok.try_encode().expect("bounded session id encodes"));
        assert!(matches!(
            d.next_frame(),
            Ok(Some(EventFrame::PaneDelta { seq: 2, .. }))
        ));
    }

    #[test]
    fn oversized_non_pane_frames_are_refused_at_encode() {
        // THE-3357: the decoder fatals on `len > MAX_WIRE_PAYLOAD`, so one
        // oversized activity/notice/hello/pairing frame used to disconnect every
        // subscriber that received it. Encoding must refuse it instead.
        let big = "x".repeat(MAX_WIRE_PAYLOAD + 1);
        let frames = [
            EventFrame::Activity { json: big.clone() },
            EventFrame::Notice {
                kind: NoticeKind::Notification,
                json: big.clone(),
            },
            EventFrame::Pairing {
                pairing_id: "p".into(),
                label: big.clone(),
                scope: "read".into(),
                state: PairingState::Requested,
            },
        ];
        for frame in &frames {
            assert!(
                matches!(frame.try_encode(), Err(WireError::PayloadTooLarge(n)) if n > MAX_WIRE_PAYLOAD),
                "{} over the cap must be refused",
                frame.kind()
            );
        }
        // Exactly at the cap is still a legal frame the decoder accepts.
        let at_cap = EventFrame::Activity {
            json: "x".repeat(MAX_WIRE_PAYLOAD),
        };
        let mut d = EventDecoder::new();
        d.push(&at_cap.try_encode().expect("at-cap frame encodes"));
        assert!(matches!(
            d.next_frame(),
            Ok(Some(EventFrame::Activity { .. }))
        ));
    }

    #[test]
    fn oversized_snapshot_is_bounded_and_still_decodes() {
        // A snapshot whose repaint bytes exceed the 1 MiB cap must not produce a
        // frame the decoder fatals on (which would break warm attach forever).
        let big = vec![b'x'; MAX_WIRE_PAYLOAD + 64 * 1024];
        let f = EventFrame::PaneSnapshot {
            session: "sess-huge".into(),
            seq: 9,
            cols: 200,
            rows: 50,
            bytes: big,
        };
        let encoded = f.encode();
        assert!(
            encoded.len() <= MAX_WIRE_PAYLOAD + 5,
            "encoded frame {} exceeds cap",
            encoded.len()
        );
        let mut d = EventDecoder::new();
        d.push(&encoded);
        // Decodes cleanly — no PayloadTooLarge tear-down.
        let got = d.next_frame().unwrap().expect("frame present");
        match got {
            EventFrame::PaneSnapshot {
                session,
                seq,
                cols,
                rows,
                bytes,
            } => {
                assert_eq!(session, "sess-huge");
                assert_eq!((seq, cols, rows), (9, 200, 50));
                // Truncated to fit, with the reset prefix preserving the tail.
                assert!(bytes.starts_with(TRUNCATE_PREFIX));
                assert!(bytes.ends_with(b"xxxx"));
                assert!(bytes.len() < MAX_WIRE_PAYLOAD);
            }
            other => panic!("expected PaneSnapshot, got {other:?}"),
        }
        assert_eq!(d.next_frame().unwrap(), None);
    }

    #[test]
    fn at_cap_snapshot_is_untouched() {
        // A snapshot comfortably under the cap must pass through byte-for-byte.
        let bytes = vec![b'y'; 4096];
        roundtrip(EventFrame::PaneSnapshot {
            session: "s".into(),
            seq: 1,
            cols: 80,
            rows: 24,
            bytes,
        });
    }

    #[test]
    fn pane_bytes_survive_binary_content() {
        // Raw bytes ride unencoded — every byte value must survive.
        let all: Vec<u8> = (0u8..=255).collect();
        roundtrip(EventFrame::PaneDelta {
            session: "bin".into(),
            seq: 7,
            bytes: all,
        });
    }

    #[test]
    fn observer_and_attach_vocabularies_match_their_producers() {
        let observer_frames = [
            EventFrame::Activity { json: "{}".into() },
            EventFrame::Lease {
                session: "s".into(),
                kind: LeaseEventKind::Opened,
                expires_at: None,
            },
            EventFrame::Pairing {
                pairing_id: "p".into(),
                label: "l".into(),
                scope: "read".into(),
                state: PairingState::Requested,
            },
            EventFrame::Sessions,
            EventFrame::SessionExit {
                session: "s".into(),
                code: None,
            },
        ];
        for frame in observer_frames {
            assert!(OBSERVER_KINDS.contains(&frame.kind()));
        }
        assert_eq!(PANE_ATTACH_KINDS, &["hello", "snapshot", "delta", "exit"]);
        assert!(!OBSERVER_KINDS.contains(&"hello"));
        assert!(!OBSERVER_KINDS.contains(&"lagged"));
        assert!(!OBSERVER_KINDS.contains(&"snapshot"));
        assert!(!OBSERVER_KINDS.contains(&"delta"));
        for kind in ["session_model", "layout_delta", "focus_changed"] {
            assert!(!OBSERVER_KINDS.contains(&kind));
        }
    }

    #[test]
    fn notice_kind_round_trips_and_frames_encode() {
        for k in [
            NoticeKind::Notification,
            NoticeKind::Dispatch,
            NoticeKind::AutomationRun,
        ] {
            assert_eq!(NoticeKind::parse(k.as_str()), Some(k));
            assert!(NOTICE_KINDS.contains(&k.as_str()));
            roundtrip(EventFrame::Notice {
                kind: k,
                json: "{\"id\":7}".into(),
            });
        }
        assert_eq!(NoticeKind::parse("activity"), None);
    }

    #[test]
    fn notice_is_opt_in_under_feed_filter() {
        let frame = EventFrame::Notice {
            kind: NoticeKind::Notification,
            json: "{}".into(),
        };
        assert!(!FeedFilter::default().matches(&frame));
        let legacy = FeedFilter::parse(Some("activity"), None, false).unwrap();
        assert!(!legacy.matches(&frame));
        let named = FeedFilter::parse(Some("notification"), None, false).unwrap();
        assert!(named.matches(&frame));
        let other = FeedFilter::parse(Some("dispatch"), None, false).unwrap();
        assert!(!other.matches(&frame));
    }

    #[test]
    fn feed_filter_defaults_to_every_observer_frame_only() {
        let filter = FeedFilter::default();
        assert!(filter.matches(&EventFrame::Sessions));
        assert!(!filter.matches(&EventFrame::Hello(Hello {
            proto: PROTO_VERSION,
            server: "s".into(),
            scopes: vec![],
        })));
        assert!(!filter.matches(&EventFrame::Lagged { missed: 1 }));
        assert!(!filter.matches(&EventFrame::PaneDelta {
            session: "s".into(),
            seq: 1,
            bytes: vec![],
        }));
        assert!(!filter.matches(&EventFrame::SessionModel(SessionModel {
            session_id: "s".into(),
            revision: 1,
            model: serde_json::json!({}),
        })));
    }

    #[test]
    fn feed_filter_narrows_kinds_and_sessions() {
        let filter = FeedFilter::parse(Some("activity,exit"), Some("s1"), false).unwrap();
        assert!(filter.matches(&EventFrame::Activity {
            json: r#"{"session":"s1","state":"working"}"#.into(),
        }));
        assert!(!filter.matches(&EventFrame::Activity {
            json: r#"{"state":"working"}"#.into(),
        }));
        assert!(!filter.matches(&EventFrame::Activity {
            json: "not-json".into(),
        }));
        assert!(filter.matches(&EventFrame::SessionExit {
            session: "s1".into(),
            code: Some(0),
        }));
        assert!(!filter.matches(&EventFrame::SessionExit {
            session: "s2".into(),
            code: Some(0),
        }));
        assert!(!filter.matches(&EventFrame::Lease {
            session: "s1".into(),
            kind: LeaseEventKind::Opened,
            expires_at: None,
        }));
        // The greeting bypasses the broadcaster filter in each transport.
        assert!(!filter.matches(&EventFrame::Hello(Hello {
            proto: PROTO_VERSION,
            server: "s".into(),
            scopes: vec![],
        })));
    }

    #[test]
    fn feed_filter_rejects_unknown_empty_and_oversized_inputs() {
        assert_eq!(
            FeedFilter::parse(Some("activty"), None, false),
            Err(FeedFilterError::UnknownKind("activty".into()))
        );
        for attach_only in ["snapshot", "delta"] {
            let error = FeedFilter::parse(Some(attach_only), None, false).unwrap_err();
            assert_eq!(error, FeedFilterError::UnknownKind(attach_only.into()));
            let message = error.to_string();
            assert!(message.contains("supported observer kinds:"));
            assert!(message.contains("activity"));
        }
        assert_eq!(
            FeedFilter::parse(Some("activity,"), None, false),
            Err(FeedFilterError::EmptyKind)
        );
        assert_eq!(
            FeedFilter::parse(
                Some(
                    "activity,activity,activity,activity,activity,activity,activity,activity,activity",
                ),
                None,
                false
            ),
            Err(FeedFilterError::TooManyKinds)
        );
        assert_eq!(
            FeedFilter::parse(None, Some(""), false),
            Err(FeedFilterError::EmptySession)
        );
        let long = "x".repeat(MAX_FEED_SESSION_LEN + 1);
        assert_eq!(
            FeedFilter::parse(None, Some(&long), false),
            Err(FeedFilterError::SessionTooLong)
        );
    }

    #[test]
    fn grpc_style_filter_validation_deduplicates_and_fails_closed() {
        let filter = FeedFilter::from_parts(
            Some(vec![
                "activity".into(),
                "activity".into(),
                "sessions".into(),
            ]),
            Some("s1".into()),
            true,
        )
        .unwrap();
        assert_eq!(
            filter.kinds,
            Some(vec!["activity".into(), "sessions".into()])
        );
        assert_eq!(filter.session.as_deref(), Some("s1"));
        assert!(filter.signal_lag);

        for (kinds, expected) in [
            (Vec::new(), FeedFilterError::EmptyKind),
            (vec![String::new()], FeedFilterError::EmptyKind),
            (
                vec!["snapshot".into()],
                FeedFilterError::UnknownKind("snapshot".into()),
            ),
            (
                vec!["activity".into(); OBSERVER_KINDS.len() + NOTICE_KINDS.len() + 1],
                FeedFilterError::TooManyKinds,
            ),
        ] {
            assert_eq!(
                FeedFilter::from_parts(Some(kinds), None, false),
                Err(expected)
            );
        }
    }

    #[test]
    fn filter_errors_name_the_observer_contract() {
        for (error, expected) in [
            (FeedFilterError::EmptyKind, "must not be empty"),
            (
                FeedFilterError::UnknownKind("snapshot".into()),
                "unknown observer event kind \"snapshot\"",
            ),
            (
                FeedFilterError::TooManyKinds,
                "too many observer event kinds",
            ),
            (
                FeedFilterError::EmptySession,
                "session filter must not be empty",
            ),
            (
                FeedFilterError::SessionTooLong,
                "session filter exceeds 256-byte limit",
            ),
        ] {
            let message = error.to_string();
            assert!(message.contains(expected), "{message:?}");
            if matches!(
                error,
                FeedFilterError::EmptyKind
                    | FeedFilterError::UnknownKind(_)
                    | FeedFilterError::TooManyKinds
            ) {
                assert!(message.contains("supported observer kinds:"), "{message:?}");
                for kind in OBSERVER_KINDS {
                    assert!(message.contains(kind), "{message:?}");
                }
            }
        }
    }

    #[test]
    fn every_frame_reports_its_stream_kind_and_session_key() {
        let frames = [
            (
                EventFrame::Hello(Hello {
                    proto: PROTO_VERSION,
                    server: "host".into(),
                    scopes: vec![],
                }),
                "hello",
                None,
            ),
            (
                EventFrame::PaneSnapshot {
                    session: "snapshot-session".into(),
                    seq: 1,
                    cols: 80,
                    rows: 24,
                    bytes: vec![],
                },
                "snapshot",
                Some("snapshot-session"),
            ),
            (
                EventFrame::PaneDelta {
                    session: "delta-session".into(),
                    seq: 2,
                    bytes: vec![],
                },
                "delta",
                Some("delta-session"),
            ),
            (EventFrame::Activity { json: "{}".into() }, "activity", None),
            (
                EventFrame::Lease {
                    session: "lease-session".into(),
                    kind: LeaseEventKind::Opened,
                    expires_at: None,
                },
                "lease",
                Some("lease-session"),
            ),
            (
                EventFrame::Pairing {
                    pairing_id: "pairing".into(),
                    label: "phone".into(),
                    scope: "read".into(),
                    state: PairingState::Requested,
                },
                "pairing",
                None,
            ),
            (EventFrame::Sessions, "sessions", None),
            (
                EventFrame::SessionExit {
                    session: "exit-session".into(),
                    code: Some(0),
                },
                "exit",
                Some("exit-session"),
            ),
            (EventFrame::Lagged { missed: 3 }, "lagged", None),
        ];
        for (frame, kind, session) in frames {
            assert_eq!(frame.kind(), kind);
            assert_eq!(frame.session_id(), session);
        }
    }

    #[test]
    fn wire_errors_have_stable_diagnostic_context() {
        assert_eq!(
            WireError::UnknownTag(99).to_string(),
            "unknown control wire tag 99"
        );
        assert_eq!(
            WireError::PayloadTooLarge(1_048_577).to_string(),
            "control wire payload too large: 1048577"
        );
        assert_eq!(
            WireError::BadPayload(T_SNAPSHOT).to_string(),
            "malformed control wire payload for tag 1"
        );
    }

    #[test]
    fn hello_from_newer_server_drops_unknown_scopes_instead_of_failing() {
        // A newer daemon advertising a scope this build doesn't know must not
        // make the greeting undecodable (BadPayload is fatal to the stream).
        let payload =
            br#"{"proto":1,"server":"build-host-1","scopes":["read","future_scope","git"]}"#;
        let mut framed = vec![T_HELLO];
        framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        framed.extend_from_slice(payload);
        assert_eq!(
            EventDecoder::decode_message(&framed),
            Ok(EventFrame::Hello(Hello {
                proto: 1,
                server: "build-host-1".into(),
                scopes: vec![Scope::Read, Scope::Git],
            }))
        );
        // A non-list scopes field is still malformed.
        let bad = br#"{"proto":1,"server":"s","scopes":"read"}"#;
        let mut framed = vec![T_HELLO];
        framed.extend_from_slice(&(bad.len() as u32).to_be_bytes());
        framed.extend_from_slice(bad);
        assert_eq!(
            EventDecoder::decode_message(&framed),
            Err(WireError::BadPayload(T_HELLO))
        );
    }

    #[test]
    fn filter_errors_name_the_opt_in_notice_kinds_they_accept() {
        // `notification` etc. are accepted filter values, so a typo's error
        // must list them alongside the observer kinds.
        let error = FeedFilter::parse(Some("notifcation"), None, false).unwrap_err();
        let message = error.to_string();
        for kind in NOTICE_KINDS {
            assert!(message.contains(kind), "{message:?}");
        }
        for error in [FeedFilterError::EmptyKind, FeedFilterError::TooManyKinds] {
            let message = error.to_string();
            for kind in OBSERVER_KINDS.iter().chain(NOTICE_KINDS) {
                assert!(message.contains(kind), "{message:?}");
            }
        }
    }

    #[test]
    fn feed_filter_handles_unkeyed_frames_and_lag_opt_in() {
        let filter = FeedFilter::parse(Some("sessions"), Some("s"), true).unwrap();
        assert!(filter.signal_lag);
        assert!(filter.matches(&EventFrame::Sessions));
        assert!(!filter.matches(&EventFrame::Lagged { missed: 3 }));
    }
}
