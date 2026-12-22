//! Guest wire framing shared by nodes and control planes.

use hmac::{Hmac, KeyInit, Mac};
use prost::Message;
use prost::encoding::{WireType, encode_key, encode_varint};
use sha2::Sha256;
use std::collections::HashSet;
use std::io::{self, Read, Write};

include!(concat!(env!("OUT_DIR"), "/thegn.guest.v0.rs"));

pub const PROTOCOL_CURRENT: u32 = 1;
pub const PROTOCOL_PREVIOUS: u32 = 0;
pub const SUPPORTED_PROTOCOLS: [u32; 2] = [PROTOCOL_CURRENT, PROTOCOL_PREVIOUS];
pub const SPEC_V0: &str = "thegn.dev/jobs/v0";
/// Bootstrap bound before either peer has advertised a limit.
pub const MAX_FRAME_BYTES: u32 = 1024 * 1024;
const ASSIGNMENT_AUTH_BYTES: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Negotiated {
    pub protocol_version: u32,
    pub spec_version: String,
    pub capabilities: Vec<String>,
    pub max_frame_bytes: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilityMismatch {
    pub field: String,
    pub detail: String,
}

impl Hello {
    /// Select the newest shared protocol and report every incompatible field.
    pub fn negotiate(&self, local: &Hello) -> Result<Negotiated, Vec<CapabilityMismatch>> {
        let mut mismatches = Vec::new();
        // Walk the fixed supported set so peer-controlled lists are each
        // scanned a constant number of times, never once per peer entry.
        let protocol_version = SUPPORTED_PROTOCOLS
            .iter()
            .copied()
            .filter(|version| {
                self.protocol_versions.contains(version)
                    && local.protocol_versions.contains(version)
            })
            .max();
        if protocol_version.is_none() {
            mismatches.push(CapabilityMismatch {
                field: "protocol_versions".into(),
                detail: format!(
                    "peer {:?}, local {:?}",
                    self.protocol_versions, local.protocol_versions
                ),
            });
        }
        let offers_spec = |hello: &Hello| hello.spec_versions.iter().any(|v| v == SPEC_V0);
        let spec_version = (offers_spec(self) && offers_spec(local)).then(|| SPEC_V0.to_owned());
        if spec_version.is_none() {
            mismatches.push(CapabilityMismatch {
                field: "spec_versions".into(),
                detail: format!(
                    "peer {:?}, local {:?}",
                    self.spec_versions, local.spec_versions
                ),
            });
        }
        let missing = missing_capabilities(&local.capabilities, &self.capabilities);
        if !missing.is_empty() {
            mismatches.push(CapabilityMismatch {
                field: "capabilities".into(),
                detail: format!("missing {}", missing.join(", ")),
            });
        }
        if self.agent_version.trim().is_empty() {
            mismatches.push(CapabilityMismatch {
                field: "agent_version".into(),
                detail: "must not be empty".into(),
            });
        }
        let max_frame_bytes = self
            .max_frame_bytes
            .min(local.max_frame_bytes)
            .min(MAX_FRAME_BYTES);
        if max_frame_bytes == 0 {
            mismatches.push(CapabilityMismatch {
                field: "max_frame_bytes".into(),
                detail: "the negotiated limit must be nonzero".into(),
            });
        }
        if !mismatches.is_empty() {
            return Err(mismatches);
        }
        Ok(Negotiated {
            protocol_version: protocol_version.expect("validated above"),
            spec_version: spec_version.expect("validated above"),
            capabilities: local.capabilities.clone(),
            max_frame_bytes,
        })
    }

    /// Returns the frame limit agreed by a v0 host and this peer.
    pub fn negotiate_v0(&self, local_limit: u32) -> io::Result<u32> {
        if !self.protocol_versions.contains(&PROTOCOL_PREVIOUS)
            || !self.spec_versions.iter().any(|version| version == SPEC_V0)
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no common guest protocol and job spec version",
            ));
        }
        let limit = self.max_frame_bytes.min(local_limit).min(MAX_FRAME_BYTES);
        if limit == 0 || self.agent_version.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid guest hello",
            ));
        }
        Ok(limit)
    }
}

/// Above this many pairwise comparisons, index the peer list in a hash set.
const LINEAR_CAPABILITY_SCAN_LIMIT: usize = 64;

/// Local capabilities the peer did not advertise, in local order.
///
/// The peer list is attacker-sized (up to a full frame of entries), so large
/// inputs are matched through a set to keep the work linear in both lengths.
fn missing_capabilities(local: &[String], peer: &[String]) -> Vec<String> {
    if local.len().saturating_mul(peer.len()) <= LINEAR_CAPABILITY_SCAN_LIMIT {
        return local
            .iter()
            .filter(|capability| !peer.contains(capability))
            .cloned()
            .collect();
    }
    let peer: HashSet<&str> = peer.iter().map(String::as_str).collect();
    local
        .iter()
        .filter(|capability| !peer.contains(capability.as_str()))
        .cloned()
        .collect()
}

/// Sign the assignment's canonical prost encoding with HMAC-SHA256.
pub fn sign_assignment(assignment: &mut Assignment, key: &[u8]) -> io::Result<()> {
    validate_assignment(assignment)?;
    validate_key(key)?;
    let mac = assignment_mac(assignment, key)?;
    assignment.authenticator = mac.finalize().into_bytes().to_vec();
    Ok(())
}

