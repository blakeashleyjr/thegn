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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct GatewayConfig {
    pub hooks: Vec<GatewayHookConfig>,
}

/// One explicitly granted callback executable.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayHookConfig {
    pub class: GatewayHookClass,
    pub executable: String,
    #[serde(deserialize_with = "deserialize_api_major")]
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

impl<'de> Deserialize<'de> for GatewayConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            hooks: Vec<GatewayHookConfig>,
        }
        let value = serde_json::Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom("gateway config must be an object"));
        }
        let wire: Wire = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(Self { hooks: wire.hooks })
    }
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
        if !document.is_object() {
            return Err("proxy document must be an object".into());
        }
        if let Some(value) = document.get("gateway_hooks") {
            if !value.is_object() {
                return Err("gateway_hooks must be an object".into());
            }
            reject_duplicate_grants(value)?;
        }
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

fn deserialize_api_major<'de, D>(deserializer: D) -> Result<u16, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let major = u16::deserialize(deserializer)?;
    if major != GATEWAY_API_MAJOR {
        return Err(serde::de::Error::custom(
            "unsupported gateway hook API major",
        ));
    }
    Ok(major)
}

fn deserialize_status<'de, D>(deserializer: D) -> Result<u16, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let status = u16::deserialize(deserializer)?;
    if !(100..=599).contains(&status) {
        return Err(serde::de::Error::custom("invalid response status"));
    }
    Ok(status)
}

fn deserialize_request_path<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let path = String::deserialize(deserializer)?;
    if valid_request_path(&path) {
        Ok(path)
    } else {
        Err(serde::de::Error::custom("invalid request redaction target"))
    }
}

fn deserialize_nullable_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)
}

fn deserialize_response_headers<'de, D>(
    deserializer: D,
) -> Result<std::collections::BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let headers = std::collections::BTreeMap::<String, String>::deserialize(deserializer)?;
    if headers
        .keys()
        .any(|name| !RESPONSE_HEADER_ALLOWLIST.contains(&name.as_str()))
    {
        return Err(serde::de::Error::custom("non-allowlisted response header"));
    }
    Ok(headers)
}

fn deserialize_annotations<'de, D>(
    deserializer: D,
) -> Result<std::collections::BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let annotations = std::collections::BTreeMap::<String, String>::deserialize(deserializer)?;
    if annotations.len() > MAX_RESPONSE_ANNOTATIONS
        || annotations.iter().any(|(key, value)| {
            key.len() > MAX_RESPONSE_ANNOTATION_BYTES || value.len() > MAX_RESPONSE_ANNOTATION_BYTES
        })
    {
        return Err(serde::de::Error::custom(
            "response annotations exceed v1 bounds",
        ));
    }
    Ok(annotations)
}

fn reject_duplicate_grants(value: &serde_json::Value) -> Result<(), String> {
    let Some(hooks) = value.get("hooks").and_then(serde_json::Value::as_array) else {
        return Ok(());
    };
    for hook in hooks {
        for key in ["capabilities", "granted_fields"] {
            let Some(values) = hook.get(key).and_then(serde_json::Value::as_array) else {
                continue;
            };
            let mut seen = BTreeSet::new();
            for item in values {
                let Some(text) = item.as_str() else { continue };
                if !seen.insert(text) {
                    return Err(format!("duplicate {key} entry {text:?}"));
                }
            }
        }
    }
    Ok(())
}

