//! Versioned, opt-in usage export and alternate-issuer conformance contract.
//!
//! This module is pure policy and wire data: it performs no networking and
//! persists no account or billing state. A future transport must own durable
//! checkpoints and call these validators before accepting a receipt.

use std::collections::{BTreeMap, VecDeque};

use hmac::Mac;
use serde::{Deserialize, Serialize};

/// Usage event wire version supported by this module.
pub const USAGE_EVENT_VERSION: u16 = 1;
/// Events without an explicitly selected tenant belong to the local tenant.
pub const LOCAL_TENANT_ID: &str = "local";
const SIGNATURE_DOMAIN: &[u8] = b"thegn-usage-event-v1:";

type HmacSha256 = hmac::Hmac<sha2::Sha256>;

/// Metadata-only usage counters. Prompt and response content have no fields in
/// this contract and unknown fields are rejected during deserialization.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageCountersV1 {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
}

/// A stable, versioned receipt event. Corrections append a new event and point
/// to the superseded receipt; they never rewrite its original contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageEventV1 {
    pub schema_version: u16,
    pub event_id: String,
    pub receipt_id: String,
    pub correction_of: Option<String>,
    pub issuer: String,
    pub audience: String,
    pub tenant_id: String,
    pub profile_id: String,
    pub issued_at_ms: i64,
    pub expires_at_ms: i64,
    pub usage: UsageCountersV1,
    /// Exported events never assert a locally billed amount.
    pub local_billed_micro_usd: u64,
}

impl UsageEventV1 {
    /// Creates a local-tenant event with zero local billed amount.
    #[allow(clippy::too_many_arguments)]
    pub fn local(
        event_id: impl Into<String>,
        receipt_id: impl Into<String>,
        issuer: impl Into<String>,
        audience: impl Into<String>,
        profile_id: impl Into<String>,
        issued_at_ms: i64,
        expires_at_ms: i64,
        usage: UsageCountersV1,
    ) -> Self {
        Self {
            schema_version: USAGE_EVENT_VERSION,
            event_id: event_id.into(),
            receipt_id: receipt_id.into(),
            correction_of: None,
            issuer: issuer.into(),
            audience: audience.into(),
            tenant_id: LOCAL_TENANT_ID.into(),
            profile_id: profile_id.into(),
            issued_at_ms,
            expires_at_ms,
            usage,
            local_billed_micro_usd: 0,
        }
    }

    /// Returns an immutable correction event with a new id and receipt id.
    pub fn correction(
        &self,
        event_id: impl Into<String>,
        receipt_id: impl Into<String>,
        issued_at_ms: i64,
        expires_at_ms: i64,
        usage: UsageCountersV1,
    ) -> Self {
        Self {
            event_id: event_id.into(),
            receipt_id: receipt_id.into(),
            correction_of: Some(self.receipt_id.clone()),
            issued_at_ms,
            expires_at_ms,
            usage,
            ..self.clone()
        }
    }
}

/// A serialized event and its issuer authentication tag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedUsageEventV1 {
    pub event: UsageEventV1,
    pub signature: String,
}

/// Signs an event for offline fixtures and local receivers using a fixture
/// issuer key. Production key custody and key distribution belong to a later
/// transport integration.
pub fn sign_event(
    event: UsageEventV1,
    issuer_key: &[u8],
) -> serde_json::Result<SignedUsageEventV1> {
    let mut mac = <HmacSha256 as hmac::KeyInit>::new_from_slice(issuer_key)
        .expect("HMAC accepts any key length");
    mac.update(SIGNATURE_DOMAIN);
    // The event contains only deterministic structs and scalar fields, so
    // serde_json's struct field order is the canonical signing representation.
    let bytes = serde_json::to_vec(&event)?;
    mac.update(&bytes);
    Ok(SignedUsageEventV1 {
        event,
        signature: hex_encode(&mac.finalize().into_bytes()),
    })
}

/// Explicit issuer keys trusted by one receiver. Unknown issuers are denied.
#[derive(Debug, Clone, Default)]
pub struct IssuerTrustBundle {
    keys: BTreeMap<String, Vec<u8>>,
}

impl IssuerTrustBundle {
    /// Creates an empty trust bundle; no issuer is trusted implicitly.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces one explicitly trusted issuer key.
    pub fn trust_issuer(&mut self, issuer: impl Into<String>, key: Vec<u8>) {
        self.keys.insert(issuer.into(), key);
    }

