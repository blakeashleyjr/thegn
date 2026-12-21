//! Versioned, opt-in usage export and alternate-issuer conformance contract.
//!
//! This module is pure policy and wire data: it performs no networking and
//! persists no account or billing state. A transport persists the serializable
//! per-profile state and calls these validators before applying a receipt.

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
    #[must_use]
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

/// An issuer-authenticated event validated for a receiver and ready to apply
/// as the response to that event's delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedReceiptV1 {
    event: UsageEventV1,
    audience: String,
    tenant_id: String,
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
#[derive(Clone, Default)]
pub struct IssuerTrustBundle {
    keys: BTreeMap<(String, String, String), Vec<u8>>,
}

impl IssuerTrustBundle {
    /// Creates an empty trust bundle; no issuer is trusted implicitly.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces an issuer key granted for one audience and tenant.
    pub fn trust_issuer(
        &mut self,
        issuer: impl Into<String>,
        audience: impl Into<String>,
        tenant: impl Into<String>,
        key: Vec<u8>,
    ) {
        self.keys
            .insert((issuer.into(), audience.into(), tenant.into()), key);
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
        let key = self
            .keys
            .get(&(
                event.issuer.clone(),
                expected_audience.to_owned(),
                expected_tenant.to_owned(),
            ))
            .ok_or_else(|| {
                if self
                    .keys
                    .keys()
                    .any(|(issuer, _, _)| issuer == &event.issuer)
                {
                    TrustError::UntrustedScope
                } else {
                    TrustError::UntrustedIssuer
                }
            })?;
        let signature = hex_decode(&signed.signature).ok_or(TrustError::BadSignature)?;
        let mut mac = <HmacSha256 as hmac::KeyInit>::new_from_slice(key)
            .expect("HMAC accepts any key length");
        mac.update(SIGNATURE_DOMAIN);
        let bytes = serde_json::to_vec(event).map_err(|_| TrustError::Malformed)?;
        mac.update(&bytes);
        mac.verify_slice(&signature)
            .map_err(|_| TrustError::BadSignature)
    }

    /// Validates a receiver-returned event before it can advance a profile.
    /// The private receipt fields prevent callers from acknowledging a bare ID.
    pub fn verified_receipt(
        &self,
        signed: &SignedUsageEventV1,
        expected_audience: &str,
        expected_tenant: &str,
        now_ms: i64,
    ) -> Result<VerifiedReceiptV1, TrustError> {
        self.verify(signed, expected_audience, expected_tenant, now_ms)?;
        Ok(VerifiedReceiptV1 {
            event: signed.event.clone(),
            audience: expected_audience.to_owned(),
            tenant_id: expected_tenant.to_owned(),
        })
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
    UntrustedScope,
    ProfileMismatch,
    ProfileScopeMismatch,
    InvalidCorrection,
    BadSignature,
    NonZeroLocalBilledAmount,
}

/// Per-profile export consent and local-only retention policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileSyncState {
    /// Fixed identity and receiver scope for this opt-in profile.
    pub profile_id: String,
    pub audience: String,
    pub tenant_id: String,
    pub enabled: bool,
    /// Last receiver-confirmed event id. It is advanced only by a validated
    /// receipt and remains stable across retries.
    pub checkpoint: Option<String>,
    /// Events remain in local storage when consent is disabled.
    pub queued_event_ids: VecDeque<String>,
    /// Applied IDs are persisted with the checkpoint to prevent replay after
    /// restoration or re-enqueue.
    pub applied_event_ids: BTreeMap<String, String>,
    pub applied_receipt_ids: BTreeMap<String, String>,
}

impl ProfileSyncState {
    /// Creates an opt-out profile bound to one receiver scope.
    pub fn new(
        profile_id: impl Into<String>,
        audience: impl Into<String>,
        tenant_id: impl Into<String>,
    ) -> Self {
        Self {
            profile_id: profile_id.into(),
            audience: audience.into(),
            tenant_id: tenant_id.into(),
            ..Self::default()
        }
    }

    /// Adds an exportable event to the local queue. It does not imply network
    /// permission; callers must check `enabled` before every send.
    pub fn enqueue(&mut self, event_id: impl Into<String>) {
        let event_id = event_id.into();
        if !self
            .queued_event_ids
            .iter()
            .any(|queued| queued == &event_id)
            && !self.applied_event_ids.contains_key(&event_id)
        {
            self.queued_event_ids.push_back(event_id);
        }
    }

    /// Whether an event may be sent under current per-profile consent.
    pub fn may_sync(&self, event_id: &str) -> bool {
        self.enabled
            && self
                .queued_event_ids
                .iter()
                .any(|queued| queued == event_id)
    }

