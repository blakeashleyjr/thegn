//! Pure conflict-resolution strategies for append-only files.
//!
//! These functions do not inspect Git state. Callers decide which paths are
//! safe to resolve and leave a conflict in place when a strategy returns an
//! error.

use serde::Deserialize;
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde_json::Value;

/// Resolve append-only text edits relative to their shared base.
///
/// Existing lines remain byte-for-byte in their original order, including
/// repeated headings and blank lines. New lines are inserted immediately
/// before the next base line they precede; competing additions at the same
/// location are kept ours-first. Deletions and reordered base text fail closed.
pub fn union(base: &str, ours: &str, theirs: &str) -> Result<String, String> {
    fn split(text: &str) -> Vec<&str> {
        if text.is_empty() {
            return Vec::new();
        }
        let text = text.strip_suffix('\n').unwrap_or(text);
        if text.is_empty() {
            // The input was a single newline: one blank line, not an empty file.
            vec![""]
        } else {
            text.split('\n').collect()
        }
    }
    fn additions<'a>(base: &[&str], side: &'a [&'a str]) -> Result<Vec<Vec<&'a str>>, String> {
        let mut before = vec![Vec::new(); base.len() + 1];
        let mut cursor = 0;
        for line in side {
            if cursor < base.len() && *line == base[cursor] {
                cursor += 1;
            } else {
                before[cursor].push(*line);
            }
        }
        if cursor != base.len() {
            return Err("text edits delete or reorder shared base lines".to_string());
        }
        Ok(before)
    }
    let base_lines = split(base);
    let ours_lines = split(ours);
    let theirs_lines = split(theirs);
    let ours_additions = additions(&base_lines, &ours_lines)?;
    let theirs_additions = additions(&base_lines, &theirs_lines)?;
    let mut output = Vec::new();
    for index in 0..=base_lines.len() {
        output.extend(ours_additions[index].iter().copied());
        output.extend(theirs_additions[index].iter().copied());
        if index < base_lines.len() {
            output.push(base_lines[index]);
        }
    }
    let trailing_newline = !output.is_empty()
        && (base.ends_with('\n') || ours.ends_with('\n') || theirs.ends_with('\n'));
    let mut result = output.join("\n");
    if trailing_newline {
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
    json_array_union_at_path(base, ours, theirs, identity_key, sort_key, None, None)
}

/// Apply a registry rule while restricting its keys to the named array path.
pub fn json_array_union_with_rule(
    base: &str,
    ours: &str,
    theirs: &str,
    rule: &crate::config_merge::MergeStrategyRule,
) -> Result<String, String> {
    json_array_union_at_path(
        base,
        ours,
        theirs,
        rule.identity_key.as_deref(),
        rule.sort_key.as_deref(),
        rule.array_path.as_deref(),
        rule.sort_order.as_deref(),
    )
}

fn json_array_union_at_path(
    base: &str,
    ours: &str,
    theirs: &str,
    identity_key: Option<&str>,
    sort_key: Option<&str>,
    array_path: Option<&str>,
    sort_order: Option<&str>,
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
    let merged = merge_json(
        &base,
        &ours,
        &theirs,
        identity_key,
        sort_key,
        array_path,
        sort_order,
        &[],
    )?;
    if let Some(path) = array_path
        && !value_at_dotted_key(&merged, path).is_some_and(Value::is_array)
    {
        return Err(format!(
            "configured registry array {path:?} is missing or not an array"
        ));
    }

    let result = serde_json::to_string_pretty(&merged)
        .map_err(|error| format!("could not serialize merged JSON: {error}"))?
        + "\n";
    parse_json(&result, "merged result")?;
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn merge_json(
    base: &Value,
    ours: &Value,
    theirs: &Value,
    identity_key: Option<&str>,
    sort_key: Option<&str>,
    array_path: Option<&str>,
    sort_order: Option<&str>,
    current_path: &[String],
) -> Result<Value, String> {
    match (base, ours, theirs) {
        (Value::Array(base), Value::Array(ours), Value::Array(theirs)) => {
            if array_path.is_none_or(|selected| array_path_matches(selected, current_path)) {
                merge_arrays(base, ours, theirs, identity_key, sort_key, sort_order)
                    .map(Value::Array)
            } else if ours == theirs {
                Ok(Value::Array(ours.clone()))
            } else if ours == base {
                Ok(Value::Array(theirs.clone()))
            } else if theirs == base {
                Ok(Value::Array(ours.clone()))
            } else {
                Err(format!(
                    "JSON array at {:?} is outside the selected registry",
                    current_path.join(".")
                ))
            }
        }
        (Value::Object(base), Value::Object(ours), Value::Object(theirs)) => {
            let mut keys = Vec::new();
            for key in base.keys().chain(ours.keys()).chain(theirs.keys()) {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
            let mut merged = serde_json::Map::new();
            for key in keys {
                let mut child_path = current_path.to_vec();
                child_path.push(key.clone());
                let value = merge_optional(
                    base.get(key),
                    ours.get(key),
                    theirs.get(key),
                    identity_key,
                    sort_key,
                    array_path,
                    sort_order,
                    &child_path,
                )?;
                if let Some(value) = value {
                    merged.insert(key.to_owned(), value);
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

#[allow(clippy::too_many_arguments)]
fn merge_optional(
    base: Option<&Value>,
    ours: Option<&Value>,
    theirs: Option<&Value>,
    identity_key: Option<&str>,
    sort_key: Option<&str>,
    array_path: Option<&str>,
    sort_order: Option<&str>,
    current_path: &[String],
) -> Result<Option<Value>, String> {
    match (base, ours, theirs) {
        (_, Some(ours), Some(theirs)) => {
            // A base-less add/add of an array outside the selected registry has
            // no real base: the empty placeholder would read `[]` on one side
            // as "unchanged" and let the other side win silently.
            if base.is_none()
                && matches!((ours, theirs), (Value::Array(_), Value::Array(_)))
                && array_path.is_some_and(|selected| !array_path_matches(selected, current_path))
                && ours != theirs
            {
                return Err(format!(
                    "JSON array at {:?} was added differently on both sides \
                     outside the selected registry",
                    current_path.join(".")
                ));
            }

            if base.is_none()
                && matches!((ours, theirs), (Value::Array(_), Value::Array(_)))
                && array_path.is_some_and(|selected| !array_path_matches(selected, current_path))
            {
                return if ours == theirs {
                    Ok(Some(ours.clone()))
                } else {
                    Err("JSON sides added different values for the same member".to_string())
                };
            }
            let empty = match (ours, theirs) {
                (Value::Array(_), Value::Array(_)) => Value::Array(Vec::new()),
                (Value::Object(_), Value::Object(_)) => Value::Object(serde_json::Map::new()),
                // Both sides added a non-container member: there is no base to
                // call one side "unchanged" (a `null` placeholder would make an
                // added `null` silently lose), so only identical adds agree.
                _ if base.is_none() => {
                    return if ours == theirs {
                        Ok(Some(ours.clone()))
                    } else {
                        Err("JSON sides added different values for the same member".to_string())
                    };
                }
                _ => Value::Null,
            };
            let base = base.unwrap_or(&empty);
            merge_json(
                base,
                ours,
                theirs,
                identity_key,
                sort_key,
                array_path,
                sort_order,
                current_path,
            )
            .map(Some)
        }
        (base, Some(ours), None) if base == Some(ours) => Ok(None),
        (Some(base), Some(ours), None) if ours != base => {
            Err("JSON member was edited on one side and deleted on the other".to_string())
        }
        (Some(_), Some(_), None) => Ok(None),
        (_, Some(ours), None) => {
            validate_optional_array(
                ours,
                current_path,
                array_path,
                identity_key,
                sort_key,
                sort_order,
            )?;
            Ok(Some(ours.clone()))
        }
        (base, None, Some(theirs)) if base == Some(theirs) => Ok(None),
        (Some(base), None, Some(theirs)) if theirs != base => {
            Err("JSON member was deleted on one side and edited on the other".to_string())
        }
        (Some(_), None, Some(_)) => Ok(None),
        (_, None, Some(theirs)) => {
            validate_optional_array(
                theirs,
                current_path,
                array_path,
                identity_key,
                sort_key,
                sort_order,
            )?;
            Ok(Some(theirs.clone()))
        }
        (_, None, None) => Ok(None),
    }
}

fn validate_optional_array(
    value: &Value,
    current_path: &[String],
    array_path: Option<&str>,
    identity_key: Option<&str>,
    sort_key: Option<&str>,
    sort_order: Option<&str>,
) -> Result<(), String> {
    if array_path.is_some_and(|selected| array_path_matches(selected, current_path)) {
        if let Value::Array(entries) = value {
            let mut identities = std::collections::BTreeSet::new();
            for entry in entries {
                let identity = identity_for(entry, identity_key)?;
                if !identities.insert(canonical_value(&identity)) {
                    return Err("JSON array has duplicate configured identities".to_string());
                }
                if let Some(key) = sort_key {
                    if value_at_dotted_key(entry, key).is_none() {
                        return Err(format!("JSON array entry has no sort key {key:?}"));
                    }
                    if sort_order == Some("issue-number") && issue_number(entry, key).is_none() {
                        return Err(format!(
                            "JSON array entry has invalid issue-number sort key {key:?}"
                        ));
                    }
                }
            }
        } else {
            return Err(format!(
                "configured registry at {:?} is not an array",
                current_path.join(".")
            ));
        }
    }
    Ok(())
}

fn array_path_matches(selected: &str, current_path: &[String]) -> bool {
    selected
        .split('.')
        .eq(current_path.iter().map(String::as_str))
}

fn merge_arrays(
    base: &[Value],
    ours: &[Value],
    theirs: &[Value],
    identity_key: Option<&str>,
    sort_key: Option<&str>,
    sort_order: Option<&str>,
) -> Result<Vec<Value>, String> {
    let mut base_by_identity = std::collections::BTreeMap::<String, &Value>::new();
    let mut ours_by_identity = std::collections::BTreeMap::<String, &Value>::new();
    let mut theirs_by_identity = std::collections::BTreeMap::<String, &Value>::new();
    let mut ours_order = Vec::with_capacity(ours.len());
    let mut theirs_order = Vec::with_capacity(theirs.len());
    for (values, target, order) in [
        (ours, &mut ours_by_identity, &mut ours_order),
        (theirs, &mut theirs_by_identity, &mut theirs_order),
    ] {
        for entry in values {
            let identity = identity_for(entry, identity_key)?;
            let id = canonical_value(&identity);
            order.push(id.clone());
            if target.insert(id, entry).is_some() {
                return Err("JSON array has duplicate configured identities".to_string());
            }
        }
    }
    for entry in base {
        let identity = identity_for(entry, identity_key)?;
        let id = canonical_value(&identity);
        if base_by_identity.insert(id, entry).is_some() {
            return Err("base JSON array has duplicate configured identities".to_string());
        }
    }
    let mut identities = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for id in ours_order.iter().chain(theirs_order.iter()) {
        if seen.insert(id.to_owned()) {
            identities.push(id.to_owned());
        }
    }
    let mut merged = Vec::with_capacity(identities.len());
    for id in identities {
        let base_entry = base_by_identity.get(&id).copied();
        let ours_entry = ours_by_identity.get(&id).copied();
        let theirs_entry = theirs_by_identity.get(&id).copied();
        let chosen = match (base_entry, ours_entry, theirs_entry) {
            (Some(_), None, None) => None,
            (Some(base), None, Some(theirs)) if theirs == base => None,
            (Some(_), None, Some(_)) => {
                return Err("JSON array entry was deleted and edited".to_string());
            }
            (Some(base), Some(ours), None) if ours == base => None,
            (Some(_), Some(_), None) => {
                return Err("JSON array entry was edited and deleted".to_string());
            }
            (Some(_), Some(ours), Some(theirs)) if ours == theirs => Some(ours),
            (Some(base), Some(ours), Some(theirs)) if ours == base => Some(theirs),
            (Some(base), Some(ours), Some(_)) if theirs_entry == Some(base) => Some(ours),
            (Some(_), Some(_), Some(_)) => {
                return Err("JSON array entry has incompatible edits".to_string());
            }
            (None, Some(ours), Some(theirs)) if ours == theirs => Some(ours),
            (None, Some(_), Some(_)) => {
                return Err("JSON sides added different values with the same identity".to_string());
            }
            (None, Some(ours), None) => Some(ours),
            (None, None, Some(theirs)) => Some(theirs),
            (None, None, None) => None,
        };
        if let Some(value) = chosen {
            merged.push(value.clone());
        }
    }

    if let Some(key) = sort_key {
        let values = merged
            .iter()
            .map(|entry| value_at_dotted_key(entry, key))
            .collect::<Vec<_>>();
        if values.iter().any(Option::is_none) {
            return Err(format!("JSON array entry has no sort key {key:?}"));
        }
        if sort_order == Some("issue-number")
            && merged
                .iter()
                .any(|entry| issue_number(entry, key).is_none())
        {
            return Err(format!(
                "JSON array entry has invalid issue-number sort key {key:?}"
            ));
        }
        // Extract each entry's key once: `sort_value` serializes, so computing
        // it inside the comparator re-serialized both sides on every one of
        // the O(n log n) comparisons. Both sorts are stable, like `sort_by`.
        if sort_order == Some("issue-number") {
            merged.sort_by_cached_key(|entry| issue_number(entry, key));
        } else {
            merged.sort_by_cached_key(|entry| sort_value(entry, key));
        }
    }
    Ok(merged)
}

fn parse_json(source: &str, side: &str) -> Result<Value, String> {
    let mut deserializer = serde_json::Deserializer::from_str(source);
    let value = NoDuplicateValue::deserialize(&mut deserializer)
        .map_err(|error| format!("{side} JSON is invalid: {error}"))?;
    deserializer
        .end()
        .map_err(|error| format!("{side} JSON is invalid: {error}"))?;
    Ok(value.0)
}

struct NoDuplicateValue(Value);

impl<'de> Deserialize<'de> for NoDuplicateValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(NoDuplicateVisitor)
    }
}

struct NoDuplicateVisitor;

impl<'de> Visitor<'de> for NoDuplicateVisitor {
    type Value = NoDuplicateValue;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON value without duplicate object members")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(NoDuplicateValue(Value::Bool(value)))
    }
    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(NoDuplicateValue(Value::Number(value.into())))
    }
    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(NoDuplicateValue(Value::Number(value.into())))
    }
    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
        serde_json::Number::from_f64(value)
            .map(Value::Number)
            .map(NoDuplicateValue)
            .ok_or_else(|| E::custom("non-finite JSON number"))
    }
    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(NoDuplicateValue(Value::String(value.to_owned())))
    }
    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(NoDuplicateValue(Value::String(value)))
    }
    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(NoDuplicateValue(Value::Null))
    }
    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(NoDuplicateValue(Value::Null))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element::<NoDuplicateValue>()? {
            values.push(value.0);
        }
        Ok(NoDuplicateValue(Value::Array(values)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut values = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if values.contains_key(&key) {
                return Err(serde::de::Error::custom(format!(
                    "duplicate object member {key:?}"
                )));
            }
            let value = map.next_value::<NoDuplicateValue>()?;
            values.insert(key, value.0);
        }
        Ok(NoDuplicateValue(Value::Object(values)))
    }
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

fn issue_number(value: &Value, key: &str) -> Option<u64> {
    let raw = value_at_dotted_key(value, key)?.as_str()?;
    raw.strip_prefix("THE-")?.parse().ok()
}

fn value_at_dotted_key<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    key.split('.')
        .try_fold(value, |current, part| current.get(part))
}

