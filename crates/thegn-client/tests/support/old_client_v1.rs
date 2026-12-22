//! Frozen decoder contract for a client released with control wire v1 and the
//! forward-compatibility rules of R8 P0-4.
//!
//! This is a FROZEN COPY: it never calls the live decoder in `thegn-proto`
//! (a test asserts the source has no such reference), so a later change to the
//! live decoder cannot silently loosen what an installed client is held to.
//! Its rules are the ones that make additive evolution safe:
//!
//! - a frame with an unknown tag is skipped by its length prefix and the next
//!   frame is read (the length prefix is the resync mechanism);
//! - an unknown enum value in a REPLY decodes to an inert `Unknown` instead of
//!   failing the frame;
//! - unknown JSON fields are ignored;
//! - everything else (a known tag with a malformed payload, a truncated frame,
//!   trailing bytes, a payload over the cap) is a hard error.
//!
//! A new daemon frame or reply value therefore passes this decoder only if an
//! installed client could really read it.

#![allow(dead_code)] // Fields and variants are retained to freeze the old wire schema.

use serde::Deserialize;

const MAX_WIRE_PAYLOAD: usize = 1 << 20;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Scope {
    Read,
    Write,
    Git,
    Exec,
    Admin,
    #[serde(rename = "merge_add")]
    MergeAdd,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct Hello {
    proto: u32,
    server: String,
    scopes: Vec<Scope>,
    #[serde(default)]
    features: Vec<String>,
}

#[derive(Deserialize)]
struct PaneHeader {
    session: String,
    seq: u64,
    cols: Option<u16>,
    rows: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum LeaseKind {
    Opened,
    Refreshed,
    Released,
    Reaped,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct Lease {
    session: String,
    kind: LeaseKind,
    expires_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum PairingState {
    Requested,
    Approved,
    Revoked,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct Pairing {
    pairing_id: String,
    label: String,
    scope: String,
    state: PairingState,
}

#[derive(Deserialize)]
struct Exit {
    session: String,
    code: Option<i32>,
}

#[derive(Deserialize)]
struct Lagged {
    missed: u64,
}

#[derive(Deserialize)]
struct ViewSnapshot {
    topic: String,
    #[serde(default)]
    epoch: u64,
    #[serde(default)]
    incarnation: u64,
    rev: u64,
    schema: u32,
    #[serde(default)]
    stale: bool,
    stale_since_ms: Option<u64>,
}

#[derive(Deserialize)]
struct ViewDelta {
    topic: String,
    #[serde(default)]
    epoch: u64,
    #[serde(default)]
    incarnation: u64,
    base_rev: u64,
    rev: u64,
}

#[derive(Deserialize)]
struct ViewGone {
    topic: String,
    #[serde(default)]
    epoch: u64,
    #[serde(default)]
    incarnation: u64,
}

/// What the frozen client did with one complete frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decoded {
    /// A published tag whose payload decoded.
    Known(u8),
    /// A tag this client does not know, skipped by length.
    Skipped(u8),
}

/// Decode a byte stream of concatenated frames, as a raw-stream client reads
/// them: every frame must be complete, and an unknown one is skipped.
pub fn decode_stream(mut bytes: &[u8]) -> Result<Vec<Decoded>, &'static str> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        if bytes.len() < 5 {
            return Err("short frame header");
        }
        let len = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]) as usize;
        if len > MAX_WIRE_PAYLOAD {
            return Err("payload too large");
        }
        let end = 5usize.checked_add(len).ok_or("payload too large")?;
        if bytes.len() < end {
            return Err("incomplete frame or trailing bytes");
        }
        out.push(decode_message(&bytes[..end])?);
        bytes = &bytes[end..];
    }
    Ok(out)
}

/// Decode one complete frame according to the frozen client's rules.
pub fn decode_message(bytes: &[u8]) -> Result<Decoded, &'static str> {
    if bytes.len() < 5 {
        return Err("short frame header");
    }
    let tag = bytes[0];
    let len = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]) as usize;
    if len > MAX_WIRE_PAYLOAD {
        return Err("payload too large");
    }
    if bytes.len() != 5 + len {
        return Err("incomplete frame or trailing bytes");
    }
    let payload = &bytes[5..];
    match tag {
        0 => {
            let _decoded: Hello = json(payload)?;
        }
        1 | 2 => {
            if payload.len() < 2 {
                return Err("short pane header");
            }
            let hlen = u16::from_be_bytes([payload[0], payload[1]]) as usize;
            if payload.len() < 2 + hlen {
                return Err("short pane metadata");
            }
            let h: PaneHeader = json(&payload[2..2 + hlen])?;
            if tag == 1 && (h.cols.is_none() || h.rows.is_none()) {
                return Err("snapshot lacks dimensions");
            }
            let _decoded = h;
        }
        3 => {
            std::str::from_utf8(payload).map_err(|_| "activity is not UTF-8")?;
        }
        4 => {
            let _decoded: Lease = json(payload)?;
        }
        5 => {
            let _decoded: Pairing = json(payload)?;
        }
        6 => {
            if !payload.is_empty() {
                return Err("sessions payload is not empty");
            }
        }
        7 => {
            let _decoded: Exit = json(payload)?;
        }
        8 => {
            let _decoded: Lagged = json(payload)?;
        }
        // The view frames moved from 10-12 to 13-15 when the native client was
        // rebased onto main, whose SessionModel/LayoutDelta/FocusChanged own
        // 10-12. No client with the old numbering was released, so the break
        // is accepted and this frozen copy follows the new tags.
        13 => {
            let (h, _) = view::<ViewSnapshot>(payload)?;
            let _decoded = h;
        }
        14 => {
            let (h, _) = view::<ViewDelta>(payload)?;
            let _decoded = h;
        }
        15 => {
            let _decoded: ViewGone = json(payload)?;
        }
        _ => return Ok(Decoded::Skipped(tag)),
    }
    Ok(Decoded::Known(tag))
}

fn view<H: for<'de> Deserialize<'de>>(payload: &[u8]) -> Result<(H, &str), &'static str> {
    if payload.len() < 2 {
        return Err("short view header");
    }
    let hlen = u16::from_be_bytes([payload[0], payload[1]]) as usize;
    if payload.len() < 2 + hlen {
        return Err("short view metadata");
    }
    let header = json(&payload[2..2 + hlen])?;
    let body = std::str::from_utf8(&payload[2 + hlen..]).map_err(|_| "view body is not UTF-8")?;
    Ok((header, body))
}

fn json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, &'static str> {
    serde_json::from_slice(bytes).map_err(|_| "invalid JSON payload")
}
