//! Request-body transforms applied before dispatch.
//!
//! Port of `applyBackendDefaults` / `requestHasTools` /
//! `estimatedRequestTokens` / `exceedsContextLimit` / `ensureStreamUsage`. The
//! proxy parses the body once into a [`serde_json::Value`] and applies these
//! transforms in place, re-serializing at dispatch.
//!
//! The pre-alpha in-flight tool-output compression (group W) is deliberately
//! **not** restored — token reduction is out of scope for the resurrection; the
//! `compress.rs` module and `CompressPolicy` stay dead.

use serde_json::{Map, Value, json};

/// Output-limit fields that name the same budget. A caller that sets any one of
/// them has set the limit, so a provider default for another is not injected
/// (OpenAI rejects a body carrying both).
const OUTPUT_LIMIT_KEYS: [&str; 2] = ["max_tokens", "max_completion_tokens"];

/// Merges a backend's default body params for keys the caller did not set, so
/// explicit caller values win. The output-limit fields (`max_tokens`,
/// `max_completion_tokens`) count as one key. Returns `true` if anything
/// changed. Mirrors `applyBackendDefaults`.
pub fn apply_backend_defaults(body: &mut Value, defaults: &Map<String, Value>) -> bool {
    if defaults.is_empty() {
        return false;
    }
    let Some(obj) = body.as_object_mut() else {
        return false;
    };
    let caller_set_limit = OUTPUT_LIMIT_KEYS.iter().any(|k| obj.contains_key(*k));
    let mut changed = false;
    for (k, v) in defaults {
        if caller_set_limit && OUTPUT_LIMIT_KEYS.contains(&k.as_str()) {
            continue;
        }
        if !obj.contains_key(k) {
            obj.insert(k.clone(), v.clone());
            changed = true;
        }
    }
    changed
}

/// Whether the request carries a non-empty `tools` array (the caller wants
/// function calling). Mirrors `requestHasTools`.
pub fn request_has_tools(body: &Value) -> bool {
    body.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|t| !t.is_empty())
}

/// Rough upper-bound estimate of a request's prompt size (whole serialized body
/// divided by ~4 chars/token). Slightly over-counts, which is the safe direction
/// for a context-window skip guard. Mirrors `estimatedRequestTokens`.
pub fn estimated_request_tokens(serialized_len: usize) -> usize {
    serialized_len / 4
}

/// Whether the request is too large for a backend's known context window. A
/// `context_limit` of 0 (unknown) is never skipped. Mirrors `exceedsContextLimit`.
pub fn exceeds_context_limit(context_limit: usize, est_tokens: usize) -> bool {
    context_limit > 0 && est_tokens > context_limit
}

/// Sets `stream_options.include_usage = true` so OpenAI-compatible upstreams
/// emit a final usage chunk on streamed requests. Mirrors `ensureStreamUsage`.
pub fn ensure_stream_usage(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let opts = obj.entry("stream_options").or_insert_with(|| json!({}));
    if let Some(opts_obj) = opts.as_object_mut() {
        opts_obj.insert("include_usage".into(), json!(true));
    } else {
        *opts = json!({ "include_usage": true });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn limit_defaults() -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("max_tokens".into(), json!(32768));
        m
    }

    #[test]
    fn default_limit_applies_only_when_caller_omitted() {
        let mut b = json!({"model": "x"});
        assert!(apply_backend_defaults(&mut b, &limit_defaults()));
        assert_eq!(b["max_tokens"], json!(32768));
    }

    #[test]
    fn explicit_small_max_tokens_is_kept() {
        let mut b = json!({"max_tokens": 10});
        assert!(!apply_backend_defaults(&mut b, &limit_defaults()));
        assert_eq!(b["max_tokens"], json!(10));
    }

    #[test]
    fn max_completion_tokens_is_preserved() {
        let mut b = json!({"max_completion_tokens": 4096});
        assert!(!apply_backend_defaults(&mut b, &limit_defaults()));
        assert_eq!(b["max_completion_tokens"], json!(4096));
        assert!(b.get("max_tokens").is_none());
    }

    #[test]
    fn no_defaults_means_no_limit_injected() {
        let mut b = json!({"model": "x"});
        assert!(!apply_backend_defaults(&mut b, &Map::new()));
        assert!(b.get("max_tokens").is_none());
    }

    #[test]
    fn defaults_do_not_override_caller() {
        let mut b = json!({"reasoning_effort": "low"});
        let mut defaults = Map::new();
        defaults.insert("reasoning_effort".into(), json!("high"));
        defaults.insert("verbosity".into(), json!("high"));
        assert!(apply_backend_defaults(&mut b, &defaults));
        assert_eq!(b["reasoning_effort"], json!("low")); // caller wins
        assert_eq!(b["verbosity"], json!("high")); // injected
    }

    #[test]
    fn empty_defaults_noop() {
        let mut b = json!({"a": 1});
        assert!(!apply_backend_defaults(&mut b, &Map::new()));
    }

    #[test]
    fn tools_detection() {
        assert!(request_has_tools(&json!({"tools": [{"type": "function"}]})));
        assert!(!request_has_tools(&json!({"tools": []})));
        assert!(!request_has_tools(&json!({})));
    }

    #[test]
    fn context_guard() {
        assert!(exceeds_context_limit(1000, 1001));
        assert!(!exceeds_context_limit(1000, 1000));
        assert!(!exceeds_context_limit(0, 999_999)); // unknown == never skip
        assert_eq!(estimated_request_tokens(4000), 1000);
    }

    #[test]
    fn stream_usage_merges_existing() {
        let mut b = json!({"stream_options": {"foo": 1}});
        ensure_stream_usage(&mut b);
        assert_eq!(b["stream_options"]["include_usage"], json!(true));
        assert_eq!(b["stream_options"]["foo"], json!(1));
    }

    #[test]
    fn stream_usage_creates_when_missing() {
        let mut b = json!({"model": "x"});
        ensure_stream_usage(&mut b);
        assert_eq!(b["stream_options"]["include_usage"], json!(true));
    }

    #[test]
    fn non_object_bodies_are_left_alone() {
        let mut arr = json!([1, 2]);
        assert!(!apply_backend_defaults(&mut arr, &{
            let mut m = Map::new();
            m.insert("a".into(), json!(1));
            m
        }));
        ensure_stream_usage(&mut arr); // no panic, no change
        assert_eq!(arr, json!([1, 2]));
    }

    #[test]
    fn stream_options_replaced_when_not_object() {
        let mut b = json!({"stream_options": "weird"});
        ensure_stream_usage(&mut b);
        assert_eq!(b["stream_options"]["include_usage"], json!(true));
    }
}