fn canonical_value(value: &Value) -> String {
    #[cfg(test)]
    CANONICAL_CALLS.with(|calls| calls.set(calls.get() + 1));
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

// Test-only count of `canonical_value` serializations on this thread, so a
// test can pin that a merge serializes each entry a bounded number of times.
#[cfg(test)]
thread_local! {
    static CANONICAL_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::{json_array_union, json_array_union_with_rule, union};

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
    fn json_array_union_conflicts_on_unequal_baseless_add_outside_registry() {
        let rule = crate::config_merge::MergeStrategyRule {
            strategy: crate::config_merge::MergeStrategyKind::JsonArrayUnion,
            identity_key: None,
            sort_key: None,
            array_path: Some("entries".to_owned()),
            sort_order: None,
        };
        let base = r#"{"entries":[]}"#;
        // Both sides add a new non-registry member: an empty array on one side
        // is not "unchanged", so it must conflict like `[1]` vs `[2]` does.
        for (ours, theirs) in [
            (r#"{"entries":[],"x":[]}"#, r#"{"entries":[],"x":[1]}"#),
            (r#"{"entries":[],"x":[1]}"#, r#"{"entries":[],"x":[]}"#),
            (r#"{"entries":[],"x":[1]}"#, r#"{"entries":[],"x":[2]}"#),
        ] {
            assert!(
                json_array_union_with_rule(base, ours, theirs, &rule).is_err(),
                "ours {ours} vs theirs {theirs} must conflict"
            );
        }
        // Identical additions still merge cleanly.
        let merged = json_array_union_with_rule(
            base,
            r#"{"entries":[],"x":[1]}"#,
            r#"{"entries":[],"x":[1]}"#,
            &rule,
        )
        .expect("identical base-less additions merge");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&merged).expect("merged JSON parses"),
            serde_json::json!({"entries":[],"x":[1]})
        );
    }

    #[test]
    fn json_array_union_distinguishes_dotted_key_from_selected_path() {
        let rule = crate::config_merge::MergeStrategyRule {
            strategy: crate::config_merge::MergeStrategyKind::JsonArrayUnion,
            identity_key: None,
            sort_key: None,
            array_path: Some("registry.entries".to_owned()),
            sort_order: None,
        };
        let base = r#"{"registry":{"entries":[]}}"#;
        let ours = r#"{"registry":{"entries":[]},"registry.entries":[]}"#;
        let theirs = r#"{"registry":{"entries":[]},"registry.entries":[1]}"#;

        assert!(json_array_union_with_rule(base, ours, theirs, &rule).is_err());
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
    fn json_array_union_handles_delivery_style_entries() {
        let registry = serde_json::json!({
            "$schema": "./schema.json",
            "schema_version": 1,
            "projects": ["P"],
            "entries": [{
                "change": "a-change",
                "lifecycle": "active",
                "disposition": "alpha-delivery",
                "owners": [{"issue": "THE-1", "project": "P"}],
                "summary": "Synthetic entry for merge strategy tests."
            }]
        });
        let entries = registry["entries"]
            .as_array()
            .expect("delivery index entries are an array");
        let base = registry.clone();
        let ours = {
            let mut document = registry.clone();
            let mut addition = entries[0].clone();
            addition["change"] = serde_json::json!("zz-lane-ours");
            document["entries"].as_array_mut().unwrap().push(addition);
            document
        };
        let theirs = {
            let mut document = registry.clone();
            let mut addition = entries[0].clone();
            addition["change"] = serde_json::json!("zz-lane-theirs");
            document["entries"].as_array_mut().unwrap().push(addition);
            document
        };
        let base = serde_json::to_string(&base).expect("base registry serializes");
        let ours = serde_json::to_string(&ours).expect("ours registry serializes");
        let theirs = serde_json::to_string(&theirs).expect("theirs registry serializes");
        let rule = crate::config_merge::MergeStrategyRule {
            strategy: crate::config_merge::MergeStrategyKind::JsonArrayUnion,
            identity_key: Some("change".to_owned()),
            sort_key: Some("change".to_owned()),
            array_path: Some("entries".to_owned()),
            sort_order: None,
        };
        let merged = json_array_union_with_rule(&base, &ours, &theirs, &rule)
            .expect("delivery-style registry appends merge");
        let parsed: serde_json::Value =
            serde_json::from_str(&merged).expect("delivery registry remains valid JSON");

        let parsed_entries = parsed["entries"]
            .as_array()
            .expect("entries remain an array");
        assert_eq!(parsed_entries.len(), entries.len() + 2);
        assert!(entries.iter().all(|entry| parsed_entries.contains(entry)));
        assert!(
            parsed_entries
                .iter()
                .any(|entry| entry["change"] == "zz-lane-ours")
        );
        assert!(
            parsed_entries
                .iter()
                .any(|entry| entry["change"] == "zz-lane-theirs")
        );
        assert_eq!(parsed["projects"], registry["projects"]);
        assert!(parsed_entries.windows(2).all(|pair| {
            pair[0]["change"].as_str().expect("change name")
                <= pair[1]["change"].as_str().expect("change name")
        }));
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
    fn configured_registry_array_validates_all_entries_and_one_sided_arrays() {
        let rule = crate::config_merge::MergeStrategyRule {
            strategy: crate::config_merge::MergeStrategyKind::JsonArrayUnion,
            identity_key: Some("change".to_owned()),
            sort_key: Some("change".to_owned()),
            array_path: Some("entries".to_owned()),
            sort_order: None,
        };
        assert!(
            json_array_union_with_rule(
                r#"{"entries":[],"projects":[1]}"#,
                r#"{"entries":[{}],"projects":[1]}"#,
                r#"{"entries":[],"projects":[1]}"#,
                &rule,
            )
            .is_err()
        );
        let mut misspelled = rule.clone();
        misspelled.array_path = Some("entires".to_owned());
        assert!(
            json_array_union_with_rule(
                r#"{"entries":[],"projects":[1]}"#,
                r#"{"entries":[{"change":"x"}],"projects":[1]}"#,
                r#"{"entries":[],"projects":[1]}"#,
                &misspelled,
            )
            .is_err()
        );
        assert!(
            json_array_union_with_rule(
                r#"{"entries":[],"projects":[1]}"#,
                r#"{"entries":[{"change":"ok"},{}],"projects":[1]}"#,
                r#"{"entries":[],"projects":[1]}"#,
                &rule,
            )
            .is_err()
        );
        let added = json_array_union_with_rule(
            r#"{"entries":[],"projects":[2,1]}"#,
            r#"{"entries":[{"change":"new"}],"projects":[2,1]}"#,
            r#"{"entries":[],"projects":[2,1]}"#,
            &rule,
        )
        .expect("one-sided new registry validates");
        assert!(added.contains("\"projects\": [\n    2,\n    1\n  ]"));
    }

    #[test]
    fn configured_registry_union_keeps_appends_and_emits_expected_bytes_in_both_orders() {
        let rule = crate::config_merge::MergeStrategyRule {
            strategy: crate::config_merge::MergeStrategyKind::JsonArrayUnion,
            identity_key: Some("change".to_owned()),
            sort_key: Some("change".to_owned()),
            array_path: Some("entries".to_owned()),
            sort_order: None,
        };
        let base = r#"{
  "entries": [{"change":"base"}],
  "projects": ["z", "a"]
}"#;
        let ours = r#"{
  "entries": [{"change":"base"}, {"change":"ours"}],
  "projects": ["z", "a"]
}"#;
        let theirs = r#"{
  "entries": [{"change":"base"}, {"change":"theirs"}],
  "projects": ["z", "a"]
}"#;
        let expected = "{\n  \"entries\": [\n    {\n      \"change\": \"base\"\n    },\n    {\n      \"change\": \"ours\"\n    },\n    {\n      \"change\": \"theirs\"\n    }\n  ],\n  \"projects\": [\n    \"z\",\n    \"a\"\n  ]\n}\n";
        assert_eq!(
            json_array_union_with_rule(base, ours, theirs, &rule).unwrap(),
            expected
        );
        assert_eq!(
            json_array_union_with_rule(base, theirs, ours, &rule).unwrap(),
            expected
        );
    }

    #[test]
    fn issue_number_sort_is_numeric_and_rejects_missing_or_malformed_keys() {
        let rule = crate::config_merge::MergeStrategyRule {
            strategy: crate::config_merge::MergeStrategyKind::JsonArrayUnion,
            identity_key: Some("issue".to_owned()),
            sort_key: Some("issue".to_owned()),
            array_path: Some("issues".to_owned()),
            sort_order: Some("issue-number".to_owned()),
        };
        let merged = json_array_union_with_rule(
            r#"{"issues":[]}"#,
            r#"{"issues":[{"issue":"THE-100"}]}"#,
            r#"{"issues":[{"issue":"THE-99"}]}"#,
            &rule,
        )
        .expect("numeric issue sorting succeeds");
        assert!(merged.find("THE-99").unwrap() < merged.find("THE-100").unwrap());
        assert!(
            json_array_union_with_rule(
                r#"{"issues":[]}"#,
                r#"{"issues":[{}]}"#,
                r#"{"issues":[]}"#,
                &rule,
            )
            .is_err()
        );
    }

    #[test]
    fn duplicate_object_members_are_rejected_in_each_input_stage() {
        let bad = r#"{"entries":[{"change":"one","change":"two"}]}"#;
        for (base, ours, theirs) in [(bad, "{}", "{}"), ("{}", bad, "{}"), ("{}", "{}", bad)] {
            assert!(json_array_union(base, ours, theirs, None, None).is_err());
        }
    }

    #[test]
    fn object_member_deletion_conflicts_with_an_edit() {
        assert!(
            json_array_union(
                r#"{"record":{"value":"base"}}"#,
                r#"{"record":{"value":"edited"}}"#,
                "{}",
                None,
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn both_sides_adding_a_member_with_different_scalars_conflicts() {
        // With no base member there is nothing to call "unchanged": an explicit
        // `null` added on one side must not lose silently to the other side.
        for (ours, theirs) in [
            (r#"{"x":null}"#, r#"{"x":"v"}"#),
            (r#"{"x":"v"}"#, r#"{"x":null}"#),
            (r#"{"x":1}"#, r#"{"x":2}"#),
        ] {
            assert!(
                json_array_union("{}", ours, theirs, None, None).is_err(),
                "{ours} vs {theirs} must conflict"
            );
        }
        assert_eq!(
            json_array_union("{}", r#"{"x":null}"#, r#"{"x":null}"#, None, None).unwrap(),
            "{\n  \"x\": null\n}\n"
        );
    }

    #[test]
    fn different_arrays_added_outside_selected_path_conflict() {
        let rule = crate::config_merge::MergeStrategyRule {
            strategy: crate::config_merge::MergeStrategyKind::JsonArrayUnion,
            identity_key: None,
            sort_key: None,
            array_path: Some("entries".to_owned()),
            sort_order: None,
        };
        assert!(
            json_array_union_with_rule(
                r#"{"entries":[]}"#,
                r#"{"entries":[],"x":[]}"#,
                r#"{"entries":[],"x":[1]}"#,
                &rule,
            )
            .is_err()
        );

        let merged = json_array_union_with_rule(
            r#"{"entries":[]}"#,
            r#"{"entries":[1],"x":[]}"#,
            r#"{"entries":[2],"x":[]}"#,
            &rule,
        )
        .expect("selected arrays still union");
        assert!(merged.contains("\"entries\": [\n    1,\n    2\n  ]"));
    }

    #[test]
    fn incompatible_edits_for_one_existing_identity_are_rejected() {
        assert!(
            json_array_union(
                r#"[{"id":"same","value":"base"}]"#,
                r#"[{"id":"same","value":"ours"}]"#,
                r#"[{"id":"same","value":"theirs"}]"#,
                Some("id"),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn sorted_union_serializes_each_entry_a_linear_number_of_times() {
        // Regression: the sort comparator called `sort_value` (a JSON
        // serialization) for both sides of every comparison, and each side's
        // identity was serialized twice, so a sorted merge did O(n log n)
        // serializations instead of O(n). Pin a linear bound.
        const N: usize = 512;
        // A scrambled permutation (337 is odd, so coprime to 512), so the sort
        // cannot shortcut through one long presorted or reversed run.
        let ours_entries = (0..N)
            .map(|index| (index * 337) % N)
            .map(|index| serde_json::json!({"id": format!("e{index:04}")}))
            .collect::<Vec<_>>();
        let ours = serde_json::to_string(&ours_entries).expect("ours serializes");
        super::CANONICAL_CALLS.with(|calls| calls.set(0));
        let merged = json_array_union("[]", &ours, "[]", Some("id"), Some("id"))
            .expect("sorted union merges");
        let calls = super::CANONICAL_CALLS.with(std::cell::Cell::get);
        // One identity per entry plus one sort key per merged entry.
        assert!(
            calls <= 2 * N,
            "{calls} serializations for {N} entries: the sort is not O(n)"
        );
        let parsed: serde_json::Value = serde_json::from_str(&merged).expect("result parses");
        let ids = parsed
            .as_array()
            .expect("array result")
            .iter()
            .map(|entry| entry["id"].as_str().expect("string id").to_owned())
            .collect::<Vec<_>>();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted, "entries are sorted by the configured key");
        assert_eq!(ids.len(), N);
    }

    #[test]
    fn large_distinct_registry_uses_indexed_identity_union() {
        let base_entries = (0..2_000)
            .map(|index| serde_json::json!({"id": index, "value": "base"}))
            .collect::<Vec<_>>();
        let mut ours_entries = base_entries.clone();
        ours_entries.push(serde_json::json!({"id": 2_000, "value": "ours"}));
        let mut theirs_entries = base_entries.clone();
        theirs_entries.push(serde_json::json!({"id": 2_001, "value": "theirs"}));
        let base = serde_json::to_string(&base_entries).expect("base serializes");
        let ours = serde_json::to_string(&ours_entries).expect("ours serializes");
        let theirs = serde_json::to_string(&theirs_entries).expect("theirs serializes");
        let merged = json_array_union(&base, &ours, &theirs, Some("id"), None)
            .expect("large distinct registry merges");
        let parsed: serde_json::Value = serde_json::from_str(&merged).expect("result parses");
        assert_eq!(parsed.as_array().unwrap().len(), 2_002);
    }

    #[test]
    fn text_union_keeps_ours_then_new_theirs_lines() {
        assert_eq!(
            union("base\n", "base\nours\n", "base\ntheirs\n").expect("union succeeds"),
            "base\nours\ntheirs\n"
        );
    }

    #[test]
    fn text_union_treats_a_single_newline_as_one_blank_line() {
        assert_eq!(union("\n", "\n", "\n").expect("unchanged blank line"), "\n");
        assert!(
            union("\n", "\n", "x\n").is_err(),
            "deleting the shared blank line must fail closed"
        );
        assert_eq!(union("", "\n", "").expect("added blank line"), "\n");
        assert_eq!(
            union("\n", "\n", "\nx\n").expect("append after blank line"),
            "\nx\n"
        );
    }

    #[test]
    fn text_union_preserves_changelog_base_and_merges_unreleased_additions() {
        let base = "# Changelog\n\n## Unreleased\n\n## 1.0\n\n### Added\n- old\n\n## 0.9\n\n### Added\n- prior\n";
        let ours = "# Changelog\n\n## Unreleased\n\n### Added\n- ours\n\n## 1.0\n\n### Added\n- old\n\n## 0.9\n\n### Added\n- prior\n";
        let theirs = "# Changelog\n\n## Unreleased\n\n### Fixed\n- theirs\n\n## 1.0\n\n### Added\n- old\n\n## 0.9\n\n### Added\n- prior\n";
        let merged = union(base, ours, theirs).expect("append-only changelog edits merge");
        assert_eq!(
            merged,
            "# Changelog\n\n## Unreleased\n\n### Added\n- ours\n\n### Fixed\n- theirs\n\n## 1.0\n\n### Added\n- old\n\n## 0.9\n\n### Added\n- prior\n"
        );
    }

    #[test]
    fn json_array_union_uses_edit_against_base_and_rejects_identity_collisions() {
        let changed = json_array_union(
            r#"[{"id":"same","value":"base"}]"#,
            r#"[{"id":"same","value":"base"}]"#,
            r#"[{"id":"same","value":"edited"}]"#,
            Some("id"),
            None,
        )
        .expect("theirs edit beats unchanged ours");
        assert!(changed.contains("edited"));
        assert!(
            json_array_union(
                "[]",
                r#"[{"id":"new","value":"ours"}]"#,
                r#"[{"id":"new","value":"theirs"}]"#,
                Some("id"),
                None,
            )
            .is_err()
        );
        assert!(
            json_array_union(
                r#"[{"id":"same","value":"base"}]"#,
                "[]",
                r#"[{"id":"same","value":"edited"}]"#,
                Some("id"),
                None,
            )
            .is_err()
        );
    }
}
