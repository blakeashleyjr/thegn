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
    /// Delivery is an explicit request, separate from whether the checklist is complete.
    pub deliver: bool,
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
    if format!("{} lane change.", registration.issue)
        .chars()
        .count()
        < 20
    {
        return Err("issue id is too short for the schema's 20-character summary minimum".into());
    }
    if registration.project.trim().is_empty() {
        return Err("project must not be empty".into());
    }

    let mut index = parse_strict(&files.index, "index")?;
    let mut issues = parse_strict(&files.issues, "issues")?;
    validate_index(&index)?;
    validate_issues(&issues)?;
    if !index["projects"].as_array().is_some_and(|projects| {
        projects
            .iter()
            .any(|value| value.as_str() == Some(registration.project))
    }) {
        return Err(format!("unknown project {:?}", registration.project));
    }
    let entries = array_mut(&mut index, "entries")?;
    let issue_rows = array_mut(&mut issues, "issues")?;

    let promote = registration.deliver && all_tasks_ticked;
    if registration.deliver && !all_tasks_ticked {
        return Err("delivery requested but the task list is missing or incomplete".into());
    }
    let lifecycle = if promote {
        "delivered-awaiting-archive"
    } else {
        "active"
    };
    let mut entry = Map::new();
    entry.insert("change".into(), json!(registration.change));
    entry.insert("lifecycle".into(), json!(lifecycle));
    if promote {
        let delivered_at = registration
            .delivered_at
            .ok_or_else(|| "delivered_at is required when delivery is requested".to_string())?;
        entry.insert("delivered_at".into(), json!(delivered_at));
    }
    entry.insert("disposition".into(), json!("alpha-delivery"));
    entry.insert(
        "owners".into(),
        json!([{"issue": registration.issue, "project": registration.project}]),
    );
    entry.insert(
        "summary".into(),
        json!(format!("{} lane change.", registration.issue)),
    );
    if let Some(existing) = entries
        .iter_mut()
        .find(|row| string_field(row, "change") == registration.change)
    {
        let Some(existing) = existing.as_object_mut() else {
            return Err("delivery entry must be an object".into());
        };
        // An entry now has a verified owner: drop any old untracked rationale,
        // because the delivery gate rejects an entry carrying both.
        existing.remove("untracked_rationale");
        let owners = existing
            .get_mut("owners")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| "delivery entry owners must be an array".to_string())?;
        let owner = json!({"issue": registration.issue, "project": registration.project});
        if !owners.contains(&owner) {
            owners.push(owner);
        }
        owners.sort_by(|a, b| {
            (string_field(a, "issue"), string_field(a, "project"))
                .cmp(&(string_field(b, "issue"), string_field(b, "project")))
        });
        // Lifecycle only moves forward: adding an owner to a delivered or
        // archived change must not drag it back to `active` (which would also
        // strand its `delivered_at`/`archive_path`, invalid off that state).
        let current = existing
            .get("lifecycle")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if lifecycle_rank(current) < lifecycle_rank(lifecycle) {
            existing.insert("lifecycle".into(), json!(lifecycle));
            if promote {
                // A retry must preserve the ratchet's original seven-day archive window.
                if existing.get("delivered_at").is_none() {
                    existing.insert("delivered_at".into(), json!(registration.delivered_at));
                }
            }
        } else if promote
            && lifecycle == "delivered-awaiting-archive"
            && current == "delivered-awaiting-archive"
            && existing.get("delivered_at").is_none()
        {
            // An explicit delivery retry repairs a previously delivered entry
            // whose date was omitted, without changing its original date.
            existing.insert("delivered_at".into(), json!(registration.delivered_at));
        }
    } else {
        entries.push(Value::Object(entry));
    }
    entries.sort_by(|left, right| string_field(left, "change").cmp(string_field(right, "change")));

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
        if existing.get("project").and_then(Value::as_str) != Some(registration.project) {
            return Err(format!(
                "issue {} already belongs to another project",
                registration.issue
            ));
        }
    } else {
        issue_rows.push(Value::Object(issue_entry));
    }
    let issue_row = issue_rows
        .iter_mut()
        .find(|row| string_field(row, "issue") == registration.issue)
        .ok_or_else(|| "could not insert issue row".to_string())?;
    if issue_row.get("no_spec_rationale").is_some() {
        let Some(row) = issue_row.as_object_mut() else {
            return Err("issue entry must be an object".into());
        };
        row.remove("no_spec_rationale");
    }
    if issue_row.get("changes").is_none() {
        issue_row
            .as_object_mut()
            .ok_or_else(|| "issue entry must be an object".to_string())?
            .insert("changes".into(), Value::Array(Vec::new()));
    }
    let changes = array_mut(issue_row, "changes")?;
    if !changes
        .iter()
        .any(|value| value.as_str() == Some(registration.change))
    {
        changes.push(json!(registration.change));
    }
    changes.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
    issue_rows.sort_by(|left, right| {
        compare_issue_ids(string_field(left, "issue"), string_field(right, "issue"))
    });

    validate_index(&index)?;
    validate_issues(&issues)?;
    Ok(RegistryFiles {
        index: pretty_if_changed(&index, &files.index, "index")?,
        issues: pretty_if_changed(&issues, &files.issues, "issues")?,
    })
}

