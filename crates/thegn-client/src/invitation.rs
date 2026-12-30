//! Pairing invitation parsing for Iroh clients (native only, `iroh` feature).
//!
//! An invitation is JSON, or `thegn-invite:` followed by the compact JSON (the
//! form `thegn pair direct new --qr` prints) or by base64url JSON (the legacy
//! QR form). Schema (M-REL-5): `{v?, endpoint_id, addresses?, relay_urls?,
//! code, label?}`. An omitted version means v1, which cannot carry relay URLs.

use std::fmt;
use std::net::SocketAddr;
use std::str::FromStr;

use base64::Engine as _;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, URL_SAFE_NO_PAD};

/// Largest invitation text accepted, matching the desktop invitation contract.
pub const MAX_INVITE_BYTES: usize = 4 * 1024;
/// Prefix of the QR / text form of an invitation.
pub const INVITE_PREFIX: &str = "thegn-invite:";

/// Why an invitation was rejected. The message never contains the pairing code
/// or a relay URL's credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvitationError(String);

impl fmt::Display for InvitationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvitationError {}

fn reject<T>(message: impl Into<String>) -> Result<T, InvitationError> {
    Err(InvitationError(message.into()))
}

/// A parsed, validated invitation.
#[derive(Clone, PartialEq, Eq)]
pub struct Invitation {
    pub endpoint_id: String,
    pub addresses: Vec<SocketAddr>,
    pub relay_urls: Vec<String>,
    pub code: String,
    pub label: String,
}

impl fmt::Debug for Invitation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Invitation")
            .field("endpoint_id", &self.endpoint_id)
            .field("addresses", &self.addresses)
            .field("relay_urls", &self.relay_urls)
            .field("code", &"[REDACTED]")
            .field("label", &self.label)
            .finish()
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WireInvitation {
    #[serde(default = "default_invitation_version")]
    v: u64,
    endpoint_id: String,
    #[serde(default)]
    addresses: Vec<String>,
    #[serde(default)]
    relay_urls: Vec<String>,
    code: String,
    #[serde(default)]
    label: String,
}

fn default_invitation_version() -> u64 {
    1
}

/// Parse invitation text: JSON, or `thegn-invite:` followed by JSON or base64url JSON.
pub fn parse_invitation(text: &str) -> Result<Invitation, InvitationError> {
    if text.len() > MAX_INVITE_BYTES {
        return reject(format!("invitation exceeds {MAX_INVITE_BYTES} bytes"));
    }
    let input = text.trim_ascii();
    let decoded;
    let json: &[u8] = match input.strip_prefix(INVITE_PREFIX) {
        // The current host's QR text: the compact JSON itself.
        Some(rest) if rest.trim_ascii_start().starts_with('{') => rest.as_bytes(),
        Some(rest) => {
            decoded = decode_base64url(rest)?;
            decoded.as_slice()
        }
        None => input.as_bytes(),
    };
    let wire: WireInvitation = match serde_json::from_slice(json) {
        Ok(wire) => wire,
        // Never the serde message: it can echo field values (relay URL
        // credentials, the pairing code).
        Err(error) => {
            return reject(format!(
                "invalid invitation JSON ({:?} error at line {} column {})",
                error.classify(),
                error.line(),
                error.column()
            ));
        }
    };
    let version = wire.v;
    if !matches!(version, 1 | 2) {
        return reject(format!("unsupported invitation version {version}"));
    }
    let endpoint_id = wire.endpoint_id;
    if iroh::EndpointId::from_str(&endpoint_id).is_err() {
        return reject("invalid invitation endpoint ID");
    }
    let code = wire.code;
    if code.is_empty() {
        return reject("invitation has no pairing code");
    }

    let mut addresses = Vec::new();
    for (index, address) in wire.addresses.into_iter().enumerate() {
        let Ok(socket) = SocketAddr::from_str(&address) else {
            return reject(format!("invalid direct socket address at index {index}"));
        };
        if socket.ip().is_unspecified() || socket.port() == 0 {
            return reject("invitation address must have a concrete IP and port");
        }
        addresses.push(socket);
    }
    if version == 1 && !wire.relay_urls.is_empty() {
        return reject("version 1 invitations cannot carry relay URLs");
    }
    let mut relay_urls = Vec::new();
    for (index, raw) in wire.relay_urls.into_iter().enumerate() {
        relay_urls.push(relay_url(index, &raw)?.to_string());
    }
    if addresses.is_empty() && relay_urls.is_empty() {
        return reject("invitation has neither a direct address nor a relay URL");
    }
    Ok(Invitation {
        endpoint_id,
        addresses,
        relay_urls,
        code,
        label: wire.label,
    })
}

