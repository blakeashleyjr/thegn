//! Versioned wire format for direct Iroh control invitations.
//!
//! This format lives in core until M-CORE-1 moves it to `thegn-proto` (D-10).

use base64::Engine as _;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, URL_SAFE_NO_PAD};
use base64::engine::{DecodePaddingMode, general_purpose};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use url::Url;

pub const INVITATION_VERSION: u64 = 2;
pub const MAX_INVITATION_BYTES: usize = 4 * 1024;
pub const QR_PREFIX: &str = "thegn-invite:";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Invitation {
    pub v: u64,
    pub endpoint_id: String,
    pub addresses: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub relay_urls: Vec<String>,
    pub code: String,
    pub label: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    #[serde(default)]
    v: Option<u64>,
    endpoint_id: String,
    #[serde(default)]
    addresses: Vec<String>,
    #[serde(default)]
    relay_urls: Vec<String>,
    code: String,
    #[serde(default)]
    label: String,
}

impl Invitation {
    pub fn new(
        endpoint_id: String,
        addresses: Vec<String>,
        relay_urls: Vec<String>,
        code: String,
        label: String,
    ) -> Result<Self, String> {
        let invitation = Self {
            v: INVITATION_VERSION,
            endpoint_id,
            addresses,
            relay_urls,
            code,
            label,
        };
        invitation.validate()?;
        Ok(invitation)
    }