/// Compare the registry against direct change directories.
pub fn reconcile(index_text: &str, changes: &[ChangeState]) -> Result<ReconcileReport, String> {
    let index = parse_strict(index_text, "index")?;
    validate_index(&index)?;
    let rows = index
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| "index.entries must be an array".to_string())?;
    let directory_names: BTreeSet<&str> =
        changes.iter().map(|change| change.name.as_str()).collect();
    let entries: BTreeSet<String> = rows
        .iter()
        .map(|row| string_field(row, "change").to_string())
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
/// Checkboxes may be indented (nested subtasks) and use `-` or `*` bullets,
/// matching `TASK_RE` in `scripts/delivery_state.py`
/// (`^[ \t]*[-*] \[([ xX])\]`); keep the two in step. Only ASCII spaces and
/// tabs count as indentation, so the Rust and Python parsers see the same
/// checkbox lines.
pub fn tasks_all_ticked(tasks: Option<&str>) -> bool {
    let Some(tasks) = tasks else {
        return false;
    };
    let boxes: Vec<(&str, &str)> = tasks
        .lines()
        .filter_map(|line| {
            let line = line.trim_start_matches([' ', '\t']);
            let rest = line
                .strip_prefix("- [")
                .or_else(|| line.strip_prefix("* ["))?;
            let (state, tail) = rest.split_once(']')?;
            (state.len() == 1 && matches!(state, " " | "x" | "X")).then_some((state, tail))
        })
        .collect();
    !boxes.is_empty() && boxes.iter().all(|(state, _)| *state != " ")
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

fn string_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Forward order of the delivery lifecycle; unknown values sort first.
fn lifecycle_rank(lifecycle: &str) -> u8 {
    match lifecycle {
        "proposed" => 1,
        "active" => 2,
        "delivered-awaiting-archive" => 3,
        "archived" => 4,
        _ => 0,
    }
}

fn compare_issue_ids(left: &str, right: &str) -> std::cmp::Ordering {
    let left = left.strip_prefix("THE-").unwrap_or("");
    let right = right.strip_prefix("THE-").unwrap_or("");
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

fn parse_strict(text: &str, name: &str) -> Result<Value, String> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let value =
        StrictValue::deserialize(&mut deserializer).map_err(|error| format!("{name}: {error}"))?;
    deserializer
        .end()
        .map_err(|error| format!("{name}: {error}"))?;
    Ok(value.0)
}

struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrictVisitor;
        impl<'de> serde::de::Visitor<'de> for StrictVisitor {
            type Value = StrictValue;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON value without duplicate object keys")
            }
            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Bool(value)))
            }
            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Number(value.into())))
            }
            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Number(value.into())))
            }
            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
                serde_json::Number::from_f64(value)
                    .map(Value::Number)
                    .map(StrictValue)
                    .ok_or_else(|| E::custom("non-finite number"))
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::String(value.into())))
            }
            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::String(value)))
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Null))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Null))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element::<StrictValue>()? {
                    values.push(value.0);
                }
                Ok(StrictValue(Value::Array(values)))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = Map::new();
                while let Some((key, value)) = map.next_entry::<String, StrictValue>()? {
                    if values.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!("duplicate key {key:?}")));
                    }
                    values.insert(key, value.0);
                }
                Ok(StrictValue(Value::Object(values)))
            }
        }
        deserializer.deserialize_any(StrictVisitor)
    }
}

