//! Pure conflict-resolution strategies for append-only files.
//!
//! These functions do not inspect Git state. Callers decide which paths are
//! safe to resolve and leave a conflict in place when a strategy returns an
//! error.

use serde_json::Value;

/// Resolve an append-only text conflict by retaining ours, then adding each
/// distinct line from theirs that is not already present.
///
/// The base is accepted so callers can use one signature for all strategies;
/// the append-only rule intentionally retains only content present on a side.
pub fn union(_base: &str, ours: &str, theirs: &str) -> Result<String, String> {
    let mut output = Vec::new();
    for line in ours.lines().chain(theirs.lines()) {
        if !output.iter().any(|existing| existing == line) {
            output.push(line);
        }
    }
    let mut result = output.join("\n");
    if (ours.ends_with('\n') || theirs.ends_with('\n')) && !result.is_empty() {
        result.push('\n');
    }
    Ok(result)
}

/// Union JSON documents with arrays, preserving ours before appending new
/// entries from theirs.
///
/// Entries are identified by the configured dotted key when present, or by
/// their complete JSON value otherwise. An optional dotted sort key applies a
/// stable final ordering; absent sort values fall back to the serialized
/// entry. The result is pretty-printed JSON with a final newline.
pub fn json_array_union(
    base: &str,
    ours: &str,
    theirs: &str,
    identity_key: Option<&str>,
    sort_key: Option<&str>,
) -> Result<String, String> {
    let base = parse_json(base, "base")?;
    let ours = parse_json(ours, "ours")?;
    let theirs = parse_json(theirs, "theirs")?;
    if !matches!(
        (&base, &ours, &theirs),
        (Value::Array(_), Value::Array(_), Value::Array(_))
            | (Value::Object(_), Value::Object(_), Value::Object(_))
    ) {
        return Err("base and both sides must have the same array or object root".to_string());
    }
    let merged = merge_json(&base, &ours, &theirs, identity_key, sort_key)?;

    let result = serde_json::to_string_pretty(&merged)
        .map_err(|error| format!("could not serialize merged JSON: {error}"))?
        + "\n";
    parse_json(&result, "merged result")?;
    Ok(result)
}

fn merge_json(
    base: &Value,
    ours: &Value,
    theirs: &Value,
    identity_key: Option<&str>,
    sort_key: Option<&str>,
) -> Result<Value, String> {
    match (base, ours, theirs) {
        (Value::Array(_), Value::Array(ours), Value::Array(theirs)) => {
            merge_arrays(ours, theirs, identity_key, sort_key).map(Value::Array)
        }
        (Value::Object(base), Value::Object(ours), Value::Object(theirs)) => {
            let mut keys = std::collections::BTreeSet::new();
            keys.extend(base.keys());
            keys.extend(ours.keys());
            keys.extend(theirs.keys());
            let mut merged = serde_json::Map::new();
            for key in keys {
                let value = merge_optional(
                    base.get(key),
                    ours.get(key),
                    theirs.get(key),
                    identity_key,
                    sort_key,
                )?;
                if let Some(value) = value {
                    merged.insert(key.clone(), value);
                }
            }
            Ok(Value::Object(merged))
        }
        _ if ours == theirs => Ok(ours.clone()),
        _ if ours == base => Ok(theirs.clone()),
        _ if theirs == base => Ok(ours.clone()),
        _ => Err("JSON values conflict outside an append-only array".to_string()),
    }
}

fn merge_optional(
    base: Option<&Value>,
    ours: Option<&Value>,
    theirs: Option<&Value>,
    identity_key: Option<&str>,
    sort_key: Option<&str>,
) -> Result<Option<Value>, String> {
    match (base, ours, theirs) {
        (_, Some(ours), Some(theirs)) => {
            let empty = match (ours, theirs) {
                (Value::Array(_), Value::Array(_)) => Value::Array(Vec::new()),
                (Value::Object(_), Value::Object(_)) => Value::Object(serde_json::Map::new()),
                _ => Value::Null,
            };
            let base = base.unwrap_or(&empty);
            merge_json(base, ours, theirs, identity_key, sort_key).map(Some)
        }
        (base, Some(ours), None) if base == Some(ours) => Ok(None),
        (_, Some(ours), None) => Ok(Some(ours.clone())),
        (base, None, Some(theirs)) if base == Some(theirs) => Ok(None),
        (_, None, Some(theirs)) => Ok(Some(theirs.clone())),
        (_, None, None) => Ok(None),
    }
}

