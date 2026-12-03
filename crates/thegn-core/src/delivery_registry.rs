//! Pure helpers for reconciling OpenSpec changes with delivery ledgers.
//!
//! File access and writes belong to the host; these functions validate and
//! update the JSON documents without depending on a repository layout.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

/// The two ledger documents as UTF-8 JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryFiles {
    pub index: String,
    pub issues: String,
}

/// Ownership and task state supplied when registering one change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration<'a> {
    pub change: &'a str,
    pub issue: &'a str,
    pub project: &'a str,
    pub delivered_at: Option<&'a str>,
}

/// A local change directory and its task ledger state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeState {
    pub name: String,
    pub all_tasks_ticked: bool,
}

/// Drift discovered between local OpenSpec directories and both ledgers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub missing_entries: Vec<String>,
    pub orphan_entries: Vec<String>,
    pub ready_to_deliver: Vec<String>,
}

impl ReconcileReport {
    /// True when all three drift lists are empty.
    pub fn is_clean(&self) -> bool {
        self.missing_entries.is_empty()
            && self.orphan_entries.is_empty()
            && self.ready_to_deliver.is_empty()
    }
}

/// Parse, validate, update, and serialize the delivery ledgers.
pub fn register(
    files: &RegistryFiles,
    registration: &Registration<'_>,
    all_tasks_ticked: bool,
) -> Result<RegistryFiles, String> {
    validate_change_name(registration.change)?;
    validate_issue(registration.issue)?;
    if registration.project.trim().is_empty() {
        return Err("project must not be empty".into());
    }

    let mut index: Value = serde_json::from_str(&files.index).map_err(|e| format!("index: {e}"))?;
    let mut issues: Value =
        serde_json::from_str(&files.issues).map_err(|e| format!("issues: {e}"))?;
    let entries = array_mut(&mut index, "entries")?;
    let issue_rows = array_mut(&mut issues, "issues")?;

    let lifecycle = if all_tasks_ticked {
        "delivered-awaiting-archive"
    } else {
        "active"
    };
    let mut entry = Map::new();
    entry.insert("change".into(), json!(registration.change));
    entry.insert("lifecycle".into(), json!(lifecycle));
    if all_tasks_ticked {
        let delivered_at = registration
            .delivered_at
            .ok_or_else(|| "delivered_at is required when all tasks are ticked".to_string())?;
        entry.insert("delivered_at".into(), json!(delivered_at));
    }
    entry.insert("disposition".into(), json!("alpha-delivery"));
    entry.insert(
        "owners".into(),
        json!([{"issue": registration.issue, "project": registration.project}]),
    );
    entry.insert(
        "summary".into(),
        json!(format!(
            "{} lane change registered by thegn.",
            registration.issue
        )),
    );
    if let Some(existing) = entries
        .iter_mut()
        .find(|row| string_field(row, "change") == registration.change)
    {
        let Some(existing) = existing.as_object_mut() else {
            return Err("delivery entry must be an object".into());
        };
        for (key, value) in entry {
            existing.insert(key, value);
        }
        if !all_tasks_ticked {
            existing.remove("delivered_at");
        }
    } else {
        entries.push(Value::Object(entry));
    }
    entries.sort_by(|left, right| string_field(left, "change").cmp(&string_field(right, "change")));

    let mut issue_entry = Map::new();
    issue_entry.insert("issue".into(), json!(registration.issue));
    issue_entry.insert("project".into(), json!(registration.project));
    issue_entry.insert("changes".into(), Value::Array(Vec::new()));
    if let Some(existing) = issue_rows
        .iter_mut()
        .find(|row| string_field(row, "issue") == registration.issue)
    {
        let Some(existing) = existing.as_object_mut() else {
            return Err("issue entry must be an object".into());
        };
        existing.insert("project".into(), json!(registration.project));
    } else {
        issue_rows.push(Value::Object(issue_entry));
    }
    let issue_row = issue_rows
        .iter_mut()
        .find(|row| string_field(row, "issue") == registration.issue)
        .ok_or_else(|| "could not insert issue row".to_string())?;
    let changes = array_mut(issue_row, "changes")?;
    if !changes
        .iter()
        .any(|value| value.as_str() == Some(registration.change))
    {
        changes.push(json!(registration.change));
    }
    changes.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
    issue_rows.sort_by(|left, right| {
        issue_number(&string_field(left, "issue")).cmp(&issue_number(&string_field(right, "issue")))
    });

    Ok(RegistryFiles {
        index: pretty_if_changed(&index, &files.index)?,
        issues: pretty_if_changed(&issues, &files.issues)?,
    })
}