fn validate_index(value: &Value) -> Result<(), String> {
    validate_root(
        value,
        "index",
        &["$schema", "schema_version", "projects", "entries"],
        &["schema_version", "projects", "entries"],
    )?;
    if value["schema_version"] != 1 {
        return Err("index.schema_version must equal 1".into());
    }
    let projects = value["projects"]
        .as_array()
        .ok_or("index.projects must be an array")?;
    if projects.is_empty() {
        return Err("index.projects must not be empty".into());
    }
    let mut seen_projects = BTreeSet::new();
    for project in projects {
        let name = project
            .as_str()
            .filter(|name| !name.is_empty())
            .ok_or("index project must be a nonempty string")?;
        if !seen_projects.insert(name) {
            return Err(format!("duplicate index project {name:?}"));
        }
    }
    let entries = value["entries"]
        .as_array()
        .ok_or("index.entries must be an array")?;
    if entries.is_empty() {
        return Err("index.entries must not be empty".into());
    }
    let mut seen = BTreeSet::new();
    for (i, row) in entries.iter().enumerate() {
        validate_object(
            row,
            &format!("index.entries[{i}]"),
            &[
                "change",
                "lifecycle",
                "disposition",
                "owners",
                "untracked_rationale",
                "successors",
                "archive_path",
                "delivered_at",
                "summary",
            ],
            &["change", "lifecycle", "disposition", "owners", "summary"],
        )?;
        let change = str_field(row, "change", "change name")?;
        validate_change_name(change)?;
        if !seen.insert(change) {
            return Err(format!("duplicate index change {change:?}"));
        }
        if ![
            "proposed",
            "active",
            "delivered-awaiting-archive",
            "archived",
        ]
        .contains(&str_field(row, "lifecycle", "lifecycle")?)
        {
            return Err("invalid delivery lifecycle".into());
        }
        if ![
            "alpha-delivery",
            "strategic-unstarted",
            "residual-split",
            "superseded-retire",
            "verification-gated",
        ]
        .contains(&str_field(row, "disposition", "disposition")?)
        {
            return Err("invalid delivery disposition".into());
        }
        if str_field(row, "summary", "summary")?.chars().count() < 20 {
            return Err("delivery summary must contain at least 20 characters".into());
        }
        if let Some(date) = row.get("delivered_at") {
            validate_date(date.as_str().ok_or("delivered_at must be a string")?)?;
        }
        if let Some(path) = row.get("archive_path") {
            validate_archive_path(path.as_str().ok_or("archive_path must be a string")?)?;
        }
        if let Some(reason) = row.get("untracked_rationale")
            && reason.as_str().is_none_or(|s| s.chars().count() < 20)
        {
            return Err("untracked_rationale must contain at least 20 characters".into());
        }
        let owners = row["owners"]
            .as_array()
            .ok_or("delivery owners must be an array")?;
        let mut seen_owners = BTreeSet::new();
        for owner in owners {
            validate_object(
                owner,
                "delivery owner",
                &["issue", "project"],
                &["issue", "project"],
            )?;
            let issue = str_field(owner, "issue", "owner issue")?;
            validate_issue(issue)?;
            let project = str_field(owner, "project", "owner project")?;
            if project.is_empty() {
                return Err("owner project must not be empty".into());
            }
            if !seen_owners.insert((issue, project)) {
                return Err("duplicate delivery owner".into());
            }
        }
    }
    Ok(())
}

fn validate_issues(value: &Value) -> Result<(), String> {
    validate_root(
        value,
        "issues",
        &["$schema", "schema_version", "scope", "issues"],
        &["schema_version", "scope", "issues"],
    )?;
    if value["schema_version"] != 1 {
        return Err("issues.schema_version must equal 1".into());
    }
    if str_field(value, "scope", "issues.scope")?.chars().count() < 20 {
        return Err("issues.scope must contain at least 20 characters".into());
    }
    let rows = value["issues"]
        .as_array()
        .ok_or("issues.issues must be an array")?;
    if rows.is_empty() {
        return Err("issues.issues must not be empty".into());
    }
    let mut seen = BTreeSet::new();
    for (i, row) in rows.iter().enumerate() {
        validate_object(
            row,
            &format!("issues.issues[{i}]"),
            &["issue", "project", "changes", "no_spec_rationale"],
            &["issue", "project", "changes"],
        )?;
        let issue = str_field(row, "issue", "issue id")?;
        validate_issue(issue)?;
        if !seen.insert(issue) {
            return Err(format!("duplicate issue {issue:?}"));
        }
        if str_field(row, "project", "issue project")?.is_empty() {
            return Err("issue project must not be empty".into());
        }
        let changes = row["changes"]
            .as_array()
            .ok_or("issue changes must be an array")?;
        let mut change_names = BTreeSet::new();
        for change in changes {
            let name = change.as_str().ok_or("issue change must be a string")?;
            validate_change_name(name)?;
            if !change_names.insert(name) {
                return Err(format!("duplicate issue change {name:?}"));
            }
        }
        if let Some(reason) = row.get("no_spec_rationale")
            && reason.as_str().is_none_or(|s| s.chars().count() < 20)
        {
            return Err("no_spec_rationale must contain at least 20 characters".into());
        }
    }
    Ok(())
}