fn valid_request_path(path: &str) -> bool {
    if path == "request.system" {
        return true;
    }
    path.strip_prefix("request.messages[")
        .and_then(|suffix| suffix.strip_suffix("].content"))
        .is_some_and(|index| !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Request-redaction input. Only the listed content fields are visible.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RequestRedactRequest {
    #[serde(deserialize_with = "deserialize_api_major")]
    pub api_major: u16,
    pub request_id: String,
    pub fields: Vec<GrantedContentField>,
}

/// A granted textual field identified by its concrete JSON path.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GrantedContentField {
    #[serde(deserialize_with = "deserialize_request_path")]
    pub path: String,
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
    #[serde(deserialize_with = "deserialize_request_path")]
    pub path: String,
    #[serde(deserialize_with = "deserialize_nullable_string")]
    pub value: Option<String>,
}

impl RequestRedactRequest {
    /// Validates the API version and concrete request-only locators.
    pub fn validate(&self) -> Result<(), String> {
        if self.api_major != GATEWAY_API_MAJOR {
            return Err(format!(
                "unsupported gateway hook API major {}",
                self.api_major
            ));
        }
        let mut paths = BTreeSet::new();
        for field in &self.fields {
            if !valid_request_path(&field.path) || !paths.insert(&field.path) {
                return Err("invalid or duplicate request redaction target".into());
            }
        }
        Ok(())
    }
}

impl RequestRedactResult {
    /// Validates concrete request-only targets and explicit replacement values.
    pub fn validate(&self) -> Result<(), String> {
        let mut paths = BTreeSet::new();
        for replacement in &self.replacements {
            if !valid_request_path(&replacement.path) || !paths.insert(&replacement.path) {
                return Err("invalid or duplicate request redaction target".into());
            }
        }
        Ok(())
    }

    /// Ensures each returned target was present in the callback's granted input.
    pub fn validate_against(&self, request: &RequestRedactRequest) -> Result<(), String> {
        request.validate()?;
        self.validate()?;
        let granted = request
            .fields
            .iter()
            .map(|field| field.path.clone())
            .collect::<BTreeSet<_>>();
        if self
            .replacements
            .iter()
            .any(|replacement| !granted.contains(&replacement.path))
        {
            return Err("redaction result targets a field absent from the request".into());
        }
        Ok(())
    }
}

/// Route-advice input contains only currently eligible opaque lane IDs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RouteAdviseRequest {
    #[serde(deserialize_with = "deserialize_api_major")]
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
    #[serde(deserialize_with = "deserialize_api_major")]
    pub api_major: u16,
    pub request_id: String,
    #[serde(deserialize_with = "deserialize_status")]
    pub status: u16,
    #[serde(deserialize_with = "deserialize_response_headers")]
    pub headers: std::collections::BTreeMap<String, String>,
    pub usage: UsageCounters,
    pub event_kinds: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// Header names visible in v1 response observations.
pub const RESPONSE_HEADER_ALLOWLIST: &[&str] = &[
    "content-type",
    "retry-after",
    "x-request-id",
    "request-id",
    "openai-processing-ms",
    "anthropic-ratelimit-requests-remaining",
    "anthropic-ratelimit-tokens-remaining",
];

/// Maximum annotations returned by a response observer.
pub const MAX_RESPONSE_ANNOTATIONS: usize = 32;
/// Maximum UTF-8 bytes in an annotation key or value.
pub const MAX_RESPONSE_ANNOTATION_BYTES: usize = 256;

impl ResponseObserveRequest {
    /// Validates the API version, HTTP status and allowlisted header names.
    pub fn validate(&self) -> Result<(), String> {
        if self.api_major != GATEWAY_API_MAJOR {
            return Err(format!(
                "unsupported gateway hook API major {}",
                self.api_major
            ));
        }
        if !(100..=599).contains(&self.status) {
            return Err("invalid response status".into());
        }
        if self
            .headers
            .keys()
            .any(|name| !RESPONSE_HEADER_ALLOWLIST.contains(&name.as_str()))
        {
            return Err("response observation contains a non-allowlisted header".into());
        }
        Ok(())
    }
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
    #[serde(deserialize_with = "deserialize_annotations")]
    pub annotations: std::collections::BTreeMap<String, String>,
}

impl ResponseObserveResult {
    /// Ensures annotation count and UTF-8 size stay within the v1 bounds.
    pub fn validate(&self) -> Result<(), String> {
        if self.annotations.len() > MAX_RESPONSE_ANNOTATIONS
            || self.annotations.iter().any(|(key, value)| {
                key.len() > MAX_RESPONSE_ANNOTATION_BYTES
                    || value.len() > MAX_RESPONSE_ANNOTATION_BYTES
            })
        {
            return Err("response annotations exceed v1 bounds".into());
        }
        Ok(())
    }
}

/// Completion-sink input is already retention-filtered by the trusted host.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionSinkRequest {
    #[serde(deserialize_with = "deserialize_api_major")]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompletionSinkResult {
    pub acknowledged: bool,
}