/// Compare the registry against direct change directories.
pub fn reconcile(index_text: &str, changes: &[ChangeState]) -> Result<ReconcileReport, String> {
    let index: Value = serde_json::from_str(index_text).map_err(|e| format!("index: {e}"))?;
    let rows = index
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| "index.entries must be an array".to_string())?;
    let directory_names: BTreeSet<&str> =
        changes.iter().map(|change| change.name.as_str()).collect();
    let entries: BTreeSet<String> = rows
        .iter()
        .map(|row| string_field(row, "change"))
        .filter(|name| !name.is_empty())
        .collect();
    let mut missing_entries: Vec<String> = directory_names
        .iter()
        .filter(|name| !entries.contains(**name))
        .map(|name| (*name).to_string())
        .collect();
    let mut orphan_entries: Vec<String> = entries
        .iter()
        .filter(|name| !directory_names.contains(name.as_str()))
        .cloned()
        .collect();
    let mut ready_to_deliver: Vec<String> = changes
        .iter()
        .filter(|change| change.all_tasks_ticked)
        .filter(|change| {
            rows.iter().any(|row| {
                string_field(row, "change") == change.name
                    && string_field(row, "lifecycle") == "active"
            })
        })
        .map(|change| change.name.clone())
        .collect();
    missing_entries.sort();
    orphan_entries.sort();
    ready_to_deliver.sort();
    Ok(ReconcileReport {
        missing_entries,
        orphan_entries,
        ready_to_deliver,
    })
}

/// Return whether a task ledger contains at least one checkbox and every
/// checkbox is ticked. Missing and empty task lists are never delivered.
pub fn tasks_all_ticked(tasks: Option<&str>) -> bool {
    let Some(tasks) = tasks else {
        return false;
    };
    let boxes: Vec<&str> = tasks
        .lines()
        .filter_map(|line| {
            let start = line.find('[')?;
            let end = line[start + 1..].find(']')? + start + 1;
            matches!(&line[start..=end], "[ ]" | "[x]" | "[X]").then_some(&line[start..=end])
        })
        .collect();
    !boxes.is_empty() && boxes.iter().all(|checkbox| *checkbox != "[ ]")
}

/// Validate the path component used for a change directory.
pub fn validate_change_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.starts_with('-')
        || name.split('-').any(|part| {
            part.is_empty()
                || !part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
    {
        return Err(format!(
            "invalid change name {name:?}: expected a lowercase path-safe slug"
        ));
    }
    Ok(())
}

/// Validate a Linear issue identifier.
pub fn validate_issue(issue: &str) -> Result<(), String> {
    let Some(number) = issue.strip_prefix("THE-") else {
        return Err(format!("invalid issue id {issue:?}: expected THE-N"));
    };
    if number.is_empty()
        || number.starts_with('0')
        || !number.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(format!("invalid issue id {issue:?}: expected THE-N"));
    }
    Ok(())
}

fn array_mut<'a>(value: &'a mut Value, key: &str) -> Result<&'a mut Vec<Value>, String> {
    value
        .get_mut(key)
        .and_then(Value::as_array_mut)
        .ok_or_else(|| format!("{key} must be an array"))
}

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn issue_number(issue: &str) -> u64 {
    issue
        .strip_prefix("THE-")
        .and_then(|number| number.parse().ok())
        .unwrap_or(u64::MAX)
}