fn validate_root(
    value: &Value,
    label: &str,
    allowed: &[&str],
    required: &[&str],
) -> Result<(), String> {
    validate_object(value, label, allowed, required)
}
fn validate_object(
    value: &Value,
    label: &str,
    allowed: &[&str],
    required: &[&str],
) -> Result<(), String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{label} must be an object"))?;
    for key in required {
        if !object.contains_key(*key) {
            return Err(format!("{label} is missing {key}"));
        }
    }
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("{label} has unsupported field {key}"));
        }
    }
    Ok(())
}
fn str_field<'a>(value: &'a Value, key: &str, label: &str) -> Result<&'a str, String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{label} must be a string"))
}
fn validate_date(date: &str) -> Result<(), String> {
    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map(|_| ())
        .map_err(|_| format!("invalid delivered_at date {date:?}"))
}
fn validate_archive_path(path: &str) -> Result<(), String> {
    let valid = path
        .strip_prefix("openspec/changes/archive/")
        .and_then(|rest| rest.strip_suffix('/'))
        .is_some_and(|rest| {
            let Some((_, slug)) = rest.split_once('-') else {
                return false;
            };
            let split = rest.splitn(4, '-').collect::<Vec<_>>();
            split.len() == 4
                && split[0].len() == 4
                && split[1].len() == 2
                && split[2].len() == 2
                && split
                    .iter()
                    .take(3)
                    .all(|part| part.bytes().all(|b| b.is_ascii_digit()))
                && validate_change_name(split[3]).is_ok()
                && !slug.is_empty()
        });
    if valid {
        Ok(())
    } else {
        Err(format!("invalid archive_path {path:?}"))
    }
}

fn pretty_if_changed(value: &Value, original: &str, ledger: &str) -> Result<String, String> {
    // Preserve the exact original bytes for an unchanged ledger, including
    // its established key order and final newline.
    let original_value: Value = serde_json::from_str(original).map_err(|e| e.to_string())?;
    if *value == original_value {
        return Ok(original.to_string());
    }
    let mut output = pretty_registry_json(value, ledger, 0)?;
    output.push('\n');
    Ok(output)
}