fn decode_base64url(text: &str) -> Result<Vec<u8>, InvitationError> {
    let padded = GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    let Ok(bytes) = URL_SAFE_NO_PAD
        .decode(text)
        .or_else(|_| padded.decode(text))
    else {
        return reject("invitation text form is not base64url");
    };
    if bytes.len() > MAX_INVITE_BYTES {
        return reject(format!("invitation exceeds {MAX_INVITE_BYTES} bytes"));
    }
    Ok(bytes)
}

fn is_valid_relay_url(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

/// The one path from invitation text to an Iroh relay address. The rules are
/// checked before Iroh sees the URL, which may log it: [`Invitation`]'s fields
/// are public, so a parsed value can have changed since.
fn relay_url(index: usize, raw: &str) -> Result<iroh::RelayUrl, InvitationError> {
    if is_valid_relay_url(raw)
        && let Ok(url) = iroh::RelayUrl::from_str(raw)
    {
        return Ok(url);
    }
    reject(format!("invalid relay URL at index {index}"))
}

/// Relay mode for the client endpoint: a custom map of exactly the
/// invitation's relays, or disabled when it has none.
pub fn relay_mode_for(inv: &Invitation) -> Result<iroh::endpoint::RelayMode, InvitationError> {
    use iroh::endpoint::RelayMode;
    if inv.relay_urls.is_empty() {
        return Ok(RelayMode::Disabled);
    }
    let mut urls = Vec::with_capacity(inv.relay_urls.len());
    for (index, raw) in inv.relay_urls.iter().enumerate() {
        urls.push(relay_url(index, raw)?);
    }
    Ok(RelayMode::Custom(
        urls.into_iter().collect::<iroh::RelayMap>(),
    ))
}

/// Dial target: the invitation's IP addresses plus its relay URLs.
pub fn endpoint_addr_for(inv: &Invitation) -> Result<iroh::EndpointAddr, InvitationError> {
    let Ok(id) = iroh::EndpointId::from_str(&inv.endpoint_id) else {
        return reject("invalid invitation endpoint ID");
    };
    let mut addrs: Vec<iroh::TransportAddr> = inv
        .addresses
        .iter()
        .map(|a| iroh::TransportAddr::Ip(*a))
        .collect();
    for (index, raw) in inv.relay_urls.iter().enumerate() {
        addrs.push(iroh::TransportAddr::Relay(relay_url(index, raw)?));
    }
    Ok(iroh::EndpointAddr::from_parts(id, addrs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn endpoint_id() -> String {
        iroh::SecretKey::from_bytes(&[3; 32]).public().to_string()
    }

    fn v2_json() -> String {
        json!({
            "v": 2,
            "endpoint_id": endpoint_id(),
            "addresses": [],
            "relay_urls": ["https://relay.example/"],
            "code": "c",
            "label": "l",
        })
        .to_string()
    }

    fn v1_json() -> String {
        json!({
            "endpoint_id": endpoint_id(),
            "addresses": ["192.0.2.1:4433"],
            "code": "c",
        })
        .to_string()
    }

    #[test]
    fn parses_v2_invitation_with_relay() {
        let inv = parse_invitation(&v2_json()).unwrap();
        assert_eq!(inv.endpoint_id, endpoint_id());
        assert!(inv.addresses.is_empty());
        assert_eq!(inv.relay_urls, vec!["https://relay.example/".to_owned()]);
        assert_eq!(inv.code, "c");
        assert_eq!(inv.label, "l");
        match relay_mode_for(&inv).unwrap() {
            iroh::endpoint::RelayMode::Custom(map) => assert_eq!(map.len(), 1),
            other => panic!("expected custom relay mode, got {other:?}"),
        }
        let addr = endpoint_addr_for(&inv).unwrap();
        assert_eq!(addr.relay_urls().count(), 1);

        let inv = parse_invitation(&v1_json()).unwrap();
        assert_eq!(inv.addresses, vec!["192.0.2.1:4433".parse().unwrap()]);
        assert!(matches!(
            relay_mode_for(&inv).unwrap(),
            iroh::endpoint::RelayMode::Disabled
        ));

        let neither = json!({ "endpoint_id": endpoint_id(), "code": "c" }).to_string();
        assert!(parse_invitation(&neither).is_err());
        let unspecified = json!({
            "endpoint_id": endpoint_id(), "addresses": ["0.0.0.0:1"], "code": "c",
        })
        .to_string();
        assert!(parse_invitation(&unspecified).is_err());
    }

    #[test]
    fn parses_v1_without_version_and_rejects_v1_relay() {
        let inv = parse_invitation(&v1_json()).unwrap();
        assert!(inv.relay_urls.is_empty());
        let with_relay = json!({
            "endpoint_id": endpoint_id(), "relay_urls": ["https://relay.example/"], "code": "c",
        })
        .to_string();
        assert!(parse_invitation(&with_relay).is_err());
        let explicit_v1 = with_relay.replace('{', "{\"v\":1,");
        assert!(parse_invitation(&explicit_v1).is_err());
    }

    #[test]
    fn invitation_size_limit_is_checked_before_trimming() {
        let json = v1_json();
        let at_limit = format!("{json}{}", " ".repeat(MAX_INVITE_BYTES - json.len()));
        assert_eq!(at_limit.len(), MAX_INVITE_BYTES);
        assert!(parse_invitation(&at_limit).is_ok());
        assert!(parse_invitation(&format!("{at_limit} ")).is_err());
        let encoded = URL_SAFE_NO_PAD.encode(json);
        let qr = format!("{INVITE_PREFIX}{encoded}");
        let at_qr_limit = format!("{qr}{}", " ".repeat(MAX_INVITE_BYTES - qr.len()));
        assert!(parse_invitation(&at_qr_limit).is_ok());
        assert!(parse_invitation(&format!("{at_qr_limit} ")).is_err());
    }

    #[test]
    fn rejects_unknown_duplicate_and_invalid_invitation_fields() {
        let base = v1_json();
        assert!(parse_invitation(&base.replace('{', "{\"unknown\":true,")).is_err());
        assert!(parse_invitation(&base.replace('{', "{\"code\":\"other\",")).is_err());
        for invalid in [
            base.replace('{', "{\"v\":null,"),
            base.replace('{', "{\"v\":3,"),
            base.replace("\"code\":\"c\"", "\"code\":null"),
            base.replace("\"addresses\":[", "\"addresses\":null,\"unused\":["),
            base.replace("\"addresses\":[", "\"addresses\":[null,"),
            base.replace("\"endpoint_id\":", "\"endpoint_id\":null,\"unused\":"),
        ] {
            assert!(parse_invitation(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn parses_current_host_qr_text_with_compact_json() {
        let json = v2_json();
        let from_json = parse_invitation(&json).unwrap();
        assert_eq!(from_json.relay_urls.len(), 1);
        let current = format!("{INVITE_PREFIX}{json}");
        assert_eq!(parse_invitation(&current).unwrap(), from_json);
        assert_eq!(
            parse_invitation(&format!("  {current}\n")).unwrap(),
            from_json
        );
        let legacy = format!("{INVITE_PREFIX}{}", URL_SAFE_NO_PAD.encode(json.as_bytes()));
        assert_eq!(parse_invitation(&legacy).unwrap(), from_json);
    }

    #[test]
    fn errors_never_expose_secrets_from_malformed_input() {
        let id = endpoint_id();
        let with =
            |fields: &str| format!(r#"{{"endpoint_id":"{id}","code":"pair-secret",{fields}}}"#);
        for text in [
            with(r#""v":2,"relay_urls":"https://user:secret@relay.example/""#),
            with(r#""v":2,"relay_urls":[1]"#),
            with(r#""addresses":["secret-host:1"]"#),
            with(r#""secret":1"#),
        ] {
            let err = parse_invitation(&text).unwrap_err();
            for shown in [err.to_string(), format!("{err:?}")] {
                assert!(!shown.contains("secret"), "{shown}");
            }
        }
        let err = parse_invitation(&with(r#""addresses":["secret-host:1"]"#)).unwrap_err();
        assert!(err.to_string().contains("index 0"), "{err}");
    }

    #[test]
    fn parses_qr_text_form() {
        let json = v2_json();
        let from_json = parse_invitation(&json).unwrap();
        let encoded = URL_SAFE_NO_PAD.encode(json.as_bytes());
        let text = format!("  \n{INVITE_PREFIX}{encoded}\n ");
        assert_eq!(parse_invitation(&text).unwrap(), from_json);
        let padded = base64::engine::general_purpose::URL_SAFE.encode(json.as_bytes());
        assert_eq!(
            parse_invitation(&format!("{INVITE_PREFIX}{padded}")).unwrap(),
            from_json
        );
        assert!(parse_invitation("thegn-invite:!!!not base64!!!").is_err());
        let not_json = URL_SAFE_NO_PAD.encode(b"hello");
        assert!(parse_invitation(&format!("{INVITE_PREFIX}{not_json}")).is_err());
    }

    #[test]
    fn rejects_invitation_with_credentialed_relay() {
        for url in [
            "http://relay.example/",
            "https://relay.example/#fragment",
            "https://user:secret@relay.example",
            "https://relay.example/?token=x",
        ] {
            let text = json!({
                "v": 2, "endpoint_id": endpoint_id(), "relay_urls": [url], "code": "c",
            })
            .to_string();
            let err = parse_invitation(&text).unwrap_err().to_string();
            assert!(err.contains("index 0"), "{err}");
            assert!(!err.contains("secret"), "{err}");
        }
    }

    #[test]
    fn invitation_debug_redacts_pairing_code() {
        let invite = v2_json().replace("\"code\":\"c\"", "\"code\":\"pair-secret\"");
        let debug = format!("{:?}", parse_invitation(&invite).unwrap());
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("pair-secret"));
    }
}