    fn validate(&self) -> Result<(), String> {
        if self.endpoint_id.is_empty() {
            return Err("invitation endpoint ID must not be empty".into());
        }
        if self.code.is_empty() {
            return Err("invitation code must not be empty".into());
        }
        if self.addresses.is_empty() && self.relay_urls.is_empty() {
            return Err("an invitation needs at least one address or relay URL".into());
        }
        if self.v == 1 && !self.relay_urls.is_empty() {
            return Err("version 1 invitations cannot carry relay URLs".into());
        }
        for address in &self.addresses {
            let socket = address
                .parse::<SocketAddr>()
                .map_err(|_| format!("invalid direct socket address {address:?}"))?;
            if socket.ip().is_unspecified() || socket.port() == 0 {
                return Err("direct invitation addresses need a concrete IP and port".into());
            }
        }
        for relay_url in &self.relay_urls {
            let valid = Url::parse(relay_url)
                .map(|url| url.scheme() == "https" && url.host_str().is_some())
                .unwrap_or(false);
            if !valid {
                return Err(format!("relay URL {relay_url:?} must be an https URL"));
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> String {
        match serde_json::to_string(self) {
            Ok(json) => json,
            // All fields are JSON strings and serde_json's String formatter is
            // infallible; retain the infallible wire API if that ever changes.
            Err(_) => String::new(),
        }
    }

    pub fn qr_text(&self) -> String {
        format!("{QR_PREFIX}{}", URL_SAFE_NO_PAD.encode(self.encode()))
    }

    pub fn parse(input: &[u8]) -> Result<Self, String> {
        if input.len() > MAX_INVITATION_BYTES {
            return Err("invitation exceeds 4 KiB".into());
        }
        let input = input.trim_ascii();
        let decoded;
        let json = if input.starts_with(QR_PREFIX.as_bytes()) {
            let encoded = &input[QR_PREFIX.len()..];
            let padded = GeneralPurpose::new(
                &general_purpose::URL_SAFE,
                GeneralPurposeConfig::new()
                    .with_decode_padding_mode(DecodePaddingMode::Indifferent),
            );
            decoded = URL_SAFE_NO_PAD
                .decode(encoded)
                .or_else(|_| padded.decode(encoded))
                .map_err(|_| "invitation QR text is not valid base64url".to_owned())?;
            if decoded.len() > MAX_INVITATION_BYTES {
                return Err("invitation exceeds 4 KiB".into());
            }
            decoded.as_slice()
        } else {
            input
        };
        let value: serde_json::Value =
            serde_json::from_slice(json).map_err(|error| format!("parse invitation: {error}"))?;
        let version = match value.get("v") {
            None => 1,
            Some(value) => value
                .as_u64()
                .ok_or_else(|| "invitation version must be a number".to_owned())?,
        };
        if version != 1 && version != INVITATION_VERSION {
            return Err(format!(
                "invitation version {version} is not supported (this thegn reads versions 1 and 2)"
            ));
        }
        let wire: Wire =
            serde_json::from_value(value).map_err(|error| format!("parse invitation: {error}"))?;
        let invitation = Self {
            v: wire.v.unwrap_or(1),
            endpoint_id: wire.endpoint_id,
            addresses: wire.addresses,
            relay_urls: wire.relay_urls,
            code: wire.code,
            label: wire.label,
        };
        invitation.validate()?;
        Ok(invitation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V1: &str = r#"{"endpoint_id":"peer-id","addresses":["192.0.2.7:4567"],"code":"tgc1_x","label":"laptop"}"#;

    fn v2() -> Invitation {
        Invitation::new(
            "peer-id".into(),
            Vec::new(),
            vec!["https://relay.example.com/".into()],
            "tgc1_x".into(),
            "phone".into(),
        )
        .unwrap()
    }

    #[test]
    fn v1_file_without_version_still_parses() {
        let invite = Invitation::parse(V1.as_bytes()).unwrap();
        assert_eq!(invite.v, 1);
        assert!(invite.relay_urls.is_empty());
        assert_eq!(invite.addresses, ["192.0.2.7:4567"]);
        assert_eq!(invite.label, "laptop");
    }

    #[test]
    fn v2_round_trips_relay_urls() {
        let invite = v2();
        let encoded = invite.encode();
        assert_eq!(Invitation::parse(encoded.as_bytes()).unwrap(), invite);
        assert!(encoded.contains("\"v\":2"));
        assert!(!encoded.contains('\n'));
    }

    #[test]
    fn unknown_version_is_refused_with_its_number() {
        for version in [0, 3] {
            let input =
                format!(r#"{{"v":{version},"future":1,"endpoint_id":"peer-id","code":"tgc1_x"}}"#);
            let error = Invitation::parse(input.as_bytes()).unwrap_err();
            assert!(error.contains(&version.to_string()));
            assert!(error.contains("version"));
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        let error = Invitation::parse(
            br#"{"v":2,"endpoint_id":"peer-id","addresses":["192.0.2.7:4567"],"code":"tgc1_x","unexpected":true}"#,
        )
        .unwrap_err();
        assert!(error.contains("unexpected"));
    }

    #[test]
    fn needs_an_address_or_a_relay() {
        let error = Invitation::new(
            "peer-id".into(),
            Vec::new(),
            Vec::new(),
            "tgc1_x".into(),
            String::new(),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "an invitation needs at least one address or relay URL"
        );
        let v1_relay = br#"{"endpoint_id":"peer-id","addresses":["192.0.2.7:4567"],"relay_urls":["https://relay.example.com/"],"code":"tgc1_x"}"#;
        assert!(
            Invitation::parse(v1_relay)
                .unwrap_err()
                .contains("version 1")
        );
        let http_relay = br#"{"v":2,"endpoint_id":"peer-id","relay_urls":["http://relay.example.com"],"code":"tgc1_x"}"#;
        assert!(
            Invitation::parse(http_relay)
                .unwrap_err()
                .contains("https URL")
        );
    }

    #[test]
    fn qr_text_form_round_trips() {
        let invite = v2();
        let qr = invite.qr_text();
        assert!(qr.starts_with(QR_PREFIX));
        assert!(
            qr[QR_PREFIX.len()..]
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        );
        assert_eq!(Invitation::parse(qr.as_bytes()).unwrap(), invite);
        assert_eq!(
            Invitation::parse(format!("{qr}\n").as_bytes()).unwrap(),
            invite
        );
    }

    #[test]
    fn oversize_input_is_refused() {
        let oversized = vec![b' '; MAX_INVITATION_BYTES + 1];
        assert!(Invitation::parse(&oversized).unwrap_err().contains("4 KiB"));
        let padded = format!("{}{}", V1, " ".repeat(MAX_INVITATION_BYTES - V1.len()));
        assert_eq!(padded.len(), MAX_INVITATION_BYTES);
        assert_eq!(Invitation::parse(padded.as_bytes()).unwrap().v, 1);
    }
}
