//! Relay-aware Iroh control invitations and the relay policy a saved peer
//! profile keeps.
//!
//! `thegn pair direct redeem` turns an [`Invitation`] into a dial target and a
//! [`ProfileRelay`], pairs, and saves both; `thegn pair direct me` dials the
//! saved target under the saved policy. Both commands use these functions so
//! the in-process relay tests exercise the same path as the CLI.

use super::client::{ControlAddr, ControlClient, MeWithPath};
use super::iroh::RelayPolicy;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::str::FromStr as _;
use thegn_core::control_invite::{Invitation, is_valid_relay_url};

/// The relay policy a saved direct peer profile dials under.
///
/// An invitation lists the only relays its peer may use, so a profile never
/// holds the n0 default relays: it is either direct-only or limited to the
/// invitation's relay URLs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
pub enum ProfileRelay {
    /// No relays: only the invitation's direct IP addresses are dialled.
    #[default]
    Disabled,
    /// Only these relay URLs (non-empty, HTTPS, no credentials).
    Custom { urls: Vec<String> },
}

impl ProfileRelay {
    /// The policy for an invitation's relay URLs: `Disabled` when it lists
    /// none. Every URL is validated; errors name its index, never its text.
    ///
    /// # Errors
    ///
    /// Returns an error when a URL is not HTTPS or carries credentials, a query
    /// or a fragment.
    pub fn from_urls(urls: &[String]) -> Result<Self> {
        if urls.is_empty() {
            return Ok(Self::Disabled);
        }
        let relay = Self::Custom {
            urls: urls.to_vec(),
        };
        relay.policy()?;
        Ok(relay)
    }

    /// The relay URLs this policy permits (empty when relays are disabled).
    #[must_use]
    pub fn urls(&self) -> &[String] {
        match self {
            Self::Disabled => &[],
            Self::Custom { urls } => urls,
        }
    }

    /// The validated client policy. A saved profile is re-checked here, so an
    /// edited profile cannot add a credentialed relay URL.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty custom list or an invalid relay URL.
    pub fn policy(&self) -> Result<RelayPolicy> {
        match self {
            Self::Disabled => Ok(RelayPolicy::Disabled),
            Self::Custom { urls } => {
                anyhow::ensure!(
                    !urls.is_empty(),
                    "custom relay policy needs at least one relay URL"
                );
                urls.iter()
                    .enumerate()
                    .map(|(index, url)| parse_relay_url(index, url))
                    .collect::<Result<Vec<_>>>()
                    .map(RelayPolicy::Custom)
            }
        }
    }
}

fn parse_relay_url(index: usize, url: &str) -> Result<iroh::RelayUrl> {
    anyhow::ensure!(
        is_valid_relay_url(url),
        "invalid relay URL at index {index}: expected HTTPS without credentials, query, or fragment"
    );
    iroh::RelayUrl::from_str(url).map_err(|_| anyhow::anyhow!("invalid relay URL at index {index}"))
}

/// The dial target and relay policy for `invite`: its direct IP addresses and
/// relay URLs, and a policy that allows only those relays. A relay-only
/// invitation yields a target with no IP address.
///
/// # Errors
///
/// Returns an error for an invalid endpoint ID, a non-concrete socket address
/// or an invalid relay URL.
pub fn invitation_target(invite: &Invitation) -> Result<(iroh::EndpointAddr, ProfileRelay)> {
    let id = iroh::EndpointId::from_str(&invite.endpoint_id)
        .context("invalid invitation endpoint ID")?;
    let relay = ProfileRelay::from_urls(&invite.relay_urls)?;
    let mut addrs = Vec::with_capacity(invite.addresses.len() + invite.relay_urls.len());
    for address in &invite.addresses {
        let socket = std::net::SocketAddr::from_str(address)
            .with_context(|| format!("invalid direct socket address {address:?}"))?;
        anyhow::ensure!(
            !socket.ip().is_unspecified() && socket.port() != 0,
            "invitation address must have a concrete IP and port"
        );
        addrs.push(iroh::TransportAddr::Ip(socket));
    }
    for (index, url) in invite.relay_urls.iter().enumerate() {
        addrs.push(iroh::TransportAddr::Relay(parse_relay_url(index, url)?));
    }
    Ok((iroh::EndpointAddr::from_parts(id, addrs), relay))
}

/// A redeemed invitation: what a profile saves, plus the new token.
pub struct Redeemed {
    pub endpoint: iroh::EndpointAddr,
    pub relay: ProfileRelay,
    pub token: String,
    pub pairing_id: String,
    pub scopes: String,
}