fn merge_arrays(
    ours: &[Value],
    theirs: &[Value],
    identity_key: Option<&str>,
    sort_key: Option<&str>,
) -> Result<Vec<Value>, String> {
    let mut merged = Vec::with_capacity(ours.len() + theirs.len());
    let mut identities = Vec::with_capacity(ours.len() + theirs.len());
    let entries = ours.iter().chain(theirs).collect::<Vec<_>>();
    let configured_identity_applies = identity_key.is_some_and(|key| {
        entries
            .iter()
            .any(|entry| value_at_dotted_key(entry, key).is_some())
    });
    for entry in entries {
        let identity = identity_for(
            entry,
            configured_identity_applies
                .then_some(identity_key)
                .flatten(),
        )?;
        if !identities.iter().any(|existing| existing == &identity) {
            identities.push(identity);
            merged.push(entry.clone());
        }
    }

    if let Some(key) = sort_key {
        let values = merged
            .iter()
            .map(|entry| value_at_dotted_key(entry, key))
            .collect::<Vec<_>>();
        if values.iter().any(Option::is_some) {
            if values.iter().any(Option::is_none) {
                return Err(format!("JSON array entry has no sort key {key:?}"));
            }
            merged.sort_by(|left, right| sort_value(left, key).cmp(&sort_value(right, key)));
        }
    }
    Ok(merged)
}

fn parse_json(source: &str, side: &str) -> Result<Value, String> {
    serde_json::from_str(source).map_err(|error| format!("{side} JSON is invalid: {error}"))
}

fn identity_for(value: &Value, key: Option<&str>) -> Result<Value, String> {
    let Some(key) = key else {
        return Ok(value.clone());
    };
    value_at_dotted_key(value, key)
        .cloned()
        .ok_or_else(|| format!("JSON array entry has no identity key {key:?}"))
}

fn sort_value(value: &Value, key: &str) -> String {
    value_at_dotted_key(value, key)
        .map(canonical_value)
        .unwrap_or_else(|| canonical_value(value))
}

fn value_at_dotted_key<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    key.split('.')
        .try_fold(value, |current, part| current.get(part))
}

fn canonical_value(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::{json_array_union, union};

    #[test]
    fn json_array_union_keeps_both_sides_and_sorts_by_configured_key() {
        let merged = json_array_union(
            r#"[{"change":"base"}]"#,
            r#"[{"change":"zeta"},{"change":"shared"}]"#,
            r#"[{"change":"alpha"},{"change":"shared"}]"#,
            Some("change"),
            Some("change"),
        )
        .expect("valid arrays merge");

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&merged).expect("merged JSON parses"),
            serde_json::json!([
                {"change":"alpha"},
                {"change":"shared"},
                {"change":"zeta"}
            ])
        );
    }

    #[test]
    fn json_array_union_uses_whole_value_identity_by_default() {
        let merged =
            json_array_union("[]", "[1, 2]", "[2, 3]", None, None).expect("valid arrays merge");

        assert_eq!(merged, "[\n  1,\n  2,\n  3\n]\n");
    }

    #[test]
    fn json_array_union_fails_closed_on_invalid_json() {
        assert!(json_array_union("[]", "[]", "not json", None, None).is_err());
        assert!(json_array_union("{}", "[]", "[]", None, None).is_err());
    }

    #[test]
    fn json_array_union_handles_delivery_index_entries() {
        let registry: serde_json::Value =
            serde_json::from_str(include_str!("../../../delivery/index.json"))
                .expect("delivery index fixture parses");
        let entries = registry["entries"]
            .as_array()
            .expect("delivery index entries are an array");
        let base = registry.clone();
        let ours = {
            let mut document = registry.clone();
            document["entries"] = serde_json::json!([entries[0].clone()]);
            document
        };
        let theirs = {
            let mut document = registry.clone();
            document["entries"] = serde_json::json!([entries[1].clone()]);
            document
        };
        let base = serde_json::to_string(&base).expect("base registry serializes");
        let ours = serde_json::to_string(&ours).expect("ours registry serializes");
        let theirs = serde_json::to_string(&theirs).expect("theirs registry serializes");
        let merged = json_array_union(&base, &ours, &theirs, Some("change"), Some("change"))
            .expect("real delivery registry entries merge");
        let parsed: serde_json::Value =
            serde_json::from_str(&merged).expect("delivery registry remains valid JSON");

        let parsed_entries = parsed["entries"]
            .as_array()
            .expect("entries remain an array");
        assert_eq!(parsed_entries.len(), 2);
        assert_eq!(parsed["projects"], registry["projects"]);
        assert!(
            parsed_entries[0]["change"].as_str().expect("change name")
                <= parsed_entries[1]["change"].as_str().expect("change name")
        );
    }

    #[test]
    fn json_array_union_fails_when_configured_identity_is_missing() {
        assert!(
            json_array_union(
                "[]",
                "[{\"change\":\"present\"}, {}]",
                "[]",
                Some("change"),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn text_union_keeps_ours_then_new_theirs_lines() {
        assert_eq!(
            union("base\n", "base\nours\n", "base\ntheirs\n").expect("union succeeds"),
            "base\nours\ntheirs\n"
        );
    }
}
