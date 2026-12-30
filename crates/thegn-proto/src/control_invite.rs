//! Versioned wire format for direct Iroh control invitations.
//!
//! Owned by `thegn-proto` so clients parse invitations without `thegn-core`
//! (M-CORE-1, D-10). `thegn_core::control_invite` re-exports this module.

use base64::Engine as _;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use url::Url;

pub const INVITATION_VERSION: u64 = 2;
pub const MAX_INVITATION_BYTES: usize = 4 * 1024;
pub const QR_PREFIX: &str = "thegn-invite:";
/// QUIC ALPN for the Iroh control plane. The daemon's listener
/// (`thegn_svc::control::iroh`), the daemon-side client
/// (`thegn_svc::control::client`) and `thegn-client` all re-export this.
pub const CONTROL_ALPN: &[u8] = b"thegn/control/v1";

#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct Invitation {
    pub v: u64,
    pub endpoint_id: String,
    pub addresses: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub relay_urls: Vec<String>,
    pub code: String,
    pub label: String,
}

impl std::fmt::Debug for Invitation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Invitation")
            .field("v", &self.v)
            .field("endpoint_id", &self.endpoint_id)
            .field("addresses", &self.addresses)
            .field("relay_urls", &self.relay_urls)
            .field("code", &"[REDACTED]")
            .field("label", &self.label)
            .finish()
    }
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
        for (index, relay_url) in self.relay_urls.iter().enumerate() {
            if !is_valid_relay_url(relay_url) {
                return Err(format!(
                    "relay URL at index {index} must be an https URL without credentials, query, or fragment"
                ));
            }
        }
        let encoded =
            serde_json::to_vec(self).map_err(|_| "could not serialize invitation".to_owned())?;
        if encoded.len() > MAX_INVITATION_BYTES {
            return Err("invitation exceeds 4 KiB".into());
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<String, String> {
        let json =
            serde_json::to_string(self).map_err(|_| "could not serialize invitation".to_owned())?;
        if json.len() > MAX_INVITATION_BYTES {
            return Err("invitation exceeds 4 KiB".into());
        }
        Ok(json)
    }

    pub fn qr_text(&self) -> Result<String, String> {
        let encoded = format!("{QR_PREFIX}{}", self.encode()?);
        if encoded.len() > MAX_INVITATION_BYTES {
            return Err("invitation QR text exceeds 4 KiB".into());
        }
        Ok(encoded)
    }

    pub fn parse(input: &[u8]) -> Result<Self, String> {
        if input.len() > MAX_INVITATION_BYTES {
            return Err("invitation exceeds 4 KiB".into());
        }
        let input = input.trim_ascii();
        let decoded;
        let json = if input.starts_with(QR_PREFIX.as_bytes()) {
            let payload = &input[QR_PREFIX.len()..];
            if payload.starts_with(b"{") {
                payload
            } else {
                let padded = GeneralPurpose::new(
                    &base64::alphabet::URL_SAFE,
                    GeneralPurposeConfig::new()
                        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
                );
                decoded = URL_SAFE_NO_PAD
                    .decode(payload)
                    .or_else(|_| padded.decode(payload))
                    .map_err(|_| "invitation QR text is not valid base64url".to_owned())?;
                if decoded.len() > MAX_INVITATION_BYTES {
                    return Err("invitation exceeds 4 KiB".into());
                }
                decoded.as_slice()
            }
        } else {
            input
        };
        let value: serde_json::Value =
            serde_json::from_slice(json).map_err(|error| format!("parse invitation: {error}"))?;
        let object = value
            .as_object()
            .ok_or_else(|| "invitation must be a JSON object".to_owned())?;
        let version = match object.get("v") {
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
            serde_json::from_slice(json).map_err(|error| format!("parse invitation: {error}"))?;
        let decoded_version = wire.v.unwrap_or(1);
        if decoded_version != 1 && decoded_version != INVITATION_VERSION {
            return Err(format!(
                "invitation version {decoded_version} is not supported (this thegn reads versions 1 and 2)"
            ));
        }
        let invitation = Self {
            v: decoded_version,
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

/// Validate relay URLs before handing them to Iroh, which may include their
/// contents in diagnostics while normalizing them.
pub fn is_valid_relay_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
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
        let encoded = invite.encode().unwrap();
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
    fn non_object_and_duplicate_fields_are_refused() {
        for input in [
            br#"[2,"peer-id",["192.0.2.7:4567"],[],"tgc1_x","label"]"#.as_slice(),
            br#"{"v":2,"endpoint_id":"peer-id","addresses":["192.0.2.7:4567"],"code":"tgc1_x","code":"other"}"#.as_slice(),
            br#"{"v":2,"v":2,"endpoint_id":"peer-id","addresses":["192.0.2.7:4567"],"code":"tgc1_x"}"#.as_slice(),
        ] {
            assert!(Invitation::parse(input).is_err());
        }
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
        for url in [
            "https://user:secret@relay.example.com/",
            "https://relay.example.com/?token=secret",
        ] {
            let input = format!(
                r#"{{"v":2,"endpoint_id":"peer-id","relay_urls":["{url}"],"code":"tgc1_x"}}"#
            );
            let error = Invitation::parse(input.as_bytes()).unwrap_err();
            assert!(!error.contains("secret"));
        }
    }

    #[test]
    fn qr_text_form_round_trips() {
        let invite = v2();
        let qr = invite.qr_text().unwrap();
        assert!(qr.starts_with(QR_PREFIX));
        assert_eq!(&qr[QR_PREFIX.len()..], invite.encode().unwrap().as_str());
        assert_eq!(Invitation::parse(qr.as_bytes()).unwrap(), invite);
        assert_eq!(
            Invitation::parse(format!("{qr}\n").as_bytes()).unwrap(),
            invite
        );
    }

    #[test]
    fn legacy_base64url_qr_text_still_parses() {
        let invite = v2();
        let unpadded = format!(
            "{QR_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(invite.encode().unwrap())
        );
        assert_eq!(Invitation::parse(unpadded.as_bytes()).unwrap(), invite);
        let mut padded_json = invite.encode().unwrap();
        let padded_encoded = loop {
            let encoded = base64::engine::general_purpose::URL_SAFE.encode(&padded_json);
            if encoded.ends_with('=') {
                break encoded;
            }
            padded_json.push(' ');
        };
        let padded = format!("{QR_PREFIX}{padded_encoded}");
        assert!(padded.ends_with('='));
        assert_eq!(Invitation::parse(padded.as_bytes()).unwrap(), invite);
    }

    #[test]
    fn oversize_input_is_refused() {
        let oversized = vec![b' '; MAX_INVITATION_BYTES + 1];
        assert!(Invitation::parse(&oversized).unwrap_err().contains("4 KiB"));
        let padded = format!("{}{}", V1, " ".repeat(MAX_INVITATION_BYTES - V1.len()));
        assert_eq!(padded.len(), MAX_INVITATION_BYTES);
        assert_eq!(Invitation::parse(padded.as_bytes()).unwrap().v, 1);
    }

    #[test]
    fn generated_invitation_and_qr_text_respect_the_input_limit() {
        let mut label = String::new();
        let empty = Invitation::new(
            "peer-id".into(),
            vec!["192.0.2.7:4567".into()],
            Vec::new(),
            "tgc1_x".into(),
            label.clone(),
        )
        .unwrap();
        let empty_len = empty.encode().unwrap().len();
        label.push_str(&"x".repeat(MAX_INVITATION_BYTES - empty_len));
        let boundary = Invitation::new(
            "peer-id".into(),
            vec!["192.0.2.7:4567".into()],
            Vec::new(),
            "tgc1_x".into(),
            label.clone(),
        )
        .unwrap();
        let encoded = boundary.encode().unwrap();
        assert_eq!(encoded.len(), MAX_INVITATION_BYTES);
        assert_eq!(Invitation::parse(encoded.as_bytes()).unwrap(), boundary);
        assert!(boundary.qr_text().unwrap_err().contains("4 KiB"));

        label.push('x');
        assert!(
            Invitation::new(
                "peer-id".into(),
                vec!["192.0.2.7:4567".into()],
                Vec::new(),
                "tgc1_x".into(),
                label,
            )
            .unwrap_err()
            .contains("4 KiB")
        );
    }

    #[test]
    fn debug_redacts_invitation_code() {
        let invite = v2();
        let debug = format!("{invite:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("tgc1_x"));
        assert!(invite.encode().unwrap().contains("tgc1_x"));
        assert_eq!(
            invite.qr_text().unwrap(),
            format!("{QR_PREFIX}{}", invite.encode().unwrap())
        );
    }
}