fn pretty_registry_json(value: &Value, context: &str, depth: usize) -> Result<String, String> {
    let indent = |level: usize| "  ".repeat(level);
    match value {
        Value::Object(map) => {
            let order: &[&str] = match context {
                "index" => &["$schema", "schema_version", "projects", "entries"],
                "issues" => &["$schema", "schema_version", "scope", "issues"],
                "entries" => &[
                    "change",
                    "lifecycle",
                    "archive_path",
                    "delivered_at",
                    "disposition",
                    "owners",
                    "untracked_rationale",
                    "successors",
                    "summary",
                ],
                "issues_rows" => &["issue", "project", "changes", "no_spec_rationale"],
                "owners" => &["issue", "project"],
                _ => &[],
            };
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| {
                let ai = order
                    .iter()
                    .position(|key| key == &a.as_str())
                    .unwrap_or(usize::MAX);
                let bi = order
                    .iter()
                    .position(|key| key == &b.as_str())
                    .unwrap_or(usize::MAX);
                ai.cmp(&bi).then_with(|| a.cmp(b))
            });
            if keys.is_empty() {
                return Ok("{}".into());
            }
            let mut parts = Vec::with_capacity(keys.len());
            for key in keys {
                let child_context = match (context, key.as_str()) {
                    ("index", "entries") => "entries",
                    ("issues", "issues") => "issues_rows",
                    ("entries", "owners") => "owners",
                    _ => "",
                };
                let key_json = serde_json::to_string(key).map_err(|error| error.to_string())?;
                let child = pretty_registry_json(&map[key], child_context, depth + 1)?;
                parts.push(format!("{}{}: {}", indent(depth + 1), key_json, child));
            }
            Ok(format!("{{\n{}\n{}}}", parts.join(",\n"), indent(depth)))
        }
        Value::Array(items) => {
            if items.is_empty() {
                return Ok("[]".into());
            }
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                let child_context = match context {
                    "entries" => "entries",
                    "issues_rows" => "issues_rows",
                    "owners" => "owners",
                    _ => "",
                };
                parts.push(format!(
                    "{}{}",
                    indent(depth + 1),
                    pretty_registry_json(item, child_context, depth + 1)?
                ));
            }
            Ok(format!("[\n{}\n{}]", parts.join(",\n"), indent(depth)))
        }
        _ => serde_json::to_string(value).map_err(|error| error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = r#"{"schema_version":1,"projects":["Project"],"entries":[{"change":"zzz-baseline-change","lifecycle":"active","disposition":"alpha-delivery","owners":[],"summary":"Baseline delivery registry entry."}]}"#;
    const ISSUES: &str = r#"{"schema_version":1,"scope":"baseline issue inventory for registry tests","issues":[{"issue":"THE-999999999","project":"Project","changes":["zzz-baseline-change"]}]}"#;

    #[test]
    fn registration_is_idempotent_and_sorts_changes_and_issues() {
        let files = RegistryFiles {
            index: INDEX.into(),
            issues: ISSUES.into(),
        };
        let one = Registration {
            change: "second-change",
            issue: "THE-1000",
            project: "Project",
            delivered_at: None,
            deliver: false,
        };
        let first = register(&files, &one, false).expect("register first");
        let second = register(&first, &one, false).expect("register again");
        assert_eq!(first, second);
        let lower = Registration {
            change: "first-change",
            issue: "THE-999",
            project: "Project",
            delivered_at: None,
            deliver: false,
        };
        let sorted = register(&second, &lower, false).expect("register lower");
        let index: Value = serde_json::from_str(&sorted.index).expect("valid index");
        assert_eq!(index["entries"][0]["change"], "first-change");
        let issues: Value = serde_json::from_str(&sorted.issues).expect("valid issues");
        assert_eq!(issues["issues"][0]["issue"], "THE-999");
    }

    #[test]
    fn delivered_lifecycle_requires_all_tasks_and_date() {
        let files = RegistryFiles {
            index: INDEX.into(),
            issues: ISSUES.into(),
        };
        let mut registration = Registration {
            change: "done-change",
            issue: "THE-20261235",
            project: "Project",
            delivered_at: Some("2026-12-02"),
            deliver: false,
        };
        let active = register(&files, &registration, false).expect("register active");
        let active_index: Value = serde_json::from_str(&active.index).expect("valid active index");
        assert_eq!(active_index["entries"][0]["lifecycle"], "active");
        assert!(active_index["entries"][0].get("delivered_at").is_none());
        registration.deliver = true;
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
    fn registering_another_owner_never_regresses_a_delivered_or_archived_entry() {
        let issues = r#"{"schema_version":1,"scope":"baseline issue inventory for registry tests","issues":[{"issue":"THE-999999999","project":"Project","changes":["delivered-change","shipped-change"]}]}"#;
        let index = r#"{"schema_version":1,"projects":["Project"],"entries":[{"change":"delivered-change","lifecycle":"delivered-awaiting-archive","delivered_at":"2026-12-01","disposition":"alpha-delivery","owners":[{"issue":"THE-999999999","project":"Project"}],"summary":"A delivered registry entry."},{"change":"shipped-change","lifecycle":"archived","archive_path":"openspec/changes/archive/2026-11-01-shipped-change/","disposition":"alpha-delivery","owners":[{"issue":"THE-999999999","project":"Project"}],"summary":"An archived registry entry."}]}"#;
        let files = RegistryFiles {
            index: index.into(),
            issues: issues.into(),
        };
        for (change, lifecycle) in [
            ("delivered-change", "delivered-awaiting-archive"),
            ("shipped-change", "archived"),
        ] {
            for deliver in [false, true] {
                let registration = Registration {
                    change,
                    issue: "THE-1000",
                    project: "Project",
                    delivered_at: Some("2026-12-05"),
                    deliver,
                };
                let out = register(&files, &registration, deliver).expect("register owner");
                let out: Value = serde_json::from_str(&out.index).expect("valid index");
                let entry = out["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["change"] == change)
                    .unwrap();
                assert_eq!(entry["lifecycle"], lifecycle, "{change} deliver={deliver}");
                assert_eq!(entry["owners"].as_array().unwrap().len(), 2);
                if lifecycle == "archived" {
                    assert!(entry.get("delivered_at").is_none());
                    assert_eq!(
                        entry["archive_path"],
                        "openspec/changes/archive/2026-11-01-shipped-change/"
                    );
                } else {
                    assert_eq!(entry["delivered_at"], "2026-12-01");
                }
            }
        }
    }

    #[test]
    fn registering_an_owner_drops_the_untracked_rationale() {
        let index = r#"{"schema_version":1,"projects":["Project"],"entries":[{"change":"untracked-change","lifecycle":"active","disposition":"alpha-delivery","owners":[],"untracked_rationale":"Originally recorded without a verified Linear owner.","summary":"An entry recorded without a verified Linear owner."}]}"#;
        let issues = r#"{"schema_version":1,"scope":"baseline issue inventory for registry tests","issues":[{"issue":"THE-999999999","project":"Project","changes":["untracked-change"]}]}"#;
        let files = RegistryFiles {
            index: index.into(),
            issues: issues.into(),
        };
        let registration = Registration {
            change: "untracked-change",
            issue: "THE-1000",
            project: "Project",
            delivered_at: None,
            deliver: false,
        };

        let out = register(&files, &registration, false).expect("register owner");
        let out_index: Value = serde_json::from_str(&out.index).expect("valid index");
        let entry = &out_index["entries"][0];
        assert_eq!(entry["owners"].as_array().unwrap().len(), 1);
        assert!(
            entry.get("untracked_rationale").is_none(),
            "entry kept both owners and untracked_rationale"
        );
        let out_issues: Value = serde_json::from_str(&out.issues).expect("valid issues");
        assert!(
            out_issues["issues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["issue"] == "THE-1000"
                    && row["changes"].as_array().is_some_and(|changes| {
                        changes
                            .iter()
                            .any(|change| change.as_str() == Some("untracked-change"))
                    }))
        );
    }

    #[test]
    fn explicit_delivery_retry_repairs_missing_delivered_at() {
        let index = r#"{"schema_version":1,"projects":["Project"],"entries":[{"change":"done-change","lifecycle":"delivered-awaiting-archive","disposition":"alpha-delivery","owners":[{"issue":"THE-999999999","project":"Project"}],"summary":"A delivered registry entry."}]}"#;
        let files = RegistryFiles {
            index: index.into(),
            issues: ISSUES.into(),
        };
        let registration = Registration {
            change: "done-change",
            issue: "THE-20261235",
            project: "Project",
            delivered_at: Some("2026-12-05"),
            deliver: true,
        };

        let repaired = register(&files, &registration, true).expect("delivery retry");
        let repaired: Value = serde_json::from_str(&repaired.index).expect("valid index");
        assert_eq!(
            repaired["entries"][0]["lifecycle"],
            "delivered-awaiting-archive"
        );
        assert_eq!(repaired["entries"][0]["delivered_at"], "2026-12-05");
    }

    #[test]
    fn reconcile_reports_missing_orphan_and_ready_changes() {
        let index = r#"{"schema_version":1,"projects":["Project"],"entries":[{"change":"orphan-change","lifecycle":"active","disposition":"alpha-delivery","owners":[],"summary":"An orphaned registry entry."},{"change":"ready-change","lifecycle":"active","disposition":"alpha-delivery","owners":[],"summary":"A change ready for delivery."}]}"#;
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
    fn indented_unticked_subtasks_block_delivery() {
        // Regression: nested checkboxes were skipped, so a change with
        // unticked subtasks counted as complete.
        let tasks = concat!(
            "- [x] 9.1 parent\n",
            "  - [ ] 9.2 run the gates\n",
            "\t* [X] 9.3 star\n",
            "\u{00a0}- [ ] 9.4 non-breaking-space child\n",
        );
        assert!(!tasks_all_ticked(Some(tasks)));
        assert!(!tasks_all_ticked(Some("- [x] Done\n\t* [ ] Tabbed star")));
        assert!(tasks_all_ticked(Some(
            "- [x] Parent\n    - [X] Child\n* [x] Star"
        )));
    }

    #[test]
    fn repo_ledgers_round_trip_byte_for_byte() {
        let files = RegistryFiles {
            index: include_str!("../../../delivery/index.json").into(),
            issues: include_str!("../../../delivery/issues.json").into(),
        };
        let index: Value = serde_json::from_str(&files.index).expect("repo index parses");
        let issues: Value = serde_json::from_str(&files.issues).expect("repo issues parse");
        assert_eq!(
            pretty_if_changed(&index, &files.index, "index").expect("index round trip"),
            files.index
        );
        assert_eq!(
            pretty_if_changed(&issues, &files.issues, "issues").expect("issues round trip"),
            files.issues
        );
    }
}