fn pretty_if_changed(value: &Value, original: &str) -> Result<String, String> {
    // Preserve the exact original bytes for an unchanged ledger, including
    // its established key order and final newline.
    let original_value: Value = serde_json::from_str(original).map_err(|e| e.to_string())?;
    if *value == original_value {
        return Ok(original.to_string());
    }
    let mut output = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    output.push('\n');
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = r#"{"schema_version":1,"entries":[]}"#;
    const ISSUES: &str = r#"{"schema_version":1,"issues":[]}"#;

    #[test]
    fn registration_is_idempotent_and_sorts_changes_and_issues() {
        let files = RegistryFiles {
            index: INDEX.into(),
            issues: ISSUES.into(),
        };
        let one = Registration {
            change: "second-change",
            issue: "THE-20",
            project: "Project",
            delivered_at: None,
        };
        let first = register(&files, &one, false).expect("register first");
        let second = register(&first, &one, false).expect("register again");
        assert_eq!(first, second);
        let lower = Registration {
            change: "first-change",
            issue: "THE-3",
            project: "Project",
            delivered_at: None,
        };
        let sorted = register(&second, &lower, false).expect("register lower");
        let index: Value = serde_json::from_str(&sorted.index).expect("valid index");
        assert_eq!(index["entries"][0]["change"], "first-change");
        let issues: Value = serde_json::from_str(&sorted.issues).expect("valid issues");
        assert_eq!(issues["issues"][0]["issue"], "THE-3");
    }

    #[test]
    fn delivered_lifecycle_requires_all_tasks_and_date() {
        let files = RegistryFiles {
            index: INDEX.into(),
            issues: ISSUES.into(),
        };
        let registration = Registration {
            change: "done-change",
            issue: "THE-5",
            project: "Project",
            delivered_at: Some("2026-12-02"),
        };
        let active = register(&files, &registration, false).expect("register active");
        let active_index: Value = serde_json::from_str(&active.index).expect("valid active index");
        assert_eq!(active_index["entries"][0]["lifecycle"], "active");
        assert!(active_index["entries"][0].get("delivered_at").is_none());
        let delivered = register(&files, &registration, true).expect("register delivered");
        let delivered_index: Value =
            serde_json::from_str(&delivered.index).expect("valid delivered index");
        assert_eq!(
            delivered_index["entries"][0]["lifecycle"],
            "delivered-awaiting-archive"
        );
        assert_eq!(delivered_index["entries"][0]["delivered_at"], "2026-12-02");
    }

    #[test]
    fn reconcile_reports_missing_orphan_and_ready_changes() {
        let index = r#"{"entries":[{"change":"orphan-change","lifecycle":"active"},{"change":"ready-change","lifecycle":"active"}]}"#;
        let report = reconcile(
            index,
            &[
                ChangeState {
                    name: "missing-change".into(),
                    all_tasks_ticked: false,
                },
                ChangeState {
                    name: "ready-change".into(),
                    all_tasks_ticked: true,
                },
            ],
        )
        .expect("reconcile");
        assert_eq!(report.missing_entries, ["missing-change"]);
        assert_eq!(report.orphan_entries, ["orphan-change"]);
        assert_eq!(report.ready_to_deliver, ["ready-change"]);
    }

    #[test]
    fn invalid_names_and_issue_ids_are_refused() {
        assert!(validate_change_name("../escape").is_err());
        assert!(validate_change_name("has spaces").is_err());
        assert!(validate_issue("THE-0").is_err());
        assert!(validate_issue("THE-x").is_err());
    }

    #[test]
    fn empty_or_partial_tasks_are_not_delivered() {
        assert!(!tasks_all_ticked(None));
        assert!(!tasks_all_ticked(Some("No checklist here.")));
        assert!(!tasks_all_ticked(Some("- [x] Done\n- [ ] Pending")));
        assert!(tasks_all_ticked(Some("- [x] Done\n- [X] Also done")));
    }

    #[test]
    fn repo_ledgers_round_trip_byte_for_byte() {
        let files = RegistryFiles {
            index: include_str!("../../../../delivery/index.json").into(),
            issues: include_str!("../../../../delivery/issues.json").into(),
        };
        let index: Value = serde_json::from_str(&files.index).expect("repo index parses");
        let issues: Value = serde_json::from_str(&files.issues).expect("repo issues parse");
        assert_eq!(
            pretty_if_changed(&index, &files.index).expect("index round trip"),
            files.index
        );
        assert_eq!(
            pretty_if_changed(&issues, &files.issues).expect("issues round trip"),
            files.issues
        );
    }
}
