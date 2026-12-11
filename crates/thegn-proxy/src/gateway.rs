//! Closed v1 wire types for the model gateway hooks.
//!
//! These types and schemas define a future subprocess boundary only. No hook
//! loader or execution path consumes them, and ordinary plugins are not hooks.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// The only gateway-hook API major currently described by the wire contract.
pub const GATEWAY_API_MAJOR: u16 = 1;

/// Explicit, gateway-only configuration. It is intentionally separate from
/// ordinary `[[plugins]]` configuration and has no implicit migration path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    pub hooks: Vec<GatewayHookConfig>,
}

/// One explicitly granted callback executable.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayHookConfig {
    pub class: GatewayHookClass,
    pub executable: String,
    pub api_major: u16,
    pub failure_policy: GatewayFailurePolicy,
    pub capabilities: BTreeSet<GatewayCapability>,
    pub granted_fields: BTreeSet<GatewayField>,
}

/// Callback classes supported by the v1 contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub enum GatewayHookClass {
    #[serde(rename = "request.redact")]
    RequestRedact,
    #[serde(rename = "route.advise")]
    RouteAdvise,
    #[serde(rename = "response.observe")]
    ResponseObserve,
    #[serde(rename = "completion.sink")]
    CompletionSink,
}

/// Failure behavior is explicit and constrained to the class contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum GatewayFailurePolicy {
    Required,
    Optional,
    Fallback,
    Skip,
    RetryBestEffort,
}

/// Capabilities recognized by v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub enum GatewayCapability {
    #[serde(rename = "content.redact")]
    ContentRedact,
    #[serde(rename = "route.advise")]
    RouteAdvise,
    #[serde(rename = "response.observe")]
    ResponseObserve,
    #[serde(rename = "completion.sink")]
    CompletionSink,
}

/// Content field paths that can be explicitly granted in v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub enum GatewayField {
    #[serde(rename = "request.system")]
    RequestSystem,
    #[serde(rename = "request.messages[].content")]
    RequestMessageContent,
    #[serde(rename = "response.body")]
    ResponseBody,
    #[serde(rename = "completion.content")]
    CompletionContent,
}

impl GatewayHookConfig {
    /// Rejects incompatible versions, missing executables, mismatched failure
    /// policy, and grants that do not belong to the selected callback class.
    pub fn validate(&self) -> Result<(), String> {
        if self.executable.trim().is_empty() {
            return Err("gateway hook executable must be explicit".into());
        }
        if self.api_major != GATEWAY_API_MAJOR {
            return Err(format!(
                "unsupported gateway hook API major {}",
                self.api_major
            ));
        }
        let (capability, policy, allowed_fields): (
            GatewayCapability,
            &[GatewayFailurePolicy],
            &[GatewayField],
        ) = match self.class {
            GatewayHookClass::RequestRedact => (
                GatewayCapability::ContentRedact,
                &[
                    GatewayFailurePolicy::Required,
                    GatewayFailurePolicy::Optional,
                ],
                &[
                    GatewayField::RequestSystem,
                    GatewayField::RequestMessageContent,
                ],
            ),
            GatewayHookClass::RouteAdvise => (
                GatewayCapability::RouteAdvise,
                &[GatewayFailurePolicy::Fallback],
                &[],
            ),
            GatewayHookClass::ResponseObserve => (
                GatewayCapability::ResponseObserve,
                &[GatewayFailurePolicy::Skip],
                &[GatewayField::ResponseBody],
            ),
            GatewayHookClass::CompletionSink => (
                GatewayCapability::CompletionSink,
                &[GatewayFailurePolicy::RetryBestEffort],
                &[GatewayField::CompletionContent],
            ),
        };
        if !policy.contains(&self.failure_policy) {
            return Err(format!("invalid failure policy for {:?}", self.class));
        }
        if self.capabilities != BTreeSet::from([capability]) {
            return Err(format!("invalid capabilities for {:?}", self.class));
        }
        if self
            .granted_fields
            .iter()
            .any(|field| !allowed_fields.contains(field))
        {
            return Err(format!("invalid granted field for {:?}", self.class));
        }
        Ok(())
    }
}

impl GatewayConfig {
    /// Reads only the explicit `gateway_hooks` document member. In particular,
    /// ordinary `plugins` entries are never interpreted as gateway hooks.
    pub fn from_proxy_document(document: &serde_json::Value) -> Result<Self, String> {
        let config = match document.get("gateway_hooks") {
            Some(value) => serde_json::from_value(value.clone()),
            None => Ok(Self::default()),
        }
        .map_err(|error| error.to_string())?;
        config.validate()?;
        Ok(config)
    }

