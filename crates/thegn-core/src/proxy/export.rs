//! Versioned, metadata-only JSONL contract for model-proxy analytics.
//!
//! This defines a stable row shape for readers. It deliberately does not open
//! a sink or query the database: callers must authorize and scope rows before
//! constructing them. Rows loaded from the store carry the canonical request ID.

use serde::Serialize;

use crate::store::ModelProxyRequestRow;

pub const JSONL_SCHEMA_VERSION: u16 = 1;

/// Receipt quality is explicit so absent or interrupted accounting is never
/// interpreted as a zero-cost successful request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStatus {
    Complete,
    Partial,
    Unknown,
}

/// One metadata-only JSONL row. `request_id` is the canonical usage row ID;
/// correction rows point to the superseded request and retain their own ID.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AnalyticsRowV1 {
    pub schema_version: u16,
    pub record_type: &'static str,
    pub request_id: i64,
    pub correction_of: Option<String>,
    pub ts_ms: i64,
    pub protocol: String,
    pub route: String,
    pub agent: Option<String>,
    pub worktree: Option<String>,
    pub workspace: Option<String>,
    pub client_model: String,
    pub backend: String,
    pub backend_model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cost_usd: Option<f64>,
    pub cost_source: String,
    pub tariff_revision: Option<String>,
    pub receipt_status: ReceiptStatus,
    pub outcome: String,
    pub error_code: Option<String>,
    pub duration_ms: i64,
    pub ttfb_ms: Option<i64>,
}

impl AnalyticsRowV1 {
    /// Build a version 1 row from the current metadata receipt. Historical
    /// price provenance is absent from legacy rows, so `tariff_revision` stays
    /// null and an unknown cost stays null rather than being exported as zero.
    pub fn from_request(row: &ModelProxyRequestRow) -> Option<Self> {
        let request_id = row.id?;
        let cost_unknown = !matches!(
            row.cost_source.as_str(),
            "subscription" | "header" | "estimate"
        );
        let receipt_status = if row.outcome == "all_failed" {
            ReceiptStatus::Partial
        } else if cost_unknown {
            ReceiptStatus::Unknown
        } else {
            ReceiptStatus::Complete
        };
        let cost_usd = (!cost_unknown).then_some(row.cost_usd);
        Some(Self {
            schema_version: JSONL_SCHEMA_VERSION,
            record_type: "model_proxy.usage",
            request_id,
            correction_of: None,
            ts_ms: row.ts_ms,
            protocol: row.protocol.clone(),
            route: row.route.clone(),
            agent: row.agent.clone(),
            worktree: row.worktree.clone(),
            workspace: row.workspace.clone(),
            client_model: row.client_model.clone(),
            backend: row.backend.clone(),
            backend_model: row.backend_model.clone(),
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            cache_read_tokens: row.cache_read_tokens,
            cache_creation_tokens: row.cache_creation_tokens,
            cost_usd,
            cost_source: if cost_unknown {
                "unknown".into()
            } else {
                row.cost_source.clone()
            },
            tariff_revision: None,
            receipt_status,
            outcome: row.outcome.clone(),
            error_code: row.error_code.clone(),
            duration_ms: row.duration_ms,
            ttfb_ms: row.ttfb_ms,
        })
    }

    /// Encode one newline-delimited JSON record.
    pub fn to_jsonl(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> ModelProxyRequestRow {
        ModelProxyRequestRow {
            ts_ms: 123,
            protocol: "openai".into(),
            route: "standard".into(),
            worktree: Some("/private/worktree".into()),
            client_model: "model-proxy/standard".into(),
            backend: "provider-a".into(),
            backend_model: "model-a".into(),
            input_tokens: 8,
            output_tokens: 3,
            cost_usd: 0.0002,
            cost_source: "estimate".into(),
            outcome: "ok".into(),
            ..Default::default()
        }
    }

    #[test]
    fn jsonl_v1_round_trips_canonical_id_and_metadata_without_content() {
        let mut row = row();
        row.id = Some(42);
        let jsonl = AnalyticsRowV1::from_request(&row)
            .unwrap()
            .to_jsonl()
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&jsonl).unwrap();
        assert_eq!(value["schema_version"], JSONL_SCHEMA_VERSION);
        assert_eq!(value["request_id"], 42);
        assert_eq!(value["receipt_status"], "complete");
        assert_eq!(value["cost_usd"], 0.0002);
        assert_eq!(value["tariff_revision"], serde_json::Value::Null);
        assert!(value.get("prompt").is_none());
        assert!(value.get("response").is_none());
    }

    #[test]
    fn cannot_export_an_unpersisted_row_without_its_canonical_id() {
        assert!(AnalyticsRowV1::from_request(&row()).is_none());
    }

    #[test]
    fn unknown_and_partial_receipts_remain_distinguishable() {
        let mut unknown = row();
        unknown.cost_source = "unknown".into();
        unknown.id = Some(1);
        let unknown =
            serde_json::to_value(AnalyticsRowV1::from_request(&unknown).unwrap()).unwrap();
        assert_eq!(unknown["receipt_status"], "unknown");
        assert_eq!(unknown["cost_usd"], serde_json::Value::Null);

        let mut partial = row();
        partial.outcome = "all_failed".into();
        partial.cost_source.clear();
        partial.id = Some(2);
        let partial =
            serde_json::to_value(AnalyticsRowV1::from_request(&partial).unwrap()).unwrap();
        assert_eq!(partial["receipt_status"], "partial");
        assert_eq!(partial["cost_usd"], serde_json::Value::Null);
        assert_eq!(partial["cost_source"], "unknown");
    }
}