impl<'de> Deserialize<'de> for CompletionSinkResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            acknowledged: bool,
        }
        let value = serde_json::Value::deserialize(deserializer)?;
        if !value.is_object() {
            return Err(serde::de::Error::custom(
                "completion result must be an object",
            ));
        }
        let wire: Wire = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(Self {
            acknowledged: wire.acknowledged,
        })
    }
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

    fn schema_type_matches(kind: &str, instance: &serde_json::Value) -> bool {
        match kind {
            "object" => instance.is_object(),
            "array" => instance.is_array(),
            "string" => instance.is_string(),
            "integer" => instance.as_i64().is_some() || instance.as_u64().is_some(),
            "number" => instance.is_number(),
            "boolean" => instance.is_boolean(),
            "null" => instance.is_null(),
            _ => false,
        }
    }

    fn assert_schema_accepts(schema: &serde_json::Value, instance: &serde_json::Value) {
        if let Some(expected) = schema.get("type") {
            let type_matches = expected
                .as_str()
                .is_some_and(|kind| schema_type_matches(kind, instance))
                || expected.as_array().is_some_and(|kinds| {
                    kinds
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .any(|kind| schema_type_matches(kind, instance))
                });
            assert!(
                type_matches,
                "{instance} does not match schema type {expected}"
            );
        }
        if let Some(expected) = schema.get("const") {
            assert_eq!(instance, expected);
        }
        if let Some(values) = schema.get("enum").and_then(serde_json::Value::as_array) {
            assert!(
                values.contains(instance),
                "{instance} is not in enum {values:?}"
            );
        }
        if let Some(one_of) = schema.get("oneOf").and_then(serde_json::Value::as_array) {
            let matches = one_of
                .iter()
                .filter(|subschema| schema_matches(subschema, instance))
                .count();
            assert_eq!(matches, 1, "{instance} must match exactly one oneOf schema");
        }
        if let Some(all_of) = schema.get("allOf").and_then(serde_json::Value::as_array) {
            for subschema in all_of {
                if let Some(condition) = subschema.get("if") {
                    if schema_matches(condition, instance)
                        && let Some(then_schema) = subschema.get("then")
                    {
                        assert_schema_accepts(then_schema, instance);
                    }
                } else {
                    assert_schema_accepts(subschema, instance);
                }
            }
        }
        if let Some(object) = instance.as_object() {
            if let Some(required) = schema.get("required").and_then(serde_json::Value::as_array) {
                for name in required.iter().filter_map(serde_json::Value::as_str) {
                    assert!(
                        object.contains_key(name),
                        "missing schema-required property {name}"
                    );
                }
            }
            let properties = schema
                .get("properties")
                .and_then(serde_json::Value::as_object);
            if schema.get("additionalProperties") == Some(&serde_json::Value::Bool(false)) {
                for name in object.keys() {
                    assert!(
                        properties.is_some_and(|props| props.contains_key(name)),
                        "unexpected property {name}"
                    );
                }
            }
            if let Some(properties) = properties {
                for (name, value) in object {
                    if let Some(subschema) = properties.get(name) {
                        assert_schema_accepts(subschema, value);
                    }
                }
            }
            if let Some(maximum) = schema
                .get("maxProperties")
                .and_then(serde_json::Value::as_u64)
            {
                assert!(object.len() as u64 <= maximum);
            }
            if let Some(pattern) = schema
                .get("propertyNames")
                .and_then(|value| value.get("maxLength"))
                .and_then(serde_json::Value::as_u64)
            {
                assert!(
                    object
                        .keys()
                        .all(|key| key.chars().count() as u64 <= pattern)
                );
            }
            if let Some(subschema) = schema
                .get("additionalProperties")
                .filter(|schema| !schema.is_boolean())
            {
                for value in object.values() {
                    assert_schema_accepts(subschema, value);
                }
            }
        }
        if let Some(array) = instance.as_array() {
            if let Some(maximum) = schema.get("maxItems").and_then(serde_json::Value::as_u64) {
                assert!(array.len() as u64 <= maximum);
            }
            if let Some(subschema) = schema.get("items") {
                for value in array {
                    assert_schema_accepts(subschema, value);
                }
            }
        }
        if let Some(text) = instance.as_str() {
            if let Some(maximum) = schema.get("maxLength").and_then(serde_json::Value::as_u64) {
                assert!(text.chars().count() as u64 <= maximum);
            }
            if let Some(minimum) = schema.get("minLength").and_then(serde_json::Value::as_u64) {
                assert!(text.chars().count() as u64 >= minimum);
            }
            if let Some(pattern) = schema.get("pattern").and_then(serde_json::Value::as_str) {
                assert!(
                    regex::Regex::new(pattern).unwrap().is_match(text),
                    "{text} does not match schema pattern {pattern}"
                );
            }
        }
    }

    fn schema_matches(schema: &serde_json::Value, instance: &serde_json::Value) -> bool {
        if let Some(expected) = schema.get("const")
            && instance != expected
        {
            return false;
        }
        if let Some(pattern) = schema.get("pattern").and_then(serde_json::Value::as_str)
            && !instance
                .as_str()
                .is_some_and(|text| regex::Regex::new(pattern).unwrap().is_match(text))
        {
            return false;
        }
        if let Some(object) = instance.as_object() {
            if let Some(required) = schema.get("required").and_then(serde_json::Value::as_array)
                && required
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .any(|key| !object.contains_key(key))
            {
                return false;
            }
            if let Some(properties) = schema
                .get("properties")
                .and_then(serde_json::Value::as_object)
            {
                for (key, subschema) in properties {
                    if let Some(value) = object.get(key)
                        && !schema_matches(subschema, value)
                    {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn assert_snapshot<T>(line: &str, schema_text: &str)
    where
        T: for<'de> Deserialize<'de> + Serialize,
    {
        let schema: serde_json::Value = serde_json::from_str(schema_text).unwrap();
        let input: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_schema_accepts(&schema, &input);
        let typed: T = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(serde_json::to_value(typed).unwrap(), input);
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
    fn every_wire_fixture_validates_against_schema_and_rust_snapshot() {
        let groups = [
            (
                "request-redact",
                "../schemas/request-redact-request-v1.schema.json",
                "../schemas/request-redact-result-v1.schema.json",
            ),
            (
                "route-advise",
                "../schemas/route-advise-request-v1.schema.json",
                "../schemas/route-advise-result-v1.schema.json",
            ),
            (
                "response-observe",
                "../schemas/response-observe-request-v1.schema.json",
                "../schemas/response-observe-result-v1.schema.json",
            ),
            (
                "completion-sink",
                "../schemas/completion-sink-request-v1.schema.json",
                "../schemas/completion-sink-result-v1.schema.json",
            ),
        ];
        for (fixture, request_schema, result_schema) in groups {
            let content = match fixture {
                "request-redact" => {
                    include_str!("../tests/fixtures/gateway-v1/request-redact.ndjson")
                }
                "route-advise" => include_str!("../tests/fixtures/gateway-v1/route-advise.ndjson"),
                "response-observe" => {
                    include_str!("../tests/fixtures/gateway-v1/response-observe.ndjson")
                }
                _ => include_str!("../tests/fixtures/gateway-v1/completion-sink.ndjson"),
            };
            let lines = fixture_lines(content);
            let request_schema = match request_schema {
                "../schemas/request-redact-request-v1.schema.json" => {
                    include_str!("../schemas/request-redact-request-v1.schema.json")
                }
                "../schemas/route-advise-request-v1.schema.json" => {
                    include_str!("../schemas/route-advise-request-v1.schema.json")
                }
                "../schemas/response-observe-request-v1.schema.json" => {
                    include_str!("../schemas/response-observe-request-v1.schema.json")
                }
                _ => include_str!("../schemas/completion-sink-request-v1.schema.json"),
            };
            let result_schema = match result_schema {
                "../schemas/request-redact-result-v1.schema.json" => {
                    include_str!("../schemas/request-redact-result-v1.schema.json")
                }
                "../schemas/route-advise-result-v1.schema.json" => {
                    include_str!("../schemas/route-advise-result-v1.schema.json")
                }
                "../schemas/response-observe-result-v1.schema.json" => {
                    include_str!("../schemas/response-observe-result-v1.schema.json")
                }
                _ => include_str!("../schemas/completion-sink-result-v1.schema.json"),
            };
            match fixture {
                "request-redact" => {
                    assert_snapshot::<RequestRedactRequest>(lines[0], request_schema);
                    assert_snapshot::<RequestRedactResult>(lines[1], result_schema);
                }
                "route-advise" => {
                    assert_snapshot::<RouteAdviseRequest>(lines[0], request_schema);
                    assert_snapshot::<RouteAdviseResult>(lines[1], result_schema);
                }
                "response-observe" => {
                    assert_snapshot::<ResponseObserveRequest>(lines[0], request_schema);
                    assert_snapshot::<ResponseObserveResult>(lines[1], result_schema);
                }
                _ => {
                    assert_snapshot::<CompletionSinkRequest>(lines[0], request_schema);
                    assert_snapshot::<CompletionSinkResult>(lines[1], result_schema);
                }
            }
            assert_snapshot::<GatewayError>(
                lines[2],
                include_str!("../schemas/error-v1.schema.json"),
            );
        }
    }

    #[test]
    fn legacy_api_0_6_plugin_config_produces_no_gateway_hooks() {
        struct EmptyEnv;
        impl thegn_core::config::EnvSource for EmptyEnv {
            fn get(&self, _key: &str) -> Option<String> {
                None
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            include_str!("../tests/fixtures/gateway-v1/legacy-plugin-api-0.6.toml"),
        )
        .unwrap();
        let config = thegn_core::config::Config::try_load_layered(&EmptyEnv, &[], Some(path))
            .expect("legacy plugin TOML parses");
        assert_eq!(config.plugins.len(), 1);
        assert_eq!(config.plugins[0].manifest.id.as_str(), "hello");
        assert_eq!(config.plugins[0].manifest.api.to_string(), "0.6.0");
        assert!(GatewayConfig::default().hooks.is_empty());
    }

    #[test]
    fn request_redaction_uses_concrete_request_only_targets() {
        let frames = fixture_lines(include_str!(
            "../tests/fixtures/gateway-v1/request-redact.ndjson"
        ));
        let request: RequestRedactRequest = serde_json::from_str(frames[0]).unwrap();
        let result: RequestRedactResult = serde_json::from_str(frames[1]).unwrap();
        request.validate().unwrap();
        result.validate_against(&request).unwrap();
        assert_eq!(request.fields[0].path, "request.system");
        assert_eq!(request.fields[1].path, "request.messages[0].content");
        assert_eq!(request.fields[2].path, "request.messages[1].content");
        assert_eq!(result.replacements.len(), 1);
        assert_eq!(result.replacements[0].path, "request.messages[0].content");
        assert_eq!(result.replacements[0].value.as_deref(), Some("[redacted]"));
        assert!(
            serde_json::from_str::<GrantedContentField>(
                r#"{"path":"response.body","value":"private"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<ContentReplacement>(r#"{"path":"request.messages[0].content"}"#)
                .is_err()
        );
    }

    #[test]
    fn response_observation_rejects_secret_headers_and_unbounded_annotations() {
        let request: ResponseObserveRequest = serde_json::from_str(
            fixture_lines(include_str!(
                "../tests/fixtures/gateway-v1/response-observe.ndjson"
            ))[0],
        )
        .unwrap();
        request.validate().unwrap();
        let secret_header = r#"{"api_major":1,"request_id":"req","status":200,"headers":{"authorization":"secret"},"usage":{},"event_kinds":[]}"#;
        assert!(serde_json::from_str::<ResponseObserveRequest>(secret_header).is_err());
        let oversized =
            serde_json::json!({"annotations":{"x":"a".repeat(MAX_RESPONSE_ANNOTATION_BYTES + 1)}});
        assert!(serde_json::from_value::<ResponseObserveResult>(oversized).is_err());
        let too_many = serde_json::Value::Object(
            (0..=MAX_RESPONSE_ANNOTATIONS)
                .map(|index| (format!("k{index}"), serde_json::Value::String("v".into())))
                .collect(),
        );
        assert!(
            serde_json::from_value::<ResponseObserveResult>(
                serde_json::json!({"annotations":too_many})
            )
            .is_err()
        );
    }

    #[test]
    fn validated_config_rejects_duplicate_grants_and_malformed_documents() {
        let valid = serde_json::json!({"gateway_hooks":{"hooks":[
            {"class":"request.redact","executable":"hook","api_major":1,"failure_policy":"optional","capabilities":["content.redact"],"granted_fields":["request.system","request.messages[].content"]},
            {"class":"route.advise","executable":"hook","api_major":1,"failure_policy":"fallback","capabilities":["route.advise"],"granted_fields":[]},
            {"class":"response.observe","executable":"hook","api_major":1,"failure_policy":"skip","capabilities":["response.observe"],"granted_fields":["response.body"]},
            {"class":"completion.sink","executable":"hook","api_major":1,"failure_policy":"retry-best-effort","capabilities":["completion.sink"],"granted_fields":["completion.content"]}
        ]}});
        assert_eq!(
            GatewayConfig::from_proxy_document(&valid)
                .unwrap()
                .hooks
                .len(),
            4
        );
        let config_schema: serde_json::Value =
            serde_json::from_str(include_str!("../schemas/gateway-config-v1.schema.json")).unwrap();
        assert_schema_accepts(&config_schema, &valid["gateway_hooks"]);
        for invalid in [
            serde_json::json!([]),
            serde_json::json!({"gateway_hooks": []}),
            serde_json::json!({"gateway_hooks":{"hooks":[{"class":"route.advise","executable":" ","api_major":1,"failure_policy":"fallback","capabilities":["route.advise"],"granted_fields":[]}]}}),
            serde_json::json!({"gateway_hooks":{"hooks":[{"class":"route.advise","api_major":1,"failure_policy":"fallback","capabilities":["route.advise"],"granted_fields":[]}]}}),
            serde_json::json!({"gateway_hooks":{"hooks":[[]]}}),
            serde_json::json!({"gateway_hooks":{"hooks":[{"class":"route.advise","executable":"hook","api_major":1,"failure_policy":"fallback","capabilities":[],"granted_fields":[]}]}}),
            serde_json::json!({"gateway_hooks":{"hooks":[{"class":"route.advise","executable":"hook","api_major":1,"failure_policy":"skip","capabilities":["route.advise"],"granted_fields":["response.body"]}]}}),
            serde_json::json!({"gateway_hooks":{"hooks":[{"class":"route.advise","executable":"hook","api_major":1,"failure_policy":"fallback","capabilities":["route.advise"],"granted_fields":["response.body"]}]}}),
            serde_json::json!({"gateway_hooks":{"hooks":[{"class":"route.advise","executable":"hook","api_major":1,"failure_policy":"fallback","capabilities":["route.advise","route.advise"],"granted_fields":[]}]}}),
            serde_json::json!({"gateway_hooks":{"hooks":[{"class":"request.redact","executable":"hook","api_major":1,"failure_policy":"optional","capabilities":["content.redact"],"granted_fields":["request.system","request.system"]}]}}),
            serde_json::json!({"gateway_hooks":{"hooks":[{"class":"route.advise","executable":"hook","api_major":1,"failure_policy":"fallback","capabilities":["route.advise"],"granted_fields":[],"omitted":"extra"}]}}),
        ] {
            assert!(GatewayConfig::from_proxy_document(&invalid).is_err());
        }
        assert!(GatewayConfig::from_proxy_document(&serde_json::json!("bad document")).is_err());
    }

    #[test]
    fn wire_decoders_reject_wrong_major_status_and_nested_sequences() {
        assert!(
            serde_json::from_str::<RequestRedactRequest>(
                r#"{"api_major":2,"request_id":"r","fields":[]}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<RouteAdviseRequest>(
            r#"{"api_major":2,"request_id":"r","model_alias":"m","protocol":"p","features":[],"eligible_lane_ids":[]}"#
        )
        .is_err());
        assert!(serde_json::from_str::<ResponseObserveRequest>(
            r#"{"api_major":1,"request_id":"r","status":0,"headers":{},"usage":{},"event_kinds":[]}"#
        )
        .is_err());
        assert!(
            serde_json::from_str::<CompletionSinkRequest>(
                r#"{"api_major":2,"request_id":"r","outcome":"ok","route_id":"r","receipt_id":"x"}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<CompletionSinkResult>("[true]").is_err());
        assert!(
            GatewayConfig::from_proxy_document(&serde_json::json!({"gateway_hooks":[[]]})).is_err()
        );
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
        let rust_error_codes = [
            GatewayErrorCode::InvalidRequest,
            GatewayErrorCode::UnsupportedApiMajor,
            GatewayErrorCode::CapabilityDenied,
            GatewayErrorCode::FieldNotGranted,
            GatewayErrorCode::DeadlineExceeded,
            GatewayErrorCode::ResourceLimit,
            GatewayErrorCode::Internal,
        ]
        .into_iter()
        .map(|code| serde_json::to_value(code).unwrap())
        .collect::<Vec<_>>();
        assert_eq!(
            error_schema["properties"]["code"]["enum"],
            serde_json::json!(rust_error_codes)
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