    /// Verifies issuer trust, signature, schema, audience, tenant, and expiry.
    pub fn verify(
        &self,
        signed: &SignedUsageEventV1,
        expected_audience: &str,
        expected_tenant: &str,
        now_ms: i64,
    ) -> Result<(), TrustError> {
        let event = &signed.event;
        if event.schema_version != USAGE_EVENT_VERSION {
            return Err(TrustError::UnsupportedVersion);
        }
        if event.issuer.is_empty() || event.event_id.is_empty() || event.receipt_id.is_empty() {
            return Err(TrustError::Malformed);
        }
        if event.audience != expected_audience {
            return Err(TrustError::AudienceMismatch);
        }
        if event.tenant_id != expected_tenant {
            return Err(TrustError::TenantMismatch);
        }
        if event.issued_at_ms >= event.expires_at_ms || now_ms < event.issued_at_ms {
            return Err(TrustError::InvalidLifetime);
        }
        if now_ms >= event.expires_at_ms {
            return Err(TrustError::Expired);
        }
        if event.local_billed_micro_usd != 0 {
            return Err(TrustError::NonZeroLocalBilledAmount);
        }
        let key = self.keys.get(&event.issuer).ok_or(TrustError::UntrustedIssuer)?;
        let signature = hex_decode(&signed.signature).ok_or(TrustError::BadSignature)?;
        let mut mac = <HmacSha256 as hmac::KeyInit>::new_from_slice(key)
            .expect("HMAC accepts any key length");
        mac.update(SIGNATURE_DOMAIN);
        let bytes = serde_json::to_vec(event).map_err(|_| TrustError::Malformed)?;
        mac.update(&bytes);
        mac.verify_slice(&signature)
            .map_err(|_| TrustError::BadSignature)
    }
}

/// Why an event did not pass the offline trust checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustError {
    UnsupportedVersion,
    Malformed,
    AudienceMismatch,
    TenantMismatch,
    InvalidLifetime,
    Expired,
    UntrustedIssuer,
    BadSignature,
    NonZeroLocalBilledAmount,
}

/// Per-profile export consent and local-only retention policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileSyncState {
    pub enabled: bool,
    /// Last receiver-confirmed event id. It is advanced only by a validated
    /// receipt and remains stable across retries.
    pub checkpoint: Option<String>,
    /// Events remain in local storage when consent is disabled.
    pub queued_event_ids: VecDeque<String>,
}

impl Default for ProfileSyncState {
    fn default() -> Self {
        Self {
            enabled: false,
            checkpoint: None,
            queued_event_ids: VecDeque::new(),
        }
    }
}

impl ProfileSyncState {
    /// Adds an exportable event to the local queue. It does not imply network
    /// permission; callers must check `enabled` before every send.
    pub fn enqueue(&mut self, event_id: impl Into<String>) {
        let event_id = event_id.into();
        if !self.queued_event_ids.contains(&event_id) {
            self.queued_event_ids.push_back(event_id);
        }
    }

    /// Whether an event may be sent under current per-profile consent.
    pub fn may_sync(&self, event_id: &str) -> bool {
        self.enabled && self.queued_event_ids.contains(event_id)
    }

    /// Applies an acknowledged event idempotently and advances its checkpoint.
    /// Only the oldest queued event advances the checkpoint, so an out-of-order
    /// receipt cannot skip an earlier event after restart.
    pub fn acknowledge(&mut self, event_id: &str) -> bool {
        if self.queued_event_ids.front().map(String::as_str) != Some(event_id) {
            return false;
        }
        self.queued_event_ids.pop_front();
        self.checkpoint = Some(event_id.to_owned());
        true
    }

    /// Disabling consent immediately prevents sends and retains unsent events
    /// locally so that a later opt-in can resume from the prior checkpoint.
    pub fn disable(&mut self) {
        self.enabled = false;
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX[(byte >> 4) as usize]));
        out.push(char::from(HEX[(byte & 0x0f) as usize]));
    }
    out
}