    /// Validates every explicitly configured hook before it could be launched.
    pub fn validate(&self) -> Result<(), String> {
        for hook in &self.hooks {
            hook.validate()?;
        }
        Ok(())
    }
}

/// Request-redaction input. Only the listed content fields are visible.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RequestRedactRequest {
    pub api_major: u16,
    pub request_id: String,
    pub fields: Vec<GrantedContentField>,
}

/// A granted textual field identified by its stable JSON path.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GrantedContentField {
    pub path: GatewayField,
    pub value: String,
}

/// Redaction may replace or remove only a field included in the request.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RequestRedactResult {
    pub replacements: Vec<ContentReplacement>,
}

/// A replacement value of `None` removes the selected content field.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContentReplacement {
    pub path: GatewayField,
    pub value: Option<String>,
}

/// Route-advice input contains only currently eligible opaque lane IDs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RouteAdviseRequest {
    pub api_major: u16,
    pub request_id: String,
    pub model_alias: String,
    pub protocol: String,
    pub features: Vec<String>,
    pub eligible_lane_ids: Vec<String>,
}

/// Advice is an ordering/subset of the eligible lane IDs supplied to the hook.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RouteAdviseResult {
    pub lane_ids: Vec<String>,
}

/// Response-observation input excludes body content unless separately granted.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseObserveRequest {
    pub api_major: u16,
    pub request_id: String,
    pub status: u16,
    pub headers: std::collections::BTreeMap<String, String>,
    pub usage: UsageCounters,
    pub event_kinds: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// Typed usage counters visible at the response boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UsageCounters {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
}

/// Observation returns bounded key/value annotations only.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseObserveResult {
    pub annotations: std::collections::BTreeMap<String, String>,
}

/// Completion-sink input is already retention-filtered by the trusted host.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionSinkRequest {
    pub api_major: u16,
    pub request_id: String,
    pub outcome: String,
    pub route_id: String,
    pub usage_id: Option<String>,
    pub receipt_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

/// Acknowledges delivery bookkeeping only, never proxy settlement.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionSinkResult {
    pub acknowledged: bool,
}

/// Stable typed error codes shared by all four callback classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum GatewayErrorCode {
    InvalidRequest,
    UnsupportedApiMajor,
    CapabilityDenied,
    FieldNotGranted,
    DeadlineExceeded,
    ResourceLimit,
    Internal,
}