    /// Applies a receiver-confirmed signed event in this profile's scope.
    /// Only the oldest queued event advances the checkpoint; applied IDs are
    /// stored alongside it so restored state cannot replay a receipt.
    pub fn acknowledge(&mut self, receipt: &VerifiedReceiptV1) -> Result<bool, TrustError> {
        if receipt.audience != self.audience || receipt.tenant_id != self.tenant_id {
            return Err(TrustError::ProfileScopeMismatch);
        }
        let event = &receipt.event;
        if event.profile_id != self.profile_id {
            return Err(TrustError::ProfileMismatch);
        }
        if self.applied_event_ids.contains_key(&event.event_id)
            || self.applied_receipt_ids.contains_key(&event.receipt_id)
        {
            return Ok(false);
        }
        if self.queued_event_ids.front().map(String::as_str) != Some(event.event_id.as_str()) {
            return Ok(false);
        }
        if let Some(superseded_receipt) = event.correction_of.as_deref() {
            let Some(superseded_event) = self.applied_receipt_ids.get(superseded_receipt) else {
                return Err(TrustError::InvalidCorrection);
            };
            if event.event_id == *superseded_event || event.receipt_id == superseded_receipt {
                return Err(TrustError::InvalidCorrection);
            }
        }
        self.queued_event_ids.pop_front();
        self.checkpoint = Some(event.event_id.clone());
        self.applied_event_ids
            .insert(event.event_id.clone(), event.receipt_id.clone());
        self.applied_receipt_ids
            .insert(event.receipt_id.clone(), event.event_id.clone());
        Ok(true)
    }

    /// Disabling consent immediately prevents sends and retains unsent events
    /// locally so that a later opt-in can resume from the prior checkpoint.
    pub fn disable(&mut self) {
        self.enabled = false;
    }

    /// Re-enables delivery from the retained queue and saved checkpoint.
    pub fn enable(&mut self) {
        self.enabled = true;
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
        .as_chunks::<2>()
        .0
        .iter()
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
        trust.trust_issuer(
            "fixture-a",
            "usage-receiver",
            LOCAL_TENANT_ID,
            ISSUER_A_KEY.to_vec(),
        );
        trust.trust_issuer(
            "fixture-b",
            "usage-receiver",
            LOCAL_TENANT_ID,
            ISSUER_B_KEY.to_vec(),
        );
        trust
    }