/// Reject identity/lease errors, forged or malformed authenticators, and
/// assignments whose lease has expired.
///
/// `now_ms` is the caller's clock in the same epoch as `lease_deadline_ms`
/// (Unix milliseconds). An assignment is accepted only while
/// `now_ms < lease_deadline_ms`, so a captured assignment cannot be replayed
/// after its lease ends. Replay before the deadline is still possible; the
/// authority's worker/epoch fencing rejects stale work in that window.
pub fn verify_assignment(assignment: &Assignment, key: &[u8], now_ms: u64) -> io::Result<()> {
    validate_assignment(assignment)?;
    validate_key(key)?;
    if assignment.authenticator.len() != ASSIGNMENT_AUTH_BYTES {
        return Err(invalid("assignment.authenticator: expected HMAC-SHA256"));
    }
    assignment_mac(assignment, key)?
        .verify_slice(&assignment.authenticator)
        .map_err(|_| invalid("assignment.authenticator: verification failed"))?;
    if now_ms >= assignment.lease_deadline_ms {
        return Err(invalid("assignment.lease_deadline_ms: lease expired"));
    }
    Ok(())
}

/// HMAC-SHA256 state fed with the assignment's canonical prost encoding as if
/// `authenticator` (field 6) were empty, streamed from borrowed fields so no
/// copy of the assignment or its encoding is allocated.
fn assignment_mac(assignment: &Assignment, key: &[u8]) -> io::Result<Hmac<Sha256>> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key).map_err(|_| invalid("invalid assignment key"))?;
    // Mirror prost's proto3 encoding: fields in tag order, defaults omitted.
    for (tag, value) in [
        (1, &assignment.run_id),
        (2, &assignment.attempt_id),
        (3, &assignment.worker_id),
    ] {
        if !value.is_empty() {
            mac_field_header(&mut mac, tag, WireType::LengthDelimited, value.len() as u64);
            mac.update(value.as_bytes());
        }
    }
    for (tag, value) in [(4, assignment.epoch), (5, assignment.lease_deadline_ms)] {
        if value != 0 {
            mac_field_header(&mut mac, tag, WireType::Varint, value);
        }
    }
    Ok(mac)
}

/// Feed a field key followed by one varint (a length or a scalar value).
fn mac_field_header(mac: &mut Hmac<Sha256>, tag: u32, wire_type: WireType, varint: u64) {
    // Two varints of at most 10 bytes each.
    const HEADER_BYTES: usize = 20;
    let mut header = [0u8; HEADER_BYTES];
    let mut cursor = &mut header[..];
    encode_key(tag, wire_type, &mut cursor);
    encode_varint(varint, &mut cursor);
    let written = HEADER_BYTES - cursor.len();
    mac.update(&header[..written]);
}

fn validate_assignment(assignment: &Assignment) -> io::Result<()> {
    if assignment.run_id.trim().is_empty()
        || assignment.attempt_id.trim().is_empty()
        || assignment.worker_id.trim().is_empty()
        || assignment.epoch == 0
        || assignment.lease_deadline_ms == 0
    {
        return Err(invalid("assignment identity and lease fields must be set"));
    }
    Ok(())
}

fn validate_key(key: &[u8]) -> io::Result<()> {
    if key.len() < ASSIGNMENT_AUTH_BYTES {
        return Err(invalid("assignment key must contain at least 32 bytes"));
    }
    Ok(())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn check_frame(size: usize, limit: u32) -> io::Result<()> {
    if size == 0 || size > limit.min(MAX_FRAME_BYTES) as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "guest frame length outside allowed range",
        ));
    }
    Ok(())
}

/// Write the length-prefixed header and protobuf payload from one contiguous
/// buffer with a single `write_all` call. An I/O error may still leave a partial
/// frame in the underlying writer; callers sharing a writer must serialize
/// access themselves.
pub fn write_frame(writer: &mut impl Write, message: &Envelope, limit: u32) -> io::Result<()> {
    let size = message.encoded_len();
    check_frame(size, limit)?;
    let mut frame = Vec::with_capacity(4 + size);
    frame.extend_from_slice(&(size as u32).to_be_bytes());
    message
        .encode(&mut frame)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    writer.write_all(&frame)
}

pub fn read_frame(reader: &mut impl Read, limit: u32) -> io::Result<Envelope> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let size = u32::from_be_bytes(header) as usize;
    check_frame(size, limit)?;
    let mut payload = vec![0; size];
    reader.read_exact(&mut payload)?;
    let message = Envelope::decode(&*payload)?;
    if message.body.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unknown or absent guest message",
        ));
    }
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn missing_capabilities_agrees_across_linear_and_set_paths() {
        let local = caps(&["services", "pty", "logs", "pty"]);
        let small_peer = caps(&["logs", "services"]);
        assert_eq!(
            missing_capabilities(&local, &small_peer),
            caps(&["pty", "pty"])
        );
        let mut large_peer: Vec<String> = (0..1_000).map(|i| format!("x{i}")).collect();
        large_peer.extend(small_peer);
        assert!(local.len() * large_peer.len() > LINEAR_CAPABILITY_SCAN_LIMIT);
        assert_eq!(
            missing_capabilities(&local, &large_peer),
            caps(&["pty", "pty"])
        );
        assert!(missing_capabilities(&[], &large_peer).is_empty());
    }

    #[test]
    fn negotiate_picks_newest_protocol_shared_with_supported_set() {
        let hello = |protocols: Vec<u32>| Hello {
            agent_version: "a".into(),
            protocol_versions: protocols,
            spec_versions: vec![SPEC_V0.into()],
            capabilities: Vec::new(),
            max_frame_bytes: 1024,
        };
        let local = hello(vec![PROTOCOL_PREVIOUS, PROTOCOL_CURRENT, 42]);
        let peer = hello(vec![42, PROTOCOL_CURRENT, PROTOCOL_PREVIOUS]);
        assert_eq!(
            peer.negotiate(&local).unwrap().protocol_version,
            PROTOCOL_CURRENT
        );
        let peer = hello(vec![42]);
        assert!(peer.negotiate(&local).is_err());
    }
}