/// Callback error envelope; messages are diagnostic text and codes are stable.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayError {
    pub code: GatewayErrorCode,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_lines(fixture: &'static str) -> Vec<&'static str> {
        fixture.lines().collect()
    }

    #[test]
    fn gateway_config_rejects_unknown_versions_keys_capabilities_and_fields() {
        let unknown_key = r#"{"hooks":[{"class":"route.advise","executable":"hook","api_major":1,"failure_policy":"fallback","capabilities":["route.advise"],"granted_fields":[],"extra":true}]}"#;
        assert!(serde_json::from_str::<GatewayConfig>(unknown_key).is_err());

        let unknown_capability = r#"{"hooks":[{"class":"route.advise","executable":"hook","api_major":1,"failure_policy":"fallback","capabilities":["route.unknown"],"granted_fields":[]}] }"#;
        assert!(serde_json::from_str::<GatewayConfig>(unknown_capability).is_err());

        let unknown_field = r#"{"hooks":[{"class":"request.redact","executable":"hook","api_major":1,"failure_policy":"optional","capabilities":["content.redact"],"granted_fields":["request.secret"]}]}"#;
        assert!(serde_json::from_str::<GatewayConfig>(unknown_field).is_err());

        let config = GatewayConfig {
            hooks: vec![GatewayHookConfig {
                class: GatewayHookClass::RouteAdvise,
                executable: "hook".into(),
                api_major: 2,
                failure_policy: GatewayFailurePolicy::Fallback,
                capabilities: BTreeSet::from([GatewayCapability::RouteAdvise]),
                granted_fields: BTreeSet::new(),
            }],
        };
        assert!(config.validate().is_err());

        let unknown_version = serde_json::json!({
            "gateway_hooks": {
                "hooks": [{
                    "class": "route.advise",
                    "executable": "hook",
                    "api_major": 2,
                    "failure_policy": "fallback",
                    "capabilities": ["route.advise"],
                    "granted_fields": []
                }]
            }
        });
        assert!(GatewayConfig::from_proxy_document(&unknown_version).is_err());
    }

    #[test]
    fn gateway_config_requires_explicit_executable_and_class_policy() {
        let missing_executable = GatewayHookConfig {
            class: GatewayHookClass::RouteAdvise,
            executable: "  ".into(),
            api_major: GATEWAY_API_MAJOR,
            failure_policy: GatewayFailurePolicy::Fallback,
            capabilities: BTreeSet::from([GatewayCapability::RouteAdvise]),
            granted_fields: BTreeSet::new(),
        };
        assert!(missing_executable.validate().is_err());

        let wrong_policy = GatewayHookConfig {
            executable: "hook".into(),
            failure_policy: GatewayFailurePolicy::Skip,
            ..missing_executable
        };
        assert!(wrong_policy.validate().is_err());
    }

    #[test]
    fn legacy_api_0_6_plugin_config_produces_no_gateway_hooks() {
        let legacy: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/gateway-v1/legacy-plugin-api-0.6.json"
        ))
        .unwrap();
        let hooks = GatewayConfig::from_proxy_document(&legacy).unwrap();
        assert!(hooks.hooks.is_empty());
    }

    #[test]
    fn gateway_v1_schema_and_compatibility_snapshots_are_closed() {
        let schemas = [
            include_str!("../schemas/gateway-config-v1.schema.json"),
            include_str!("../schemas/request-redact-request-v1.schema.json"),
            include_str!("../schemas/request-redact-result-v1.schema.json"),
            include_str!("../schemas/route-advise-request-v1.schema.json"),
            include_str!("../schemas/route-advise-result-v1.schema.json"),
            include_str!("../schemas/response-observe-request-v1.schema.json"),
            include_str!("../schemas/response-observe-result-v1.schema.json"),
            include_str!("../schemas/completion-sink-request-v1.schema.json"),
            include_str!("../schemas/completion-sink-result-v1.schema.json"),
        ];
        for schema in schemas {
            let value: serde_json::Value = serde_json::from_str(schema).unwrap();
            assert_eq!(value["additionalProperties"], false);
        }
        let error_schema: serde_json::Value =
            serde_json::from_str(include_str!("../schemas/error-v1.schema.json")).unwrap();
        assert_eq!(
            error_schema["properties"]["code"]["enum"],
            serde_json::json!([
                "invalid-request",
                "unsupported-api-major",
                "capability-denied",
                "field-not-granted",
                "deadline-exceeded",
                "resource-limit",
                "internal"
            ])
        );

        let redact = fixture_lines(include_str!(
            "../tests/fixtures/gateway-v1/request-redact.ndjson"
        ));
        serde_json::from_str::<RequestRedactRequest>(redact[0]).unwrap();
        serde_json::from_str::<RequestRedactResult>(redact[1]).unwrap();
        assert_eq!(
            serde_json::from_str::<GatewayError>(redact[2])
                .unwrap()
                .code,
            GatewayErrorCode::FieldNotGranted
        );

        let advice = fixture_lines(include_str!(
            "../tests/fixtures/gateway-v1/route-advise.ndjson"
        ));
        serde_json::from_str::<RouteAdviseRequest>(advice[0]).unwrap();
        serde_json::from_str::<RouteAdviseResult>(advice[1]).unwrap();
        assert_eq!(
            serde_json::from_str::<GatewayError>(advice[2])
                .unwrap()
                .code,
            GatewayErrorCode::CapabilityDenied
        );

        let observation = fixture_lines(include_str!(
            "../tests/fixtures/gateway-v1/response-observe.ndjson"
        ));
        serde_json::from_str::<ResponseObserveRequest>(observation[0]).unwrap();
        serde_json::from_str::<ResponseObserveResult>(observation[1]).unwrap();
        assert_eq!(
            serde_json::from_str::<GatewayError>(observation[2])
                .unwrap()
                .code,
            GatewayErrorCode::DeadlineExceeded
        );

        let completion = fixture_lines(include_str!(
            "../tests/fixtures/gateway-v1/completion-sink.ndjson"
        ));
        serde_json::from_str::<CompletionSinkRequest>(completion[0]).unwrap();
        serde_json::from_str::<CompletionSinkResult>(completion[1]).unwrap();
        assert_eq!(
            serde_json::from_str::<GatewayError>(completion[2])
                .unwrap()
                .code,
            GatewayErrorCode::ResourceLimit
        );
    }
}