    fn parse_expected_error(name: &str) -> TrustError {
        match name {
            "unsupported_version" => TrustError::UnsupportedVersion,
            "malformed" => TrustError::Malformed,
            "audience_mismatch" => TrustError::AudienceMismatch,
            "tenant_mismatch" => TrustError::TenantMismatch,
            "invalid_lifetime" => TrustError::InvalidLifetime,
            "expired" => TrustError::Expired,
            "untrusted_issuer" => TrustError::UntrustedIssuer,
            "untrusted_scope" => TrustError::UntrustedScope,
            "bad_signature" => TrustError::BadSignature,
            "nonzero_local_billed_amount" => TrustError::NonZeroLocalBilledAmount,
            _ => panic!("unknown expected trust outcome: {name}"),
        }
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
                issuer["audience"].as_str().unwrap(),
                issuer["tenant"].as_str().unwrap(),
                issuer["key_utf8"].as_str().unwrap().as_bytes().to_vec(),
            );
        }
        let audience = fixture["expected_audience"].as_str().unwrap();
        let tenant = fixture["expected_tenant"].as_str().unwrap();
        let now_ms = fixture["now_ms"].as_i64().unwrap();
        for vector in fixture["vectors"].as_array().unwrap() {
            let decoded: serde_json::Result<SignedUsageEventV1> =
                serde_json::from_value(vector["signed_event"].clone());
            if vector["expected_error"].as_str() == Some("malformed") {
                assert!(decoded.is_err(), "{}", vector["name"]);
                continue;
            }
            let signed = decoded.unwrap();
            let vector_now_ms = vector["now_ms"].as_i64().unwrap_or(now_ms);
            let outcome = trust.verify(&signed, audience, tenant, vector_now_ms);
            if vector["accepted"] == true {
                assert_eq!(outcome, Ok(()), "{}", vector["name"]);
            } else {
                assert_eq!(
                    outcome,
                    Err(parse_expected_error(
                        vector["expected_error"].as_str().unwrap()
                    )),
                    "{}",
                    vector["name"]
                );
            }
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
                IssuerTrustBundle::new().verify(&signed, "usage-receiver", LOCAL_TENANT_ID, 150),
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
    fn issuer_trust_does_not_extend_to_an_ungranted_scope() {
        let trust = both_issuers_trusted();
        let mut foreign_scope = event("fixture-a", "usage-receiver");
        foreign_scope.tenant_id = "tenant-other".into();
        let signed = sign_event(foreign_scope, ISSUER_A_KEY).unwrap();

        assert_eq!(
            trust.verify(&signed, "usage-receiver", "tenant-other", 150),
            Err(TrustError::UntrustedScope)
        );

        let foreign_audience = event("fixture-a", "admin-receiver");
        let signed = sign_event(foreign_audience, ISSUER_A_KEY).unwrap();
        assert_eq!(
            trust.verify(&signed, "admin-receiver", LOCAL_TENANT_ID, 150),
            Err(TrustError::UntrustedScope)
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

        let mut sync = ProfileSyncState::new("profile-1", "usage-receiver", LOCAL_TENANT_ID);
        sync.enabled = true;
        sync.enqueue("event-001");
        sync.enqueue("event-002");
        assert!(sync.may_sync("event-001"));
        let trust = both_issuers_trusted();
        let first_event = sign_event(original.clone(), ISSUER_A_KEY).unwrap();
        let second_event = sign_event(corrected.clone(), ISSUER_A_KEY).unwrap();
        let first_receipt = trust
            .verified_receipt(&first_event, "usage-receiver", LOCAL_TENANT_ID, 150)
            .unwrap();
        let second_receipt = trust
            .verified_receipt(&second_event, "usage-receiver", LOCAL_TENANT_ID, 150)
            .unwrap();
        assert!(!sync.acknowledge(&second_receipt).unwrap());
        assert_eq!(sync.checkpoint, None);
        assert!(sync.acknowledge(&first_receipt).unwrap());
        assert!(!sync.acknowledge(&first_receipt).unwrap());
        assert!(sync.acknowledge(&second_receipt).unwrap());
        let third = UsageEventV1::local(
            "event-003",
            "receipt-003",
            "fixture-a",
            "usage-receiver",
            "profile-1",
            130,
            230,
            UsageCountersV1::default(),
        );
        sync.enqueue("event-003");
        let third_event = sign_event(third, ISSUER_A_KEY).unwrap();
        let third_receipt = trust
            .verified_receipt(&third_event, "usage-receiver", LOCAL_TENANT_ID, 150)
            .unwrap();
        assert!(sync.acknowledge(&third_receipt).unwrap());
        assert!(!sync.acknowledge(&second_receipt).unwrap());
        let restored: ProfileSyncState =
            serde_json::from_str(&serde_json::to_string(&sync).unwrap()).unwrap();
        assert_eq!(restored, sync);
        sync.enqueue("event-001");
        assert!(!sync.may_sync("event-001"));
        assert_eq!(sync.checkpoint.as_deref(), Some("event-003"));
        sync.enqueue("event-004");
        sync.disable();
        assert!(!sync.may_sync("event-004"));
        assert!(sync.queued_event_ids.iter().any(|id| id == "event-004"));
        assert_eq!(sync.checkpoint.as_deref(), Some("event-003"));

        let mut other = ProfileSyncState::new("profile-2", "usage-receiver", LOCAL_TENANT_ID);
        other.enabled = true;
        other.enqueue("other-event");
        assert!(other.may_sync("other-event"));
        assert!(!sync.may_sync("event-004"));
        sync.enable();
        assert!(sync.may_sync("event-004"));
        assert_eq!(sync.checkpoint.as_deref(), Some("event-003"));
    }

    #[test]
    fn acknowledgement_rejects_a_correctly_signed_event_outside_profile_scope() {
        let mut trust = both_issuers_trusted();
        trust.trust_issuer(
            "fixture-a",
            "usage-receiver",
            "tenant-other",
            ISSUER_A_KEY.to_vec(),
        );
        let mut event = event("fixture-a", "usage-receiver");
        event.tenant_id = "tenant-other".into();
        let signed = sign_event(event, ISSUER_A_KEY).unwrap();
        let receipt = trust
            .verified_receipt(&signed, "usage-receiver", "tenant-other", 150)
            .unwrap();
        let mut profile = ProfileSyncState::new("profile-1", "usage-receiver", LOCAL_TENANT_ID);
        profile.enabled = true;
        profile.enqueue("event-001");

        assert_eq!(
            profile.acknowledge(&receipt),
            Err(TrustError::ProfileScopeMismatch)
        );
        assert_eq!(profile.checkpoint, None);
        assert_eq!(
            profile.queued_event_ids.front().map(String::as_str),
            Some("event-001")
        );
    }
}