fn hex_decode(value: &str) -> Option<Vec<u8>> {
    if value.is_empty() || !value.len().is_multiple_of(2) {
        return None;
    }
    value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16)? as u8;
            let low = (pair[1] as char).to_digit(16)? as u8;
            Some((high << 4) | low)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ISSUER_A_KEY: &[u8] = b"fixture-issuer-a-key";
    const ISSUER_B_KEY: &[u8] = b"fixture-issuer-b-key";

    fn event(issuer: &str, audience: &str) -> UsageEventV1 {
        UsageEventV1::local(
            "event-001",
            "receipt-001",
            issuer,
            audience,
            "profile-1",
            100,
            200,
            UsageCountersV1 {
                input_tokens: 12,
                output_tokens: 4,
                ..UsageCountersV1::default()
            },
        )
    }

    fn both_issuers_trusted() -> IssuerTrustBundle {
        let mut trust = IssuerTrustBundle::new();
        trust.trust_issuer("fixture-a", ISSUER_A_KEY.to_vec());
        trust.trust_issuer("fixture-b", ISSUER_B_KEY.to_vec());
        trust
    }

    #[test]
    fn published_v1_issuer_vectors_match_runtime_contract() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/usage_export/issuer-trust-v1.json"
        ))
        .unwrap();
        let mut trust = IssuerTrustBundle::new();
        for issuer in fixture["trusted_issuers"].as_array().unwrap() {
            trust.trust_issuer(
                issuer["issuer"].as_str().unwrap(),
                issuer["key_utf8"].as_str().unwrap().as_bytes().to_vec(),
            );
        }
        let audience = fixture["expected_audience"].as_str().unwrap();
        let tenant = fixture["expected_tenant"].as_str().unwrap();
        let now_ms = fixture["now_ms"].as_i64().unwrap();
        for vector in fixture["vectors"].as_array().unwrap() {
            if vector["accepted"] != true {
                continue;
            }
            let signed: SignedUsageEventV1 =
                serde_json::from_value(vector["signed_event"].clone()).unwrap();
            assert_eq!(
                trust.verify(&signed, audience, tenant, now_ms),
                Ok(()),
                "{}",
                vector["name"]
            );
        }
    }

    #[test]
    fn two_fixture_issuers_interoperate_only_when_explicitly_trusted() {
        for (issuer, key) in [("fixture-a", ISSUER_A_KEY), ("fixture-b", ISSUER_B_KEY)] {
            let signed = sign_event(event(issuer, "usage-receiver"), key).unwrap();
            assert_eq!(
                both_issuers_trusted().verify(&signed, "usage-receiver", LOCAL_TENANT_ID, 150),
                Ok(())
            );
            assert_eq!(
                IssuerTrustBundle::new().verify(
                    &signed,
                    "usage-receiver",
                    LOCAL_TENANT_ID,
                    150
                ),
                Err(TrustError::UntrustedIssuer)
            );
        }
    }

    #[test]
    fn audience_tenant_expiry_and_signature_are_independent_trust_checks() {
        let trust = both_issuers_trusted();
        let signed = sign_event(event("fixture-a", "usage-receiver"), ISSUER_A_KEY).unwrap();
        assert_eq!(
            trust.verify(&signed, "admin-receiver", LOCAL_TENANT_ID, 150),
            Err(TrustError::AudienceMismatch)
        );
        assert_eq!(
            trust.verify(&signed, "usage-receiver", "foreign-tenant", 150),
            Err(TrustError::TenantMismatch)
        );
        assert_eq!(
            trust.verify(&signed, "usage-receiver", LOCAL_TENANT_ID, 200),
            Err(TrustError::Expired)
        );
        let mut altered = signed;
        altered.event.profile_id = "other-profile".into();
        assert_eq!(
            trust.verify(&altered, "usage-receiver", LOCAL_TENANT_ID, 150),
            Err(TrustError::BadSignature)
        );
    }

    #[test]
    fn events_default_to_local_tenant_zero_billed_and_reject_admin_grants() {
        let event = event("fixture-a", "usage-receiver");
        assert_eq!(event.tenant_id, LOCAL_TENANT_ID);
        assert_eq!(event.local_billed_micro_usd, 0);
        let mut value = serde_json::to_value(event).unwrap();
        value["admin_grant"] = serde_json::json!("admin");
        assert!(serde_json::from_value::<UsageEventV1>(value).is_err());
    }

    #[test]
    fn corrections_append_receipts_and_disabled_profiles_retain_queue_without_sync() {
        let original = event("fixture-a", "usage-receiver");
        let corrected = original.correction(
            "event-002",
            "receipt-002",
            120,
            220,
            UsageCountersV1 {
                input_tokens: 13,
                output_tokens: 4,
                ..UsageCountersV1::default()
            },
        );
        assert_eq!(corrected.correction_of.as_deref(), Some("receipt-001"));
        assert_eq!(corrected.event_id, "event-002");

        let mut sync = ProfileSyncState {
            enabled: true,
            ..ProfileSyncState::default()
        };
        sync.enqueue("event-001");
        sync.enqueue("event-002");
        assert!(sync.may_sync("event-001"));
        assert!(!sync.acknowledge("event-002"));
        assert_eq!(sync.checkpoint, None);
        assert!(sync.acknowledge("event-001"));
        assert!(!sync.acknowledge("event-001"));
        assert_eq!(sync.checkpoint.as_deref(), Some("event-001"));
        sync.disable();
        assert!(!sync.may_sync("event-002"));
        assert!(sync.queued_event_ids.contains("event-002"));
        assert_eq!(sync.checkpoint.as_deref(), Some("event-001"));
    }
}
