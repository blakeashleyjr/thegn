use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Standard MCP 1.0 JSON-RPC Envelope
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    /// `Some(Value::Null)` for a present `"result": null` (a valid JSON-RPC
    /// success); `None` only when the member is absent.
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl std::fmt::Display for JsonRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "json-rpc error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for JsonRpcError {}

/// Deserialize a present member as `Some`, even when its value is `null`
/// (plain `Option<Value>` maps `null` to `None`, losing "present but null").
fn present_value<'de, D>(de: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(de).map(Some)
}

impl JsonRpcResponse {
    pub fn success(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: Value, code: i32, message: &str) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.to_string(),
                data: None,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn null_result_is_a_present_success_not_a_missing_result() {
        let r: JsonRpcResponse =
            serde_json::from_value(json!({ "jsonrpc": "2.0", "id": 1, "result": null })).unwrap();
        assert_eq!(r.result, Some(Value::Null));
        assert!(r.error.is_none());
    }

    #[test]
    fn absent_result_stays_none_and_null_result_round_trips() {
        let r: JsonRpcResponse = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "error": { "code": -1, "message": "x" }
        }))
        .unwrap();
        assert!(r.result.is_none());
        let wire = serde_json::to_value(JsonRpcResponse::success(json!(2), Value::Null)).unwrap();
        assert_eq!(wire["result"], Value::Null);
        assert!(wire.as_object().unwrap().contains_key("result"));
        let back: JsonRpcResponse = serde_json::from_value(wire).unwrap();
        assert_eq!(back.result, Some(Value::Null));
    }
}