impl std::fmt::Debug for Redeemed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redeemed")
            .field("endpoint", &self.endpoint)
            .field("relay", &self.relay)
            .field("token", &"[REDACTED]")
            .field("pairing_id", &self.pairing_id)
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// Redeem `invite`'s one-time code, dialling only its addresses and relays.
///
/// # Errors
///
/// Returns an error when the invitation is invalid, the peer cannot be
/// reached, the code is refused, or the reply omits a field.
pub async fn redeem(invite: &Invitation) -> Result<Redeemed> {
    let (endpoint, relay) = invitation_target(invite)?;
    let client = ControlClient::new(ControlAddr::Iroh {
        endpoint: endpoint.clone(),
        relay: relay.policy()?,
        token: String::new(),
    });
    let result = client.pair(&invite.code, &invite.label).await?;
    let field = |name: &str| {
        result
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .with_context(|| format!("pair response omitted {}", name.replace('_', " ")))
    };
    Ok(Redeemed {
        token: field("token")?,
        pairing_id: field("pairing_id")?,
        scopes: field("scopes")?,
        endpoint,
        relay,
    })
}

/// `GET /v1/me` on a saved peer, dialling under its saved relay policy.
///
/// # Errors
///
/// Returns an error when the saved policy is invalid, the target names a relay
/// the policy does not allow, or the request fails.
pub async fn me(
    endpoint: &iroh::EndpointAddr,
    relay: &ProfileRelay,
    token: String,
) -> Result<MeWithPath> {
    ControlClient::new(ControlAddr::Iroh {
        endpoint: endpoint.clone(),
        relay: relay.policy()?,
        token,
    })
    .me_with_path()
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer() -> String {
        iroh::SecretKey::from_bytes(&[7; 32]).public().to_string()
    }

    #[test]
    fn profile_relay_serializes_with_a_mode_tag() {
        assert_eq!(
            serde_json::to_value(ProfileRelay::Disabled).unwrap(),
            serde_json::json!({"mode": "disabled"})
        );
        let custom = ProfileRelay::Custom {
            urls: vec!["https://relay.example.com/".into()],
        };
        let value = serde_json::to_value(&custom).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"mode": "custom", "urls": ["https://relay.example.com/"]})
        );
        assert_eq!(
            serde_json::from_value::<ProfileRelay>(value).unwrap(),
            custom
        );
        assert!(serde_json::from_value::<ProfileRelay>(serde_json::json!({"mode": "n0"})).is_err());
    }

    #[test]
    fn relay_only_invitation_targets_only_its_relays() {
        let invite = Invitation::new(
            peer(),
            Vec::new(),
            vec!["https://relay.example.com/".into()],
            "tgc1_x".into(),
            String::new(),
        )
        .unwrap();
        let (endpoint, relay) = invitation_target(&invite).unwrap();
        assert_eq!(endpoint.ip_addrs().count(), 0);
        let url = iroh::RelayUrl::from_str("https://relay.example.com/").unwrap();
        assert_eq!(endpoint.relay_urls().collect::<Vec<_>>(), [&url]);
        assert_eq!(relay.urls(), ["https://relay.example.com/"]);
        assert_eq!(relay.policy().unwrap(), RelayPolicy::Custom(vec![url]));
    }

    #[test]
    fn direct_invitation_keeps_relays_disabled() {
        let invite = Invitation::new(
            peer(),
            vec!["192.0.2.7:4567".into()],
            Vec::new(),
            "tgc1_x".into(),
            String::new(),
        )
        .unwrap();
        let (endpoint, relay) = invitation_target(&invite).unwrap();
        assert_eq!(endpoint.relay_urls().count(), 0);
        assert_eq!(relay, ProfileRelay::Disabled);
        assert_eq!(relay.policy().unwrap(), RelayPolicy::Disabled);
    }

    #[test]
    fn credentialed_relay_urls_are_refused_without_echoing_them() {
        for url in [
            "https://user:secret@relay.example.com/",
            "https://relay.example.com/?token=secret",
            "http://relay.example.com/",
        ] {
            let error = ProfileRelay::from_urls(&[url.to_owned()])
                .unwrap_err()
                .to_string();
            assert!(error.contains("index 0"), "{error}");
            assert!(!error.contains("secret"), "{error}");
            let saved = ProfileRelay::Custom {
                urls: vec![url.to_owned()],
            };
            let error = saved.policy().unwrap_err().to_string();
            assert!(!error.contains("secret"), "{error}");
        }
        assert!(ProfileRelay::Custom { urls: Vec::new() }.policy().is_err());
    }

    #[test]
    fn redeemed_debug_redacts_the_token() {
        let redeemed = Redeemed {
            endpoint: iroh::EndpointAddr::from_parts(
                iroh::SecretKey::from_bytes(&[7; 32]).public(),
                [],
            ),
            relay: ProfileRelay::Disabled,
            token: "tgt1_secret".into(),
            pairing_id: "p".into(),
            scopes: "read".into(),
        };
        let debug = format!("{redeemed:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("tgt1_secret"));
    }
}
